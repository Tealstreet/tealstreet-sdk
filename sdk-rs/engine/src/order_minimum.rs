//! An order whose rounded size is below the market's smallest order is refused
//! before any venue sees it. Venues refuse it anyway (Bybit's "orderQty will be
//! truncated to zero"), or the size rounds to nothing; neither is worth a request.
use crate::Command;
use crate::error::{ErrorKind, Outcome, VenueError};
use crate::held_openings::Held;
use crate::model::{Market, Order, OrderSide, OrderType, PlaceOrderOpts};
use crate::store::Store;

/// The smallest order a venue accepts, in its order-amount units.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct OrderMinimum {
    /// The amount step sizes are rounded to.
    pub step: f64,
    /// The smallest rounded size; the step applies when this is smaller.
    pub amount: f64,
    /// Order amounts count contracts rather than the market's base currency.
    pub contracts: bool,
    /// The smallest order value the venue publishes, in quote currency; 0 when it
    /// publishes none. The engine refuses only an opening order that is worth less at every price
    /// the venue may use (`order_worth`); algo start gates read [`Self::required`] (TEAL-121).
    pub value: f64,
    /// The engine may refuse an opening order on `value`. Off where only the venue's documents say it.
    pub value_refuses: bool,
    /// Reducing part of a position is held to `value` too, as on Hyperliquid (live,
    /// 2026-12-22: an $8 partial reduce was refused, closing the whole $8 was not).
    pub value_binds_reduces: bool,
}

/// What a stop that closes part of a position must be worth, where the venue tests that only as the stop
/// fires, at the market price of that moment (TEAL-1424). One that closes all of it has no minimum.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PartialStopMinimum {
    /// The venue's minimum order value, in quote currency.
    pub value: f64,
    /// How far past its trigger a fired stop's limit rests, as a part of the trigger price.
    pub limit_distance: f64,
    /// A small margin, as a part of the minimum, because the exchange values the order at the market price.
    pub margin: f64,
}

/// Measured live 2026-12-31.
pub const HYPERLIQUID_PARTIAL_STOP: PartialStopMinimum = PartialStopMinimum {
    value: 10.0,
    limit_distance: 0.1,
    margin: 0.01,
};

impl PartialStopMinimum {
    /// The value needed at the trigger price, in whole cents. A stop that fires as price falls to its
    /// trigger is worth less by then, so it needs enough left at the end of its range.
    pub fn at_trigger(&self, fires_on_a_fall: bool) -> f64 {
        let needed = if fires_on_a_fall {
            self.value / (1.0 - self.limit_distance)
        } else {
            self.value * (1.0 + self.margin)
        };
        // less float noise, which would cost a whole cent
        (needed * 100.0 - 1e-6).ceil() / 100.0
    }
}

impl OrderMinimum {
    /// The market's step and `limits.amount.min` as they are. Inverse amounts are contracts.
    pub fn of_market(market: &Market) -> Self {
        Self {
            step: market.precision.amount,
            amount: market.limits.amount.min,
            contracts: market.is_inverse == Some(true),
            value: 0.0,
            value_refuses: true,
            value_binds_reduces: false,
        }
    }

    /// The smallest order the venue takes at `price`, in order-amount units: the largest
    /// of the step, the amount minimum and the value minimum. A `reduce_only` order is
    /// held to the value only where [`Self::value_binds_reduces`], and then only as one of
    /// several `slices`: a single one may close the whole position.
    /// An old `price` moves the value minimum by as much as the market moved: one too high
    /// passes a slice the venue then refuses, one too low refuses a plan just above it.
    pub fn required(&self, market: &Market, price: f64, reduce_only: bool, slices: u32) -> f64 {
        let worth = if reduce_only && !(self.value_binds_reduces && slices > 1) {
            0.0
        } else {
            self.amount_at(market, price)
        };
        self.step.max(self.amount).max(worth)
    }

    /// The smallest size worth [`Self::value`] at `price`, in order-amount units; 0
    /// when the venue publishes no value minimum or the price is unknown.
    pub(crate) fn amount_at(&self, market: &Market, price: f64) -> f64 {
        // An inverse contract is worth its fixed quote value at any price.
        let unit = if market.is_inverse == Some(true) {
            per_contract(market, 1.0)
        } else if self.contracts {
            per_contract(market, 1.0) / price
        } else {
            1.0 / price
        };
        let amount = self.value * unit;
        if amount.is_finite() && amount > 0.0 {
            amount
        } else {
            0.0
        }
    }

    /// For venues whose order amounts, step and `limits.amount.min` all count contracts.
    pub fn of_contract_market(market: &Market) -> Self {
        Self {
            contracts: true,
            ..Self::of_market(market)
        }
    }

    /// For venues whose order amounts and step count contracts while
    /// `limits.amount.min` keeps the legacy base-currency value (`minSz * ctVal`).
    pub fn in_contracts(market: &Market) -> Self {
        Self {
            amount: per_contract(market, market.limits.amount.min),
            ..Self::of_contract_market(market)
        }
    }

    /// For venues whose order amounts count contracts while the market's step and
    /// `limits.amount.min` are both scaled to base currency by the contract size.
    pub fn scaled_to_contracts(market: &Market) -> Self {
        Self {
            step: per_contract(market, market.precision.amount),
            ..Self::in_contracts(market)
        }
    }
}

/// One market's [`OrderMinimum`] for limit and market orders, as the venue states
/// them (`Venue::order_minimum`). Algos read it before sending, where they cannot
/// reach the venue; the engine checks every command against the venue itself.
#[derive(Clone, Debug, PartialEq)]
pub struct OrderMinimums {
    pub symbol: String,
    pub limit: OrderMinimum,
    pub market: OrderMinimum,
}

impl OrderMinimums {
    /// Every market in `store`, as `minimum` states them.
    pub fn of_store(
        store: &Store,
        minimum: &dyn Fn(&Market, OrderType) -> OrderMinimum,
    ) -> Vec<Self> {
        store
            .markets()
            .iter()
            .map(|market| Self {
                symbol: market.symbol.clone(),
                limit: minimum(market, OrderType::Limit),
                market: minimum(market, OrderType::Market),
            })
            .collect()
    }

    /// The minimum for an order of `kind`: market orders have their own.
    pub fn of_kind(&self, kind: OrderType) -> OrderMinimum {
        if kind == OrderType::Market {
            self.market
        } else {
            self.limit
        }
    }
}

/// What one unit of an order amount is worth: base, or quote on an inverse market.
fn contract_size(market: &Market) -> f64 {
    market
        .contract_size
        .filter(|size| size.is_finite() && *size > 0.0)
        .unwrap_or(1.0)
}

pub(crate) fn per_contract(market: &Market, value: f64) -> f64 {
    crate::num::significant15(value / contract_size(market))
}

/// What `amount` is worth in the currency the market is sized in.
pub(crate) fn worth(market: &Market, amount: f64) -> f64 {
    crate::num::significant15(amount * contract_size(market))
}

/// Rounded sizes this close to the minimum (relative) count as meeting it.
const TOLERANCE: f64 = 1e-9;

/// Why `amount` of `market` must not be sent, if it must not. `closing` orders can
/// only reduce a position: they are held to one amount step but not to the
/// minimum, because a position smaller than the minimum can be closed on venues
/// that allow it, and the engine cannot tell a full close of it from a partial one.
pub(crate) fn refusal(
    market: &Market,
    minimum: OrderMinimum,
    amount: f64,
    closing: bool,
    rules: &SizeRules<'_>,
) -> Option<String> {
    let step = minimum.step;
    // A typed 0 that is left here means the whole position; `unusable` refuses every other one.
    if !(amount.is_finite() && amount > 0.0 && step.is_finite() && step > 0.0) {
        return None;
    }
    let required = if !closing && minimum.amount.is_finite() {
        step.max(minimum.amount)
    } else {
        step
    };
    let rounded = sent(amount, step, closing || !rules.rounds_down);
    if rounded >= required * (1.0 - TOLERANCE) {
        return None;
    }
    let inverse = market.is_inverse == Some(true);
    let in_coins = !rules.in_coins.is_empty();
    let size = |value: f64| {
        let unit = match minimum.contracts {
            _ if in_coins => {
                return format!(
                    "{} {}",
                    crate::num::format(worth(market, value)),
                    if inverse { &market.quote } else { &market.base }
                );
            }
            true if value == 1.0 => "contract",
            true => "contracts",
            false => market.base.as_str(),
        };
        format!(
            "{} {unit}",
            crate::num::format(crate::num::significant15(value))
        )
    };
    // A contract minimum also names its currency value, so a base-sized entry is recognisable.
    let value = market
        .contract_size
        .filter(|size| {
            !in_coins && minimum.contracts && size.is_finite() && *size > 0.0 && *size != 1.0
        })
        .map_or_else(String::new, |size| {
            let currency = if inverse { &market.quote } else { &market.base };
            let value = crate::num::format(crate::num::significant15(required * size));
            format!(" ({value} {currency})")
        });
    let whose = rules
        .venue
        .map_or_else(|| "the market's".to_owned(), |name| format!("{name}'s"));
    let what = if closing || minimum.amount.is_nan() || minimum.amount < step {
        "smallest order step"
    } else {
        "minimum"
    };
    Some(format!(
        "Order size {} is below {whose} {what} of {}{value}.",
        size(amount),
        size(required)
    ))
}

/// What a venue says about the sizes it takes.
#[derive(Clone, Copy, Debug)]
pub struct SizeRules<'a> {
    /// `Venue::rounds_openings_down`.
    pub rounds_down: bool,
    /// `Venue::closes_whole_without_size`.
    pub sizeless_close: bool,
    /// `Venue::close_stops_ignore_size`.
    pub close_stops_ignore_size: bool,
    /// The places in the command of the orders the trader sized in coins or dollars (`order_size`),
    /// so that a refusal of one names those.
    pub in_coins: &'a [usize],
    pub venue: Option<&'a str>,
}

impl SizeRules<'_> {
    /// Whether the venue closes the whole position with this order, whatever its size says.
    pub(crate) fn ignores_size(&self, kind: OrderType, close: Option<bool>) -> bool {
        self.close_stops_ignore_size
            && close == Some(true)
            && matches!(kind, OrderType::StopLoss | OrderType::TakeProfit)
    }
}

/// The size a venue is sent for `amount`: rounded down, or to the `nearest` step.
fn sent(amount: f64, step: f64, nearest: bool) -> f64 {
    if nearest {
        crate::num::adjust(amount, step)
    } else {
        crate::num::floor_to_step(amount, step)
    }
}

/// Whether nothing is left of a typed size at this step, which a venue may read as the whole
/// position.
fn rounds_to_nothing(amount: f64, step: f64, nearest: bool) -> bool {
    amount > 0.0 && step.is_finite() && step > 0.0 && sent(amount, step, nearest) <= 0.0
}

/// Kinds a venue reads as covering the whole position when their size is 0.
pub(crate) fn protective(kind: OrderType) -> bool {
    matches!(
        kind,
        OrderType::StopLoss | OrderType::TakeProfit | OrderType::TrailingStopLoss
    )
}

fn is_spot(market: Option<&Market>) -> bool {
    market.is_some_and(|market| market.is_spot == Some(true))
}

/// Whether a placement can only reduce. The checks and the rounding both ask this.
pub(crate) fn closing(order: &PlaceOrderOpts, market: Option<&Market>) -> bool {
    safe_cex_position_math::can_only_reduce(
        order.reduce_only == Some(true) || order.close == Some(true),
        protective(order.kind) || order.linked_exit_pair(),
        is_spot(market),
        order.side == OrderSide::Sell,
    )
}

/// The same for a resting order.
pub(crate) fn resting_closing(order: &Order, market: Option<&Market>) -> bool {
    safe_cex_position_math::can_only_reduce(
        order.reduce_only || order.close == Some(true),
        protective(order.kind),
        is_spot(market),
        order.side == OrderSide::Sell,
    )
}

/// An opening size cut to the venue's step before any venue saw it.
#[derive(Clone, Debug, PartialEq)]
pub struct RoundedSize {
    /// The order's place in its command.
    pub index: usize,
    pub symbol: String,
    /// The size as entered, and after rounding, in order-amount units.
    pub entered: f64,
    pub rounded: f64,
}

impl std::fmt::Display for RoundedSize {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} order size {} was rounded down to {}",
            self.symbol,
            crate::num::format(self.entered),
            crate::num::format(self.rounded)
        )
    }
}

/// `amount` rounded down when it lies between two steps. A size on a step, or within
/// float noise of one, is left as it is: a full close by a plain order keeps the exact count.
fn cut(index: usize, symbol: &str, amount: f64, step: f64) -> Option<RoundedSize> {
    if !(amount.is_finite() && amount > 0.0 && step.is_finite() && step > 0.0) {
        return None;
    }
    (!crate::num::on_step(amount, step)).then(|| RoundedSize {
        index,
        symbol: symbol.to_owned(),
        entered: amount,
        rounded: crate::num::floor_to_step(amount, step),
    })
}

/// Rounds every opening order down to its market's step, so nothing larger than the entered
/// size is ever sent (TEAL-1400). Orders that can only reduce keep their size: rounding one
/// down could leave part of a position open or unprotected.
pub fn round_openings_down(
    store: &Store,
    orders: &mut [PlaceOrderOpts],
    minimum: impl Fn(&Market, OrderType) -> OrderMinimum,
) -> Vec<RoundedSize> {
    let mut rounded = Vec::new();
    for (index, order) in orders.iter_mut().enumerate() {
        let Some(market) = store.market(&order.symbol) else {
            continue;
        };
        if closing(order, Some(market)) {
            continue;
        }
        let step = minimum(market, order.kind).step;
        if let Some(size) = cut(index, &order.symbol, order.amount, step) {
            order.amount = size.rounded;
            rounded.push(size);
        }
    }
    rounded
}

/// The same for an amend's new size. An order the Store has not seen may be a stop or a
/// reduce-only order, so its size is left alone, except on a Spot market named by `symbol`,
/// which holds no position. So is a size that is not being changed.
pub fn round_amend_down(
    store: &Store,
    id: &str,
    symbol: Option<&str>,
    amount: &mut Option<f64>,
    minimum: impl Fn(&Market, OrderType) -> OrderMinimum,
) -> Option<RoundedSize> {
    let entered = (*amount)?;
    let (market, kind) = match store.order(id) {
        Some(order) => {
            let market = store.market(&order.symbol)?;
            if resting_closing(order, Some(market)) || entered == order.amount {
                return None;
            }
            (market, order.kind)
        }
        None => {
            let spot = |market: &&Market| market.is_spot == Some(true);
            (store.market(symbol?).filter(spot)?, OrderType::Limit)
        }
    };
    let size = cut(0, &market.symbol, entered, minimum(market, kind).step)?;
    *amount = Some(size.rounded);
    Some(size)
}

/// A negative size can round or clamp to 0, so a venue must never see one. A typed 0 is only
/// ever the caller's sign for the whole position, where the order can say that (`whole`).
fn unusable(amount: f64, whole: bool, symbol: Option<&str>) -> Option<String> {
    let of = symbol.map_or_else(String::new, |symbol| format!(" for {symbol}"));
    // Spelled as the TypeScript check spells it, not Rust's `inf`.
    let shown = amount.to_string().replace("inf", "Infinity");
    (!amount.is_finite() || amount < 0.0 || (amount == 0.0 && !whole))
        .then(|| format!("Order size {shown}{of} is not a valid size."))
}

/// `reason`, naming the row and saying that the valid rows beside it were not sent.
fn refused_with_its_batch(reason: String, order: &PlaceOrderOpts, rows: usize) -> String {
    if rows < 2 {
        return reason;
    }
    let kind = match order.kind {
        OrderType::StopLoss => "stop loss",
        OrderType::TakeProfit => "take profit",
        OrderType::TrailingStopLoss => "trailing stop",
        _ => "order",
    };
    let symbol = &order.symbol;
    format!("{reason} That is the {symbol} {kind}, so none of the {rows} orders were sent.")
}

/// What a placement command below its market's minimum gets.
#[derive(Clone, Debug, PartialEq)]
pub enum PlacementRefusal {
    /// Nothing is sent.
    Whole(String),
    /// The orders at these places are not sent; the others are.
    Part { reason: String, unsent: Vec<usize> },
}

/// The refusal of a placement command below its market's minimum size or value. One opening order
/// below it refuses every order on its market, stops and take-profits too: they belong together
/// (TEAL-1400). Orders on other markets go out. Where that market also has a plain limit or market
/// close that stands on its own, the closes and stops that do go out too. A batch of closing orders only is refused when every one is below.
/// Unknown markets are left to the venue, which reports them in its own words.
/// A size that rounds to 0, or any unusable size, refuses the whole command whatever the
/// order's flags: a venue may read it as the whole position (TEAL-1165, TEAL-1400).
pub fn placement_refusal(
    store: &Store,
    orders: &[PlaceOrderOpts],
    minimum: impl Fn(&Market, OrderType) -> OrderMinimum,
    rules: &SizeRules<'_>,
) -> Option<PlacementRefusal> {
    let whole = |order: &PlaceOrderOpts| {
        protective(order.kind) || (rules.sizeless_close && order.close == Some(true))
    };
    let row = |order: &PlaceOrderOpts| {
        if let Some(reason) = unusable(order.amount, whole(order), Some(&order.symbol)) {
            return Some(reason);
        }
        if rules.ignores_size(order.kind, order.close) {
            return None;
        }
        let market = store.market(&order.symbol)?;
        let sized = |at: &&usize| orders.get(**at).is_some_and(|row| std::ptr::eq(row, order));
        let own = SizeRules {
            in_coins: rules
                .in_coins
                .iter()
                .find(sized)
                .map_or(&[], std::slice::from_ref),
            ..*rules
        };
        refusal(
            market,
            minimum(market, order.kind),
            order.amount,
            closing(order, Some(market)),
            &own,
        )
    };
    let nothing = |order: &&PlaceOrderOpts| {
        unusable(order.amount, whole(order), None).is_some()
            || !rules.ignores_size(order.kind, order.close)
                && store.market(&order.symbol).is_some_and(|market| {
                    let step = minimum(market, order.kind).step;
                    let nearest = closing(order, Some(market)) || !rules.rounds_down;
                    rounds_to_nothing(order.amount, step, nearest)
                })
    };
    let closes = |order: &PlaceOrderOpts| closing(order, store.market(&order.symbol));
    let worthless = |order: &PlaceOrderOpts| {
        let market = store.market(&order.symbol)?;
        let least = minimum(market, order.kind);
        let amount = sent(order.amount, least.step, false);
        let mut small = crate::order_worth::too_little(store, order, amount, least)?;
        // The trader sends the whole ladder again, so the size named has to do for each of its orders.
        for other in orders {
            if other.symbol == order.symbol && !closes(other) {
                let least = minimum(market, other.kind);
                small.smallest =
                    (small.smallest).max(crate::order_worth::enough(store, other, least));
            }
        }
        Some(small.refusal(market, least.value, rules))
    };
    // The first opening order below the minimum of each market.
    let mut small: Vec<(&PlaceOrderOpts, String)> = Vec::new();
    for order in orders {
        if rules.rounds_down
            && !closes(order)
            && !small.iter().any(|(known, _)| known.symbol == order.symbol)
            && let Some(reason) = row(order).or_else(|| worthless(order))
        {
            small.push((order, reason));
        }
    }
    let zero = orders
        .iter()
        .filter(nothing)
        // An opening order that is only too small is `small`; one with no size at all is named here.
        .filter(|order| {
            small.is_empty()
                || closes(order)
                || unusable(order.amount, whole(order), None).is_some()
        })
        .find_map(|order| Some(refused_with_its_batch(row(order)?, order, orders.len())));
    if let Some(reason) = zero {
        return Some(PlacementRefusal::Whole(reason));
    }
    if !small.is_empty() {
        let plain = |order: &PlaceOrderOpts| {
            order.trigger_price.is_none()
                && matches!(order.kind, OrderType::Limit | OrderType::Market)
        };
        // No order names its entry. One that closes what an unsent order would open may be its
        // exit, so it stays with it; a plain market close acts at once and never is.
        let alone = |order: &PlaceOrderOpts| {
            let exit_of = |entry: &PlaceOrderOpts| {
                entry.symbol == order.symbol && entry.side != order.side && !closes(entry)
            };
            closes(order)
                && ((plain(order) && order.kind == OrderType::Market)
                    || !orders.iter().any(exit_of))
        };
        let mut unsent = Vec::new();
        let mut said = Vec::new();
        let (mut ladder, mut exits) = (false, false);
        for (order, reason) in &small {
            let symbol = &order.symbol;
            let on_market =
                || (orders.iter().enumerate()).filter(|(_, order)| order.symbol == *symbol);
            let splits = on_market().any(|(_, order)| plain(order) && alone(order));
            let before = unsent.len();
            unsent.extend(
                on_market()
                    .filter(|(_, order)| !(splits && alone(order)))
                    .map(|(index, _)| index),
            );
            let count = on_market().filter(|(_, order)| !closes(order)).count();
            ladder |= count > 1;
            exits |= unsent.len() - before > count;
            let entries = if count == 1 {
                "it wasn't sent".to_owned()
            } else {
                format!("none of the {count} opening orders on that market were sent")
            };
            said.push(format!(
                "{reason} That is the {symbol} order, so {entries}."
            ));
        }
        let hint = if ladder {
            " Use fewer orders or a larger total."
        } else {
            ""
        };
        if unsent.len() == orders.len() {
            let (order, reason) = small.swap_remove(0);
            let reason = refused_with_its_batch(reason, order, orders.len());
            return Some(PlacementRefusal::Whole(format!("{reason}{hint}")));
        }
        unsent.sort_unstable();
        let exits = if exits {
            " Closes, stops and take profits that may belong to an unsent order weren't sent either."
        } else {
            ""
        };
        return Some(PlacementRefusal::Part {
            reason: format!("{}{exits}{hint}", said.join(" ")),
            unsent,
        });
    }
    let mut refusals = orders.iter().map(row);
    let first = refusals.next()??;
    refusals
        .all(|refusal| refusal.is_some())
        .then_some(PlacementRefusal::Whole(first))
}

/// An amend to `amount` of order `id` below its market's minimum. A symbol-routed
/// amend of an order the Store has not seen names its market but not its kind. On Spot it is
/// rounded down like any opening order; elsewhere it may be a stop, held only to one step.
pub fn amend_refusal(
    store: &Store,
    id: &str,
    symbol: Option<&str>,
    amount: Option<f64>,
    minimum: impl Fn(&Market, OrderType) -> OrderMinimum,
    rules: &SizeRules<'_>,
) -> Option<String> {
    let amount = amount?;
    let stored = store.order(id);
    // An unseen order without a symbol may be a stop of the whole position.
    let whole = stored.map_or(symbol.is_none(), |order| protective(order.kind));
    let named = stored.map(|order| order.symbol.as_str()).or(symbol);
    if let Some(reason) = unusable(amount, whole, named) {
        return Some(reason);
    }
    let Some(order) = stored else {
        let market = store.market(symbol?)?;
        return refusal(
            market,
            minimum(market, OrderType::Limit),
            amount,
            market.is_spot != Some(true),
            rules,
        );
    };
    if rules.ignores_size(order.kind, order.close) {
        return None;
    }
    let market = store.market(&order.symbol)?;
    refusal(
        market,
        minimum(market, order.kind),
        amount,
        resting_closing(order, Some(market)),
        rules,
    )
}

/// Checks every size of `command` and rounds its opening orders down. `Err` refuses the command;
/// otherwise what a placement leaves out and what was rounded. One copy serves every venue: the
/// generic checks above would each be compiled for each of them.
#[inline(never)]
pub(crate) fn settle_command(
    store: &Store,
    command: &mut Command,
    minimum: &dyn Fn(&Market, OrderType) -> OrderMinimum,
    rules: &SizeRules<'_>,
) -> Result<(Option<Held>, Vec<RoundedSize>), VenueError> {
    // An amend names the market where the venue's does.
    let (id, symbol, amount) = match command {
        Command::PlaceOrders { command, orders } => {
            let held = match placement_refusal(store, orders, minimum, rules) {
                Some(PlacementRefusal::Whole(reason)) => return Err(refused(reason)),
                Some(PlacementRefusal::Part { reason, unsent }) => {
                    Some(Held::take(*command, orders, reason, unsent))
                }
                None => None,
            };
            let rounded = if rules.rounds_down {
                round_openings_down(store, orders, minimum)
            } else {
                Vec::new()
            };
            return Ok((held, rounded));
        }
        Command::AmendOrder { id, amount, .. } => (id.as_str(), None, amount),
        Command::AmendOrderWithSymbol {
            id, symbol, amount, ..
        } => (id.as_str(), Some(symbol.as_str()), amount),
        _ => return Ok((None, Vec::new())),
    };
    if let Some(reason) = amend_refusal(store, id, symbol, *amount, minimum, rules) {
        return Err(refused(reason));
    }
    let rounded = if rules.rounds_down {
        round_amend_down(store, id, symbol, amount, minimum)
    } else {
        None
    };
    Ok((None, rounded.into_iter().collect()))
}

/// The refusal as the caller sees it: invalid input, and nothing was sent.
pub fn refused(reason: String) -> VenueError {
    VenueError::new(reason)
        .kind(ErrorKind::InvalidInput)
        .outcome(Outcome::NotSent)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Limits, MinMax, Precision};

    const NO_NAME: SizeRules<'static> = SizeRules {
        rounds_down: true,
        sizeless_close: false,
        close_stops_ignore_size: false,
        in_coins: &[],
        venue: None,
    };
    fn rules(venue: &str) -> SizeRules<'_> {
        SizeRules {
            venue: Some(venue),
            ..NO_NAME
        }
    }

    fn market(step: f64, min: f64) -> Market {
        Market {
            id: "BTCUSDT".into(),
            symbol: "BTCUSDT".into(),
            pretty_symbol: None,
            base: "BTC".into(),
            quote: "USDT".into(),
            active: true,
            precision: Precision {
                amount: step,
                price: 0.1,
            },
            limits: Limits {
                amount: MinMax { min, max: 100.0 },
                leverage: MinMax {
                    min: 1.0,
                    max: 100.0,
                },
                price: None,
            },
            contract_size: None,
            is_expiring: None,
            is_inverse: None,
            is_spot: None,
            is_perpetual: None,
            is_read_only: None,
            isolated_only: None,
            reduce_only_market: false,
            taker_fee: None,
            maker_fee: None,
        }
    }

    fn check(m: &Market, amount: f64, closing: bool) -> Option<String> {
        refusal(
            m,
            OrderMinimum::of_market(m),
            amount,
            closing,
            &rules("Bybit"),
        )
    }

    #[test]
    fn below_the_minimum_is_refused_naming_it() {
        let m = market(0.001, 0.001);
        assert_eq!(
            check(&m, 0.0003, false).as_deref(),
            Some("Order size 0.0003 BTC is below Bybit's minimum of 0.001 BTC.")
        );
        let m = market(0.001, 0.01);
        assert_eq!(
            check(&m, 0.005, false).as_deref(),
            Some("Order size 0.005 BTC is below Bybit's minimum of 0.01 BTC.")
        );
    }

    #[test]
    fn at_or_above_the_minimum_passes_including_float_noise() {
        let m = market(0.001, 0.01);
        assert_eq!(check(&m, 0.01, false), None);
        assert!(
            check(&m, 0.0095, false).is_some(),
            "an opening order is not rounded up to the minimum"
        );
        assert_eq!(check(&m, 0.0106, false), None);
        assert_eq!(check(&m, 0.1 + 0.2 - 0.29, false), None);
        assert_eq!(check(&m, 5.0, false), None);
    }

    #[test]
    fn an_order_is_held_to_the_step_where_the_minimum_is_below_it() {
        // Bitunix, Kraken futures and Phemex publish a minimum of 0.
        for min in [0.0, 0.0005] {
            let m = market(0.001, min);
            assert_eq!(
                check(&m, 0.0004, false).as_deref(),
                Some("Order size 0.0004 BTC is below Bybit's smallest order step of 0.001 BTC."),
                "{min}"
            );
            assert!(
                check(&m, 0.0006, false).is_some(),
                "{min}: an opening order is not rounded up to one step"
            );
            assert_eq!(
                check(&m, 0.0006, true),
                None,
                "{min}: a closing order rounds up to one step"
            );
        }
    }

    #[test]
    fn a_closing_order_is_held_to_the_step_not_the_minimum() {
        let m = market(0.001, 0.01);
        assert_eq!(check(&m, 0.005, true), None);
        assert_eq!(
            check(&m, 0.0003, true).as_deref(),
            Some("Order size 0.0003 BTC is below Bybit's smallest order step of 0.001 BTC.")
        );
    }

    #[test]
    fn a_zero_or_unusable_input_is_not_measured_against_the_step() {
        let m = market(0.001, 0.01);
        assert_eq!(check(&m, 0.0, true), None, "whole-position stop");
        assert_eq!(check(&m, f64::NAN, false), None);
        assert_eq!(check(&market(0.0, 0.01), 0.001, false), None);
        assert_eq!(check(&market(0.001, f64::NAN), 0.001, false), None);
    }

    #[test]
    fn contract_minimums_divide_out_the_contract_value() {
        let mut m = market(1.0, 1000.0);
        m.contract_size = Some(1000.0);
        let minimum = OrderMinimum::in_contracts(&m);
        assert_eq!(refusal(&m, minimum, 1.0, false, &rules("OKX")), None);
        assert_eq!(
            refusal(&m, minimum, 0.4, false, &rules("OKX")).as_deref(),
            Some("Order size 0.4 contracts is below OKX's minimum of 1 contract (1000 BTC).")
        );
        assert_eq!(
            refusal(&m, OrderMinimum::of_market(&m), 0.4, false, &NO_NAME).as_deref(),
            Some("Order size 0.4 BTC is below the market's minimum of 1000 BTC.")
        );
    }

    #[test]
    fn a_base_scaled_step_and_minimum_divide_out_to_whole_contracts() {
        let mut m = market(0.0001, 0.0005);
        m.contract_size = Some(0.0001);
        let minimum = OrderMinimum::scaled_to_contracts(&m);
        assert_eq!((minimum.step, minimum.amount), (1.0, 5.0));
        assert_eq!(refusal(&m, minimum, 5.0, false, &rules("MEXC")), None);
        assert_eq!(
            refusal(&m, minimum, 4.0, false, &rules("MEXC")).as_deref(),
            Some("Order size 4 contracts is below MEXC's minimum of 5 contracts (0.0005 BTC).")
        );
        assert_eq!(
            refusal(&m, minimum, 0.4, true, &rules("MEXC")).as_deref(),
            Some(
                "Order size 0.4 contracts is below MEXC's smallest order step of 1 contract (0.0001 BTC)."
            )
        );
    }

    #[test]
    fn a_value_minimum_becomes_an_amount_at_the_price() {
        let five = |m: &Market| OrderMinimum {
            value: 5.0,
            ..OrderMinimum::of_market(m)
        };
        let mut m = market(0.001, 0.001);
        assert_eq!(five(&m).amount_at(&m, 100.0), 0.05);
        assert_eq!(OrderMinimum::of_market(&m).amount_at(&m, 100.0), 0.0);
        assert_eq!(five(&m).required(&m, 100.0, false, 1), 0.05);
        assert_eq!(five(&m).required(&m, 100.0, true, 9), 0.001, "reducing");
        assert_eq!(five(&m).required(&m, 1e6, false, 1), 0.001, "amount binds");
        let binds = OrderMinimum {
            value_binds_reduces: true,
            ..five(&m)
        };
        assert_eq!(binds.required(&m, 100.0, true, 2), 0.05, "partial reduces");
        assert_eq!(binds.required(&m, 100.0, true, 1), 0.001, "a whole close");
        for unknown in [0.0, f64::NAN, -1.0] {
            assert_eq!(five(&m).amount_at(&m, unknown), 0.0, "{unknown}");
        }
        // A contract is worth `contract_size` base; an inverse one, that much quote.
        m.contract_size = Some(10.0);
        let contracts = OrderMinimum {
            value: 5.0,
            ..OrderMinimum::of_contract_market(&m)
        };
        assert_eq!(contracts.amount_at(&m, 0.5), 1.0);
        m.is_inverse = Some(true);
        m.contract_size = None;
        assert_eq!(five(&m).amount_at(&m, 100_000.0), 5.0);
    }

    #[test]
    fn the_size_check_does_not_read_the_value() {
        let m = market(0.001, 0.001);
        let minimum = OrderMinimum {
            value: 1e9,
            ..OrderMinimum::of_market(&m)
        };
        assert_eq!(refusal(&m, minimum, 0.001, false, &NO_NAME), None);
    }

    #[test]
    fn the_refusal_is_typed_invalid_input_and_not_sent() {
        let error = refused("below".into());
        assert_eq!(error.kind, Some(ErrorKind::InvalidInput));
        assert_eq!(error.outcome, Some(Outcome::NotSent));
    }

    fn store() -> Store {
        let mut store = Store::default();
        store.set_markets(vec![market(0.001, 0.01)]);
        store
    }

    /// One placement row, decoded through the public `PlaceOrderOpts` wire shape.
    fn row(symbol: &str, kind: &str, amount: f64, close: bool) -> PlaceOrderOpts {
        let side = if kind == "limit" { "buy" } else { "sell" };
        serde_json::from_str(&format!(
            r#"{{"symbol":"{symbol}","type":"{kind}","side":"{side}","amount":{amount},"price":90,"close":{close}}}"#
        ))
        .unwrap()
    }

    /// The refusal of a whole command.
    fn all(refusal: Option<PlacementRefusal>) -> Option<String> {
        refusal.map(|refusal| match refusal {
            PlacementRefusal::Whole(reason) => reason,
            split @ PlacementRefusal::Part { .. } => panic!("{split:?}"),
        })
    }

    fn placement(rows: &[PlaceOrderOpts]) -> Option<String> {
        all(placed(rows))
    }

    fn placed(rows: &[PlaceOrderOpts]) -> Option<PlacementRefusal> {
        placement_refusal(
            &store(),
            rows,
            |market, _| OrderMinimum::of_market(market),
            &rules("Bybit"),
        )
    }

    fn openings(rows: &mut [PlaceOrderOpts]) -> Vec<(f64, f64)> {
        round_openings_down(&store(), rows, |market, _| OrderMinimum::of_market(market))
            .into_iter()
            .map(|size| (size.entered, size.rounded))
            .collect()
    }

    #[test]
    fn openings_are_rounded_down_and_everything_that_reduces_keeps_its_size() {
        let step = store().market("BTCUSDT").unwrap().precision.amount;
        for kind in ["limit", "market", "conditional"] {
            let mut rows = [row("BTCUSDT", kind, step * 3.9, false)];
            assert_eq!(openings(&mut rows).len(), 1, "{kind}");
            assert_eq!(
                rows[0].amount,
                crate::num::adjust(step * 3.0, step),
                "{kind}"
            );
            assert_eq!(
                openings(&mut rows),
                [],
                "{kind}: rounding again changes nothing"
            );
        }
        for kind in ["stop_market", "take_profit_market", "trailing_stop_market"] {
            let mut rows = [row("BTCUSDT", kind, step * 3.9, false)];
            assert_eq!(openings(&mut rows), [], "{kind}");
            assert_eq!(rows[0].amount, step * 3.9, "{kind}");
        }
        let mut reduce = [row("BTCUSDT", "market", step * 3.9, false)];
        reduce[0].reduce_only = Some(true);
        let mut close = [row("BTCUSDT", "market", step * 3.9, true)];
        let mut pair = [row("BTCUSDT", "conditional", step * 3.9, false)];
        pair[0].price = None;
        (pair[0].stop_loss, pair[0].take_profit) = (Some(1.0), Some(2.0));
        for rows in [&mut reduce, &mut close, &mut pair] {
            assert_eq!(openings(rows), []);
            assert_eq!(rows[0].amount, step * 3.9);
        }
    }

    #[test]
    fn a_size_on_a_step_is_sent_bit_for_bit() {
        let step = store().market("BTCUSDT").unwrap().precision.amount;
        for n in 1..500 {
            let exact = f64::from(n) * step;
            for amount in [exact, exact.next_down(), exact.next_up()] {
                let mut rows = [row("BTCUSDT", "limit", amount, false)];
                assert_eq!(openings(&mut rows), [], "{amount}");
                assert_eq!(rows[0].amount.to_bits(), amount.to_bits());
            }
        }
        let mut unknown = [row("NOPE", "limit", step * 1.5, false)];
        assert_eq!(openings(&mut unknown), [], "an unlisted market has no step");
    }

    #[test]
    fn an_amend_rounds_a_new_size_down_only_on_an_opening_order() {
        let step = store().market("BTCUSDT").unwrap().precision.amount;
        let amend = |store: &Store, amount: Option<f64>| {
            let mut sent = amount;
            let told = round_amend_down(store, "1", None, &mut sent, |market, _| {
                OrderMinimum::of_market(market)
            });
            assert_eq!(told.is_some(), sent != amount);
            sent
        };
        let down = Some(crate::num::adjust(step * 3.0, step));
        let entered = Some(step * 3.9);
        assert_eq!(amend(&stored(OrderType::Limit, false), entered), down);
        assert_eq!(amend(&stored(OrderType::Conditional, false), entered), down);
        assert_eq!(amend(&stored(OrderType::Limit, true), entered), entered);
        assert_eq!(amend(&stored(OrderType::StopLoss, false), entered), entered);
        assert_eq!(
            amend(&store(), entered),
            entered,
            "an unseen order may be a stop"
        );
        // Spot holds no position, so an unseen order there is rounded down like any other.
        for (is_spot, sent) in [(Some(true), down), (None, entered)] {
            let mut spot = market(step, step);
            spot.is_spot = is_spot;
            let mut store = Store::default();
            store.set_markets(vec![spot]);
            let mut amount = entered;
            let symbol = Some("BTCUSDT");
            round_amend_down(&store, "1", symbol, &mut amount, |market, _| {
                OrderMinimum::of_market(market)
            });
            assert_eq!(amount, sent, "{is_spot:?}");
        }
        // A price-only amend, with or without the size named, keeps the exact size.
        assert_eq!(amend(&stored(OrderType::Limit, false), None), None);
        let mut odd = stored(OrderType::Limit, false);
        let mut order = odd.order("1").unwrap().clone();
        order.amount = step * 3.9;
        odd.upsert_order(order);
        assert_eq!(amend(&odd, entered), entered);
    }

    #[test]
    fn a_size_that_becomes_nothing_is_refused_whatever_the_flags() {
        let kinds = [
            "limit",
            "market",
            "conditional",
            "stop_market",
            "take_profit_market",
            "trailing_stop_market",
        ];
        let good = row("BTCUSDT", "limit", 1.0, false);
        for kind in kinds {
            for (close, reduce_only) in [(false, false), (false, true), (true, false), (true, true)]
            {
                let of = format!("{kind} close {close} reduceOnly {reduce_only}");
                let order = |amount: f64| {
                    let mut order = row("BTCUSDT", kind, amount, close);
                    order.reduce_only = Some(reduce_only);
                    order
                };
                let reason = placement(&[order(0.0003)]).expect(&of);
                assert!(reason.starts_with("Order size 0.0003 BTC is below"), "{of}");
                for batch in [[good.clone(), order(0.0003)], [order(0.0003), good.clone()]] {
                    let reason = placement(&batch).expect(&of);
                    assert!(
                        reason.contains("none of the 2 orders were sent."),
                        "{of}: {reason}"
                    );
                }
                // Only a typed 0 on a stop asks for the whole position.
                let typed = placement(&[order(0.0)]);
                if protective(order(0.0).kind) {
                    assert_eq!(typed, None, "{of}");
                } else {
                    assert_eq!(
                        typed.as_deref(),
                        Some("Order size 0 for BTCUSDT is not a valid size."),
                        "{of}"
                    );
                }
                // A negative zero is the same size as 0.
                let negative = placement(&[order(-0.0)]);
                assert_eq!(negative.is_some(), typed.is_some(), "{of}");
            }
        }
    }

    #[test]
    fn a_trailing_stop_is_held_to_the_step_not_the_minimum() {
        let trailing = |amount: f64| [row("BTCUSDT", "trailing_stop_market", amount, false)];
        assert_eq!(placement(&trailing(0.005)), None);
        assert!(placement(&trailing(0.0003)).is_some());
    }

    #[test]
    fn one_opening_row_below_the_minimum_refuses_its_batch_and_says_what_to_do() {
        let limit = |symbol: &str, amount: f64| row(symbol, "limit", amount, false);
        let (good, below) = (limit("BTCUSDT", 1.0), limit("BTCUSDT", 0.005));
        let reason = "Order size 0.005 BTC is below Bybit's minimum of 0.01 BTC.";
        assert_eq!(
            placement(std::slice::from_ref(&below)).as_deref(),
            Some(reason)
        );
        for batch in [
            [below.clone(), below.clone()],
            [below.clone(), good.clone()],
            [good.clone(), below.clone()],
        ] {
            assert_eq!(
                placement(&batch),
                Some(format!(
                    "{reason} That is the BTCUSDT order, so none of the 2 orders were sent. \
                     Use fewer orders or a larger total."
                ))
            );
        }
        // Each market is judged on its own; one the Store does not know is the venue's to report.
        for other in [
            limit("UNKNOWN", 0.005),
            row("ETHUSDT", "stop_market", 1.0, false),
        ] {
            let reason = format!("{reason} That is the BTCUSDT order, so it wasn't sent.");
            let unsent = vec![1];
            assert_eq!(
                placed(&[other, below.clone()]),
                Some(PlacementRefusal::Part { reason, unsent })
            );
        }
        // Closing orders alone never fall under it.
        let small = |kind: &str| row("BTCUSDT", kind, 0.005, true);
        assert_eq!(placement(&[small("market"), small("stop_market")]), None);
        // A row on a market the Store does not know is the venue's to report.
        assert_eq!(placement(&[limit("UNKNOWN", 0.005)]), None);
        // A size that is no size at all is named first.
        for rows in [[0.0, 0.005], [0.005, 0.0], [0.005, -0.0]] {
            let reason = placement(&rows.map(|amount| limit("BTCUSDT", amount))).unwrap();
            assert!(reason.contains("is not a valid size."), "{reason}");
        }
    }

    #[test]
    fn an_entry_below_the_minimum_takes_its_stops_with_it() {
        let below = "Order size 0.005 BTC is below Bybit's minimum of 0.01 BTC. That is the BTCUSDT \
                     order, so none of the";
        let entry = row("BTCUSDT", "limit", 0.005, false);
        let stop = row("BTCUSDT", "stop_market", 0.005, false);
        let profit = row("BTCUSDT", "take_profit_market", 0.005, false);
        // Binance's `closePosition`.
        let whole = row("BTCUSDT", "stop_market", 0.0, true);
        for batch in [
            vec![entry.clone(), stop.clone()],
            vec![stop.clone(), entry.clone()],
            vec![entry.clone(), stop.clone(), profit],
            vec![entry.clone(), whole],
        ] {
            let count = batch.len();
            assert_eq!(
                placement(&batch),
                Some(format!("{below} {count} orders were sent."))
            );
        }
        let good = row("BTCUSDT", "limit", 1.0, false);
        assert_eq!(
            placement(&[good, stop]),
            None,
            "a small stop refuses nothing"
        );
    }

    #[test]
    fn a_batch_that_also_closes_sends_only_what_stands_on_its_own() {
        let small = "Order size 0.005 BTC is below Bybit's minimum of 0.01 BTC. That is the BTCUSDT \
                     order, so";
        let kept = " Closes, stops and take profits that may belong to an unsent order weren't sent \
                    either.";
        let hint = " Use fewer orders or a larger total.";
        let part = |reason: String, unsent: &[usize]| {
            let unsent = unsent.to_vec();
            Some(PlacementRefusal::Part { reason, unsent })
        };
        let order = |kind: &str, side: OrderSide, amount: f64, reduce_only: bool| {
            let mut order = row("BTCUSDT", kind, amount, false);
            (order.side, order.reduce_only) = (side, Some(reduce_only));
            order
        };
        let entry = |amount| order("limit", OrderSide::Buy, amount, false);
        let close = order("market", OrderSide::Sell, 1.0, true);
        let stop = order("stop_market", OrderSide::Sell, 1.0, true);
        let profit = order("limit", OrderSide::Sell, 1.0, true);

        // A ladder beside a close: none of its rows, and nothing that may protect them.
        let ladder = [
            entry(1.0),
            close.clone(),
            entry(0.005),
            stop.clone(),
            entry(1.0),
        ];
        let reason =
            format!("{small} none of the 3 opening orders on that market were sent.{kept}{hint}");
        assert_eq!(placed(&ladder), part(reason, &[0, 2, 3, 4]));
        let alone = [close.clone(), entry(0.005)];
        assert_eq!(
            placed(&alone),
            part(format!("{small} it wasn't sent."), &[1])
        );
        let reason = format!("{small} it wasn't sent.{kept}");
        let batch = [close.clone(), entry(0.005), profit.clone()];
        assert_eq!(placed(&batch), part(reason, &[1, 2]));

        // Closing the other side, or another market, can't be the exit of the unsent order.
        let other_side = order("limit", OrderSide::Buy, 1.0, true);
        let other_stop = order("stop_market", OrderSide::Buy, 1.0, true);
        let batch = [other_side, other_stop, entry(0.005)];
        assert_eq!(
            placed(&batch),
            part(format!("{small} it wasn't sent."), &[2])
        );

        // Its own take profit and stop are no close of their own, so nothing is sent.
        for exits in [vec![profit.clone()], vec![stop, profit]] {
            let mut batch = vec![entry(0.005)];
            batch.extend(exits);
            let count = batch.len();
            assert_eq!(
                placement(&batch),
                Some(format!("{small} none of the {count} orders were sent."))
            );
        }
        // Nothing is left of the size: still only the opening order.
        let nothing = [close.clone(), entry(0.0003)];
        assert!(matches!(
            placed(&nothing),
            Some(PlacementRefusal::Part { unsent, .. }) if unsent == [1]
        ));
        assert_eq!(placed(&[close, entry(1.0)]), None);
        // A close with a trigger is a stop, not a plain close.
        let mut trigger = order("conditional", OrderSide::Buy, 1.0, true);
        trigger.trigger_price = Some(80.0);
        assert!(placement(&[trigger, entry(0.005)]).is_some());
    }

    #[test]
    fn an_opening_order_worth_too_little_refuses_only_its_own_market() {
        let mut listed = vec![market(0.001, 0.001), market(0.001, 0.001)];
        listed[1].symbol = "ETHUSDT".into();
        let mut store = Store::default();
        store.set_markets(listed);
        store.set_positions(Vec::new());
        store.reconcile_positions(true);
        let five = |market: &Market, _| OrderMinimum {
            value: 5.0,
            ..OrderMinimum::of_market(market)
        };
        let check =
            |rows: &[PlaceOrderOpts]| placement_refusal(&store, rows, five, &rules("Bybit"));
        // Worth 4.50 and 9.00 at 90.
        let (small, good) = (
            row("BTCUSDT", "limit", 0.05, false),
            row("BTCUSDT", "limit", 0.1, false),
        );
        let reason = "This order is worth $4.50, and Bybit's minimum is $5. The smallest size that \
                      works here is 0.056 BTC.";
        assert_eq!(check(std::slice::from_ref(&good)), None);
        assert_eq!(
            all(check(std::slice::from_ref(&small))).as_deref(),
            Some(reason)
        );
        // 17 of 20 are never placed.
        let ladder = [good.clone(), small.clone(), good.clone()];
        assert_eq!(
            all(check(&ladder)),
            Some(format!(
                "{reason} That is the BTCUSDT order, so none of the 3 orders were sent. Use fewer \
                 orders or a larger total."
            ))
        );
        let other = [
            row("ETHUSDT", "limit", 0.1, false),
            row("ETHUSDT", "stop_market", 0.1, false),
        ];
        let batch = [&ladder[..], &other[..]].concat();
        assert_eq!(
            check(&batch),
            Some(PlacementRefusal::Part {
                reason: format!(
                    "{reason} That is the BTCUSDT order, so none of the 3 opening orders on that market were sent. Use fewer orders or a larger total."
                ),
                unsent: vec![0, 1, 2],
            })
        );
        // What only reduces is left to the exchange.
        let mut reducing = small;
        reducing.reduce_only = Some(true);
        assert_eq!(check(&[good, reducing]), None);
    }

    #[test]
    fn the_size_named_works_for_every_order_of_the_ladder() {
        let mut store = Store::default();
        store.set_markets(vec![market(0.001, 0.001)]);
        store.set_positions(Vec::new());
        store.reconcile_positions(true);
        let five = |market: &Market, _| OrderMinimum {
            value: 5.0,
            ..OrderMinimum::of_market(market)
        };
        let ladder = |amount| {
            [90.0, 85.0, 80.0].map(|price| {
                let mut order = row("BTCUSDT", "limit", amount, false);
                order.price = Some(price);
                order
            })
        };
        let check =
            |rows: &[PlaceOrderOpts]| placement_refusal(&store, rows, five, &rules("Bybit"));
        // 0.056 would do for the first order, and be worth 4.48 at 80.
        assert_eq!(
            all(check(&ladder(0.055))).as_deref(),
            Some(
                "This order is worth $4.95, and Bybit's minimum is $5. The smallest size that works \
                 here is 0.063 BTC. That is the BTCUSDT order, so none of the 3 orders were sent. \
                 Use fewer orders or a larger total."
            )
        );
        assert!(check(&ladder(0.062)).is_some());
        assert_eq!(check(&ladder(0.063)), None);
    }

    #[test]
    fn on_spot_only_an_exit_that_sells_keeps_its_size() {
        let step = 0.001;
        let mut listed = market(step, step);
        listed.is_spot = Some(true);
        let mut store = Store::default();
        store.set_markets(vec![listed]);
        let sent = |kind: &str, side: OrderSide, reduce_only: bool, close: bool| {
            let mut rows = [row("BTCUSDT", kind, step * 1.5, close)];
            (rows[0].side, rows[0].reduce_only) = (side, Some(reduce_only));
            round_openings_down(&store, &mut rows, |market, _| {
                OrderMinimum::of_market(market)
            });
            rows[0].amount
        };
        for (reduce_only, close) in [(false, false), (true, false), (false, true)] {
            for kind in ["limit", "market", "stop_market", "take_profit_market"] {
                assert_eq!(
                    sent(kind, OrderSide::Buy, reduce_only, close),
                    step,
                    "{kind}"
                );
            }
            for kind in ["limit", "market"] {
                assert_eq!(
                    sent(kind, OrderSide::Sell, reduce_only, close),
                    step,
                    "{kind}"
                );
            }
            for kind in ["stop_market", "take_profit_market", "trailing_stop_market"] {
                let kept = sent(kind, OrderSide::Sell, reduce_only, close);
                assert_eq!(kept, step * 1.5, "{kind}");
            }
        }
    }

    #[test]
    fn a_spot_buy_stop_is_rounded_down_like_other_buys() {
        let step = 0.001;
        for (is_spot, side, sent) in [
            (Some(true), "buy", step),
            (Some(true), "sell", step * 1.5),
            (None, "buy", step * 1.5),
            (None, "sell", step * 1.5),
        ] {
            let mut listed = market(step, step);
            listed.is_spot = is_spot;
            let mut store = Store::default();
            store.set_markets(vec![listed]);
            for kind in ["stop_market", "take_profit_market", "trailing_stop_market"] {
                let mut rows = [row("BTCUSDT", kind, step * 1.5, false)];
                rows[0].side = if side == "buy" {
                    OrderSide::Buy
                } else {
                    OrderSide::Sell
                };
                let minimum = |market: &Market, _| OrderMinimum::of_market(market);
                round_openings_down(&store, &mut rows, minimum);
                assert_eq!(rows[0].amount, sent, "{is_spot:?} {side} {kind}");
                // The check reads it the same way: 0.6 of a step is nothing for a buy on Spot.
                rows[0].amount = step * 0.6;
                let refused = placement_refusal(&store, &rows, minimum, &rules("Bybit"));
                assert_eq!(refused.is_some(), sent == step, "{is_spot:?} {side} {kind}");
            }
        }
    }

    #[test]
    fn a_linked_pair_is_checked_and_sent_as_an_exit() {
        let mut pair = row("BTCUSDT", "conditional", 0.0006, false);
        pair.price = None;
        (pair.stop_loss, pair.take_profit) = (Some(80.0), Some(100.0));
        assert_eq!(placement(std::slice::from_ref(&pair)), None);
        assert_eq!(openings(&mut [pair]), []);
    }

    #[test]
    fn a_close_stop_is_sent_where_the_venue_ignores_its_size() {
        let ignoring = SizeRules {
            close_stops_ignore_size: true,
            in_coins: &[],
            ..rules("Binance")
        };
        let check = |rows: &[PlaceOrderOpts]| {
            let minimum = |market: &Market, _| OrderMinimum::of_market(market);
            all(placement_refusal(&store(), rows, minimum, &ignoring))
        };
        let good = row("BTCUSDT", "limit", 1.0, false);
        for kind in ["stop_market", "take_profit_market"] {
            let close = row("BTCUSDT", kind, 0.0003, true);
            assert_eq!(check(std::slice::from_ref(&close)), None, "{kind}");
            assert_eq!(check(&[good.clone(), close.clone()]), None, "{kind}");
            assert!(placement(&[close]).is_some(), "{kind}: where it counts");
            assert!(check(&[row("BTCUSDT", kind, 0.0003, false)]).is_some());
            assert!(check(&[row("BTCUSDT", kind, -1.0, true)]).is_some());
        }
        for kind in ["trailing_stop_market", "market"] {
            assert!(check(&[row("BTCUSDT", kind, 0.0003, true)]).is_some());
        }
    }

    #[test]
    fn a_venue_that_keeps_the_old_rounding_keeps_the_old_check() {
        let old = SizeRules {
            rounds_down: false,
            ..rules("Bitrue")
        };
        let check = |rows: &[PlaceOrderOpts]| {
            let mut store = Store::default();
            store.set_markets(vec![market(0.001, 0.001)]);
            let minimum = |market: &Market, _| OrderMinimum::of_market(market);
            all(placement_refusal(&store, rows, minimum, &old))
        };
        let limit = |amount| row("BTCUSDT", "limit", amount, false);
        assert_eq!(check(&[limit(0.0006)]), None, "rounds up to one step");
        assert!(check(&[limit(0.0004)]).is_some());
    }

    #[test]
    fn a_stop_that_rounds_to_zero_refuses_its_whole_batch() {
        let limit = row("BTCUSDT", "limit", 1.0, false);
        for (kind, name) in [
            ("stop_market", "stop loss"),
            ("take_profit_market", "take profit"),
            ("trailing_stop_market", "trailing stop"),
        ] {
            let stop = |amount| row("BTCUSDT", kind, amount, false);
            for batch in [
                [limit.clone(), stop(0.0003)],
                [stop(0.0003), limit.clone()],
                [stop(0.01), stop(0.0003)],
            ] {
                assert_eq!(
                    placement(&batch).as_deref(),
                    Some(
                        format!(
                            "Order size 0.0003 BTC is below Bybit's smallest order step of 0.001 BTC. \
                             That is the BTCUSDT {name}, so none of the 2 orders were sent."
                        )
                        .as_str()
                    ),
                    "{kind}"
                );
            }
            // One step, and the half step that rounds up to one, are sized stops.
            for amount in [0.001, 0.0005] {
                assert_eq!(placement(&[limit.clone(), stop(amount)]), None, "{kind}");
            }
            assert!(placement(&[limit.clone(), stop(0.000_499)]).is_some());
            assert_eq!(placement(&[limit.clone(), stop(0.0)]), None, "{kind}");
            let close = row("BTCUSDT", kind, 0.0003, true);
            assert!(placement(&[limit.clone(), close]).is_some(), "{kind}");
        }
    }

    #[test]
    fn a_batch_stop_of_part_of_a_contract_is_refused() {
        let mut m = market(1.0, 0.01);
        m.contract_size = Some(0.01);
        let mut store = Store::default();
        store.set_markets(vec![m]);
        let place = |amount| {
            let rows = [
                row("BTCUSDT", "limit", 3.0, false),
                row("BTCUSDT", "stop_market", amount, false),
            ];
            all(placement_refusal(
                &store,
                &rows,
                |market, _| OrderMinimum::in_contracts(market),
                &rules("OKX"),
            ))
        };
        assert_eq!(
            place(0.4).as_deref(),
            Some(
                "Order size 0.4 contracts is below OKX's smallest order step of 1 contract (0.01 BTC). \
                 That is the BTCUSDT stop loss, so none of the 2 orders were sent."
            )
        );
        assert_eq!(place(0.5), None);
        assert_eq!(place(1.0), None);
    }

    #[test]
    fn a_negative_or_unreadable_size_refuses_the_command() {
        let store = stored(OrderType::StopLoss, true);
        for (amount, shown) in [
            (-0.0003, "-0.0003"),
            (-1.0, "-1"),
            (f64::NAN, "NaN"),
            (f64::INFINITY, "Infinity"),
            (f64::NEG_INFINITY, "-Infinity"),
        ] {
            for (symbol, kind, name) in [
                ("BTCUSDT", "stop_market", "stop loss"),
                ("UNKNOWN", "limit", "order"),
            ] {
                let mut bad = row(symbol, kind, 1.0, false);
                bad.amount = amount;
                let good = row("BTCUSDT", "limit", 1.0, false);
                let reason = format!("Order size {shown} for {symbol} is not a valid size.");
                assert_eq!(
                    placement(std::slice::from_ref(&bad)).as_deref(),
                    Some(reason.as_str())
                );
                assert_eq!(
                    placement(&[good, bad]),
                    Some(format!(
                        "{reason} That is the {symbol} {name}, so none of the 2 orders were sent."
                    ))
                );
            }
            assert_eq!(
                amend(&store, "1", None, amount),
                Some(format!(
                    "Order size {shown} for BTCUSDT is not a valid size."
                ))
            );
            assert_eq!(
                amend(&store, "unseen", None, amount),
                Some(format!("Order size {shown} is not a valid size."))
            );
        }
        assert_eq!(amend(&store, "1", None, 0.0), None, "whole position");
    }

    fn stored(kind: OrderType, reduce_only: bool) -> Store {
        use crate::model::{OrderSide, OrderStatus};
        let mut store = store();
        store.upsert_order(crate::model::Order {
            id: "1".into(),
            parent_id: None,
            status: OrderStatus::Open,
            symbol: "BTCUSDT".into(),
            kind,
            side: OrderSide::Sell,
            price: 90.0,
            amount: 1.0,
            filled: 0.0,
            remaining: 1.0,
            reduce_only,
            close: None,
            client_order_id: None,
            time_in_force: None,
            last_update: 0.0,
            trigger_type: None,
            take_profit: None,
            stop_loss: None,
            extra: None,
        });
        store
    }

    fn amend(store: &Store, id: &str, symbol: Option<&str>, amount: f64) -> Option<String> {
        amend_refusal(
            store,
            id,
            symbol,
            Some(amount),
            |market, _| OrderMinimum::of_market(market),
            &rules("Bybit"),
        )
    }

    #[test]
    fn an_amend_of_a_reduce_only_or_protective_order_is_held_to_the_step() {
        for (kind, reduce_only) in [
            (OrderType::Limit, true),
            (OrderType::StopLoss, false),
            (OrderType::TakeProfit, false),
            (OrderType::TrailingStopLoss, false),
        ] {
            let store = stored(kind, reduce_only);
            assert_eq!(amend(&store, "1", None, 0.005), None, "{kind:?}");
            assert_eq!(
                amend(&store, "1", None, 0.0003).as_deref(),
                Some("Order size 0.0003 BTC is below Bybit's smallest order step of 0.001 BTC."),
                "{kind:?}"
            );
        }
        let plain = stored(OrderType::Limit, false);
        assert_eq!(
            amend(&plain, "1", None, 0.005).as_deref(),
            Some("Order size 0.005 BTC is below Bybit's minimum of 0.01 BTC.")
        );
    }

    #[test]
    fn an_amend_to_nothing_is_refused_whatever_the_orders_flags() {
        for kind in [OrderType::Limit, OrderType::StopLoss, OrderType::TakeProfit] {
            for (close, reduce_only) in [(false, false), (false, true), (true, false), (true, true)]
            {
                let of = format!("{kind:?} close {close} reduceOnly {reduce_only}");
                let mut store = stored(kind, reduce_only);
                let mut order = store.order("1").unwrap().clone();
                order.close = Some(close);
                store.upsert_order(order);
                assert!(amend(&store, "1", None, 0.0003).is_some(), "{of}");
                let typed = amend(&store, "1", None, 0.0);
                assert_eq!(typed.is_none(), protective(kind), "{of}: {typed:?}");
            }
        }
        assert!(amend(&store(), "unseen", Some("BTCUSDT"), 0.0).is_some());
    }

    #[test]
    fn a_symbol_routed_amend_of_an_unseen_order_is_held_to_the_step_of_its_market() {
        let store = store();
        assert_eq!(
            amend(&store, "unseen", None, 0.0003),
            None,
            "no market known"
        );
        assert_eq!(amend(&store, "unseen", Some("BTCUSDT"), 0.005), None);
        assert_eq!(
            amend(&store, "unseen", Some("BTCUSDT"), 0.0003).as_deref(),
            Some("Order size 0.0003 BTC is below Bybit's smallest order step of 0.001 BTC.")
        );
    }
}
