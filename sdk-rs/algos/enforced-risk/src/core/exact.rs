//! TS: enforcedRisk.ts's exact venue worlds (TEAL-491), `MAX_EXACT_ENTRIES` through
//! `exactVenueWorlds`: the opening gate and the listed committed loss consult them.

use std::cell::Cell;
use std::collections::HashMap;
use std::rc::Rc;

use safe_cex_num::{math_max, math_min};

use super::exposure::{
    LOSS_SIDE_STOP, WORKING_STOP, entry_side_of, farther_of, is_partly_stopped,
    is_working_opening_order, listed_size_of, listed_stop_of, prices_entry_stop, resolve_max_loss,
    taker_fee_of, valid_or_undefined, valid_price, valid_size, waiting_entry_stops,
};
use super::small_stop::{is_small, minimum_of};
use super::{EPSILON, LOSS_EPSILON, SidePosition, StopOverride};
use crate::attached_legs::is_waiting_entry_leg;
use crate::currency::{pnl_in_risk_currency, position_value_in_risk_currency};
use crate::settings::EnforcedPolicy;
use crate::types::{Book, Leg, Order, OrderStopScope, OrderType, PositionSide, StopSize};

/// Entries past which the venue's worlds are not listed.
pub(crate) const MAX_EXACT_ENTRIES: usize = 4;
/// Sized stops a bracket may replace, past which the venue's worlds are not listed.
pub(crate) const MAX_EXACT_SIZED_STOPS: usize = 3;
/// Walk steps one decision spends listing worlds, past which they are not priced.
pub(crate) const MAX_EXACT_STEPS: i64 = 60_000;

/// TS: ExactBudget. Shared by every listing of one decision, so it is spent through `&`.
#[derive(Debug)]
pub(crate) struct ExactBudget {
    pub(crate) steps: Cell<i64>,
}

impl ExactBudget {
    pub(crate) fn fresh() -> Self {
        ExactBudget {
            steps: Cell::new(MAX_EXACT_STEPS),
        }
    }
}

/// TS: ExactStop.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ExactStop {
    pub(crate) id: String,
    pub(crate) price: f64,
    pub(crate) exit: f64,
    pub(crate) size: StopSize,
    pub(crate) bracket: bool,
    pub(crate) position: bool,
}

/// TS: ExactEntry. `price` undefined fills at once; `index` undefined surely fills (a heard fill).
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ExactEntry {
    pub(crate) id: String,
    pub(crate) index: Option<usize>,
    pub(crate) price: Option<f64>,
    pub(crate) fill_price: f64,
    pub(crate) size: f64,
    pub(crate) partial: bool,
    pub(crate) bracket: Option<f64>,
}

/// TS: ExactScope. `replaces`: the sized stop ids in insertion order. `keeps_partials`: earlier Partial brackets keep
/// working beside this Full one, as on Bybit (TEAL-559).
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum ExactScope {
    PerOrder,
    Full {
        replaces: Vec<String>,
        keeps_partials: bool,
    },
}

/// TS: ExactDrop.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ExactDrop {
    None,
    Position,
    All,
}

/// TS: ExactConfigs. A quantity in each of a world's fill configurations.
pub(crate) type ExactConfigs = Vec<f64>;

/// One corner of an `ExactFills`: what reads an affine quantity there, and the sides it lies on.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ExactCorner {
    weights: ExactConfigs,
    tight: u32,
}

/// TS: ExactFills. The part of the fill box a walk stands for once a sized stop has flattened some fills and not others;
/// `None` beside it is every fill.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ExactFills {
    corners: Vec<ExactCorner>,
    cuts: u32,
}

/// TS: ExactLeaf.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ExactLeaf {
    pub(crate) total: ExactConfigs,
    pub(crate) fills: Option<Rc<ExactFills>>,
}

/// TS: ExactWorld. The TS `Map`s are insertion-ordered `Vec`s of pairs.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ExactWorld {
    /// A JS 32-bit mask over the book's entries.
    pub(crate) kept: u32,
    pub(crate) order: String,
    pub(crate) scopes: Vec<(String, ExactScope)>,
    pub(crate) drop: ExactDrop,
    pub(crate) loss: f64,
    pub(crate) leaves: Rc<Vec<ExactLeaf>>,
    pub(crate) partial: bool,
    pub(crate) closed: f64,
    pub(crate) stranded: Vec<(String, f64)>,
    /// The choices the walk met, as bits (`choices_of`): a world that makes the same of these walks the same.
    pub(crate) met: u32,
}

/// `exactVenueWorlds`'s result (`sized` is a TS `ReadonlySet<string>`, insertion order).
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ExactWorlds {
    pub(crate) worlds: Vec<ExactWorld>,
    pub(crate) sized: Vec<String>,
    pub(crate) max_loss: f64,
}

/// `exactVenueWorlds`'s `opening`, with its own attached stop: held from the start, or resting on the loss side.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ExactOpening {
    pub(crate) legs: Vec<Leg>,
    pub(crate) attached_stop: Option<f64>,
}

#[derive(Default)]
pub(crate) struct ExactOptions<'a> {
    pub(crate) stop_override: Option<&'a StopOverride>,
    pub(crate) opening: Option<&'a ExactOpening>,
    pub(crate) budget: Option<&'a ExactBudget>,
    /// Same-size closer proof: independent single-term reservations and indivisible at-once ties.
    pub(crate) closer_terms: bool,
}

/// The `RangeError` thrown inside the listing past its budget.
struct Abort;

/// `Set.prototype.has` on numbers.
fn same_value_zero(a: f64, b: f64) -> bool {
    a == b || (a.is_nan() && b.is_nan())
}

/// TS: bracketScopes. Each filled bracketed entry's scope, the first entry's choice varying fastest and its row last.
fn bracket_scopes<'a>(
    filled: &'a [Rc<ExactEntry>],
    choices: &'a [ExactScope],
) -> impl Iterator<Item = Vec<(&'a ExactEntry, &'a ExactScope)>> {
    let bracketed: Vec<&ExactEntry> = filled
        .iter()
        .map(Rc::as_ref)
        .filter(|entry| entry.bracket.is_some())
        .collect();
    (0..choices.len().pow(bracketed.len() as u32)).map(move |mut nth| {
        let mut scopes: Vec<_> = bracketed
            .iter()
            .map(|entry| {
                let scope = &choices[nth % choices.len()];
                nth /= choices.len();
                (*entry, scope)
            })
            .collect();
        scopes.reverse();
        scopes
    })
}

/// TS: WalkStop (exact): a venue stop or a filled entry's bracket, sized per configuration.
#[derive(Clone)]
struct LiveStop {
    id: String,
    price: f64,
    exit: f64,
    /// `None` is `'whole'`.
    size: Option<ExactConfigs>,
    bracket: bool,
    position: bool,
}

/// TS: WalkLot.
#[derive(Clone)]
struct WalkLot {
    sizes: Vec<f64>,
    price: f64,
    id: String,
}

/// A world's choices as bits: whether a flat drops Full brackets and Partial ones, then for each bracketed entry
/// (`Venue::scope_bit`) whether its bracket is Full, whether it keeps Partial brackets, and each sized stop it replaces.
const DROPS_FULL: u32 = 1;
const DROPS_PARTIAL: u32 = 2;

/// What every world of one listing walks beside.
struct Venue<'a> {
    ctx: &'a crate::currency::RiskCurrencyContext,
    is_long: bool,
    position: &'a SidePosition,
    lot: f64,
    fee_rate: f64,
    budget: &'a ExactBudget,
    stops: &'a [ExactStop],
    buffer: f64,
    /// At-once fills join the event queue, preserving their world's relative order.
    at_once_reference: Option<f64>,
    sized_ids: &'a [String],
    /// The bracketed entries' ids, in the book's order.
    bracketed: &'a [String],
}

/// One world's walk state (`walkWorld`'s closures).
struct WorldWalk<'v, 'a> {
    venue: &'v Venue<'a>,
    parts: Vec<Rc<ExactEntry>>,
    configs: usize,
    scopes: Vec<(String, ExactScope)>,
    drop: ExactDrop,
    worst: f64,
    closed_most: f64,
    stranded: Vec<(String, f64)>,
    leaves: Vec<ExactLeaf>,
    met: u32,
}

impl Venue<'_> {
    fn after(&self, a: f64, b: f64) -> bool {
        if self.is_long { a < b } else { a > b }
    }
    fn market_exit(&self, price: f64) -> f64 {
        price
            * if self.is_long {
                1.0 - self.buffer
            } else {
                1.0 + self.buffer
            }
    }
    fn fee(&self, size: f64, price: f64) -> f64 {
        position_value_in_risk_currency(self.ctx, size, price).abs() * self.fee_rate
    }
    fn loss(&self, size: f64, entry: f64, exit: f64) -> f64 {
        -pnl_in_risk_currency(self.ctx, size, entry, exit, self.is_long)
    }

    fn event_price(&self, entry: &ExactEntry) -> Option<f64> {
        entry.price.or(self.at_once_reference)
    }

    fn scope_bit(&self, entry: &str) -> usize {
        let nth = self.bracketed.iter().position(|id| id == entry);
        2 + nth.expect("a bracketed entry") * (2 + self.sized_ids.len())
    }

    /// TS: choicesOf.
    fn choices_of(&self, scopes: &[(String, ExactScope)], drop: ExactDrop) -> u32 {
        let drops = match drop {
            ExactDrop::None => 0,
            ExactDrop::Position => DROPS_FULL,
            ExactDrop::All => DROPS_FULL | DROPS_PARTIAL,
        };
        scopes.iter().fold(drops, |choices, (id, scope)| {
            let ExactScope::Full {
                replaces,
                keeps_partials,
            } = scope
            else {
                return choices;
            };
            let sized = self.sized_ids.iter().enumerate();
            let replaced = sized.fold(0, |bits, (i, id)| {
                bits | if replaces.contains(id) { 4 << i } else { 0 }
            });
            choices | (1 | if *keeps_partials { 2 } else { 0 } | replaced) << self.scope_bit(id)
        })
    }

    /// TS: walkWorld (exact).
    fn walk_world(
        &self,
        kept: u32,
        order: &[Rc<ExactEntry>],
        filled: &[Rc<ExactEntry>],
        scopes: Vec<(String, ExactScope)>,
        drop: ExactDrop,
    ) -> Result<ExactWorld, Abort> {
        let parts: Vec<Rc<ExactEntry>> = filled
            .iter()
            .filter(|entry| entry.partial)
            .cloned()
            .collect();
        let configs = parts.len() + 1;
        let mut world = WorldWalk {
            venue: self,
            parts,
            configs,
            scopes,
            drop,
            worst: f64::NEG_INFINITY,
            closed_most: 0.0,
            stranded: Vec::new(),
            leaves: Vec::new(),
            met: 0,
        };
        let initial_order = if self.at_once_reference.is_some() {
            &[]
        } else {
            order
        };
        let lots: Vec<WalkLot> = self
            .position
            .lots
            .iter()
            .map(|lot| WalkLot {
                sizes: vec![lot.size; configs],
                price: lot.price,
                id: "position".into(),
            })
            .chain(initial_order.iter().map(|entry| WalkLot {
                sizes: world.sizes_of(entry),
                price: entry.fill_price,
                id: entry.id.clone(),
            }))
            .collect();
        let total = initial_order
            .iter()
            .fold(vec![0.0; configs], |total, entry| {
                let sizes = world.sizes_of(entry);
                total
                    .iter()
                    .enumerate()
                    .map(|(c, value)| value + self.fee(sizes[c], entry.fill_price))
                    .collect()
            });
        let initial: Vec<Rc<LiveStop>> = self
            .stops
            .iter()
            .filter(|stop| !stop.position || self.position.native_size > EPSILON)
            .map(|stop| {
                Rc::new(LiveStop {
                    id: stop.id.clone(),
                    price: stop.price,
                    exit: stop.exit,
                    size: match stop.size {
                        StopSize::Whole => None,
                        StopSize::Native(size) => Some(vec![size; configs]),
                    },
                    bracket: stop.bracket,
                    position: stop.position,
                })
            })
            .collect();
        let live = initial_order
            .iter()
            .fold(initial, |live, entry| world.bracket_on(&live, entry));
        let queue: Vec<Rc<ExactEntry>> = filled
            .iter()
            .filter(|entry| entry.price.is_some())
            .chain(order.iter().filter(|_| self.at_once_reference.is_some()))
            .cloned()
            .collect();
        world.walk(lots, total, live, queue, None)?;
        Ok(ExactWorld {
            kept,
            order: order
                .iter()
                .map(|entry| entry.id.clone())
                .collect::<Vec<_>>()
                .join(","),
            scopes: world.scopes,
            drop,
            loss: world.worst,
            leaves: Rc::new(world.leaves),
            partial: configs > 1,
            closed: world.closed_most,
            stranded: world.stranded,
            met: world.met,
        })
    }
}

impl WorldWalk<'_, '_> {
    /// An entry's fill in each configuration: whole, but one lot where it alone fills in part.
    fn sizes_of(&self, entry: &Rc<ExactEntry>) -> Vec<f64> {
        (0..self.configs)
            .map(|c| {
                if c > 0 && Rc::ptr_eq(&self.parts[c - 1], entry) {
                    self.venue.lot
                } else {
                    entry.size
                }
            })
            .collect()
    }

    fn sum(&self, lots: &[WalkLot]) -> Vec<f64> {
        (0..self.configs)
            .map(|c| lots.iter().fold(0.0, |total, held| total + held.sizes[c]))
            .collect()
    }

    /// A filled entry's bracket joins the stops: its own size, or the whole trade in place of the stops it replaces.
    fn bracket_on(&mut self, live: &[Rc<LiveStop>], entry: &Rc<ExactEntry>) -> Vec<Rc<LiveStop>> {
        let Some(bracket) = entry.bracket else {
            return live.to_vec();
        };
        let scope = self
            .scopes
            .iter()
            .find(|(id, _)| *id == entry.id)
            .map(|(_, scope)| scope);
        let at = self.venue.scope_bit(&entry.id);
        self.met |= 1 << at;
        if matches!(scope, Some(ExactScope::Full { .. })) {
            for stop in live {
                if stop.bracket {
                    self.met |= if stop.position { 0 } else { 2 << at };
                    continue;
                }
                for (i, id) in self.venue.sized_ids.iter().enumerate() {
                    self.met |= if *id == stop.id { 4 << (at + i) } else { 0 };
                }
            }
        }
        let own = |size: Option<ExactConfigs>, position: bool| LiveStop {
            id: format!("bracket:{}", entry.id),
            price: bracket,
            exit: self.venue.market_exit(bracket),
            size,
            bracket: true,
            position,
        };
        match scope {
            Some(ExactScope::Full {
                replaces,
                keeps_partials,
            }) => live
                .iter()
                .filter(|stop| {
                    if stop.bracket {
                        *keeps_partials && !stop.position
                    } else {
                        stop.size.is_some() && !replaces.contains(&stop.id)
                    }
                })
                .cloned()
                .chain(std::iter::once(Rc::new(own(None, true))))
                .collect(),
            _ => live
                .iter()
                .cloned()
                .chain(std::iter::once(Rc::new(own(
                    Some(self.sizes_of(entry)),
                    false,
                ))))
                .collect(),
        }
    }

    fn walk(
        &mut self,
        lots: Vec<WalkLot>,
        total: ExactConfigs,
        live: Vec<Rc<LiveStop>>,
        queue: Vec<Rc<ExactEntry>>,
        fills: Option<Rc<ExactFills>>,
    ) -> Result<(), Abort> {
        let venue = self.venue;
        venue
            .budget
            .steps
            .set(venue.budget.steps.get() - self.configs as i64);
        if venue.budget.steps.get() < 0 {
            return Err(Abort);
        }
        let mut price: Option<f64> = None;
        for at in queue
            .iter()
            .filter_map(|entry| venue.event_price(entry))
            .chain(live.iter().map(|stop| stop.price))
        {
            if price.is_none_or(|price| venue.after(price, at)) {
                price = Some(at);
            }
        }
        let Some(price) = price else {
            self.closed_most = math_max(self.closed_most, total[0]);
            if affine_most(&self.sum(&lots), fills.as_deref()) > EPSILON {
                for held in &lots {
                    if held.sizes[0] > EPSILON {
                        match self.stranded.iter_mut().find(|(id, _)| *id == held.id) {
                            Some(row) => row.1 = math_max(row.1, held.sizes[0]),
                            None => self
                                .stranded
                                .push((held.id.clone(), math_max(0.0, held.sizes[0]))),
                        }
                    }
                }
                self.worst = f64::INFINITY;
                return Ok(());
            }
            self.worst = math_max(self.worst, affine_most(&total, fills.as_deref()));
            let leaf = ExactLeaf { total, fills };
            if !self.leaves.contains(&leaf) {
                self.leaves.push(leaf);
            }
            return Ok(());
        };
        for entry in &queue {
            if venue.event_price(entry) != Some(price) {
                continue;
            }
            if entry.price.is_none()
                && !queue
                    .iter()
                    .find(|other| other.price.is_none())
                    .is_some_and(|first| Rc::ptr_eq(first, entry))
            {
                continue;
            }
            let sizes = self.sizes_of(entry);
            let mut next_lots = lots.clone();
            next_lots.push(WalkLot {
                sizes: sizes.clone(),
                price: entry.fill_price,
                id: entry.id.clone(),
            });
            let next_total = total
                .iter()
                .enumerate()
                .map(|(c, value)| value + venue.fee(sizes[c], entry.fill_price))
                .collect();
            let next_live = self.bracket_on(&live, entry);
            let next_queue = queue
                .iter()
                .filter(|other| !Rc::ptr_eq(other, entry))
                .cloned()
                .collect();
            self.walk(next_lots, next_total, next_live, next_queue, fills.clone())?;
        }
        for stop in &live {
            if stop.price != price {
                continue;
            }
            let held_sizes = self.sum(&lots);
            // closing all it holds flattens the trade; where the stop's size does that at some fills only, each part is walked
            let over: Option<Vec<f64>> = stop.size.as_ref().map(|size| {
                held_sizes
                    .iter()
                    .zip(size)
                    .map(|(held, size)| held - size)
                    .collect()
            });
            let branches = match over {
                Some(over) if affine_most(&over, fills.as_deref()) > EPSILON => {
                    if affine_least(&over, fills.as_deref()) > EPSILON {
                        vec![(false, fills.clone())]
                    } else {
                        let part = |sign| Some(Rc::new(fills_where(&over, sign, fills.as_deref())));
                        vec![(true, part(1.0)), (false, part(-1.0))]
                    }
                }
                _ => vec![(true, fills.clone())],
            };
            for (flat, fills) in branches {
                let mut held = lots.clone();
                let last = held.len().wrapping_sub(1);
                // a configuration outside `fills` may close more than it holds: the last lot goes below nothing, so every
                // quantity stays affine and its corners read true
                let closed: Vec<f64> = total
                    .iter()
                    .enumerate()
                    .map(|(c, value)| {
                        let mut left = match (&stop.size, flat) {
                            (Some(size), false) => size[c],
                            _ => held_sizes[c],
                        };
                        let mut sum = value + left.signum() * venue.fee(left, stop.exit);
                        for (i, lot) in held.iter_mut().enumerate() {
                            let take = if flat {
                                lot.sizes[c]
                            } else if i == last {
                                left
                            } else {
                                math_min(lot.sizes[c], left)
                            };
                            sum += venue.loss(take, lot.price, stop.exit);
                            lot.sizes[c] -= take;
                            left -= take;
                        }
                        sum
                    })
                    .collect();
                let mut rest: Vec<Rc<LiveStop>> = live
                    .iter()
                    .filter(|other| !Rc::ptr_eq(other, stop))
                    .cloned()
                    .collect();
                if flat {
                    for other in rest.iter().filter(|other| other.bracket) {
                        self.met |= if other.position {
                            DROPS_FULL
                        } else {
                            DROPS_PARTIAL
                        };
                    }
                    let drop = self.drop;
                    rest.retain(|other| {
                        if other.bracket {
                            drop == ExactDrop::None
                                || (drop == ExactDrop::Position && !other.position)
                        } else {
                            !other.position
                        }
                    });
                }
                let held: Vec<WalkLot> = held
                    .into_iter()
                    .filter(|lot| lot.sizes.iter().any(|size| size.abs() > EPSILON))
                    .collect();
                self.walk(held, closed, rest, queue.clone(), fills)?;
            }
        }
        Ok(())
    }
}

/// TS: affineAt.
fn affine_at(values: &[f64], weights: &[f64]) -> f64 {
    values
        .iter()
        .zip(weights)
        .fold(0.0, |sum, (value, weight)| sum + value * weight)
}

/// TS: affineMost. The most an affine quantity reaches over `fills`.
pub(crate) fn affine_most(values: &[f64], fills: Option<&ExactFills>) -> f64 {
    match fills {
        Some(fills) => fills
            .corners
            .iter()
            .fold(f64::NEG_INFINITY, |most, corner| {
                math_max(most, affine_at(values, &corner.weights))
            }),
        None => values[1..].iter().fold(values[0], |most, value| {
            most + math_max(0.0, value - values[0])
        }),
    }
}

/// TS: affineLeast.
pub(crate) fn affine_least(values: &[f64], fills: Option<&ExactFills>) -> f64 {
    match fills {
        Some(fills) => fills.corners.iter().fold(f64::INFINITY, |least, corner| {
            math_min(least, affine_at(values, &corner.weights))
        }),
        None => values[1..].iter().fold(values[0], |least, value| {
            least + math_min(0.0, value - values[0])
        }),
    }
}

/// TS: everyFill. Every fill of `parts` entries, each at its size or one lot.
fn every_fill(parts: usize) -> ExactFills {
    let corners = (0..1u32 << parts)
        .map(|lots| {
            let in_part = |i: usize| (lots >> i) & 1;
            ExactCorner {
                weights: std::iter::once(1.0 - f64::from(lots.count_ones()))
                    .chain((0..parts).map(|i| f64::from(in_part(i))))
                    .collect(),
                tight: (0..parts).fold(0, |sides, i| sides | (1 << (2 * i as u32 + in_part(i)))),
            }
        })
        .collect();
    ExactFills { corners, cuts: 0 }
}

/// TS: fillsWhere. The part of `fills` where an affine quantity is at most nothing (`sign` 1) or at least nothing (-1).
fn fills_where(values: &[f64], sign: f64, fills: Option<&ExactFills>) -> ExactFills {
    let parts = values.len() - 1;
    let every;
    let fills = match fills {
        Some(fills) => fills,
        None => {
            every = every_fill(parts);
            &every
        }
    };
    let cut = 1 << (2 * parts as u32 + fills.cuts);
    let (inside, outside): (Vec<_>, Vec<_>) = fills
        .corners
        .iter()
        .map(|corner| (corner, sign * affine_at(values, &corner.weights)))
        .partition(|(_, at)| *at <= EPSILON);
    let mut corners: Vec<ExactCorner> = inside
        .iter()
        .map(|(corner, at)| ExactCorner {
            weights: corner.weights.clone(),
            tight: corner.tight | if *at < -EPSILON { 0 } else { cut },
        })
        .collect();
    for (from, from_at) in inside.iter().filter(|(_, at)| *at < -EPSILON) {
        for (to, to_at) in &outside {
            // only an edge crosses at a corner: its ends share every side but one
            let shared = from.tight & to.tight;
            if (shared.count_ones() as usize) < parts - 1 {
                continue;
            }
            let share = from_at / (from_at - to_at);
            corners.push(ExactCorner {
                weights: from
                    .weights
                    .iter()
                    .zip(&to.weights)
                    .map(|(weight, to)| weight + (to - weight) * share)
                    .collect(),
                tight: shared | cut,
            });
        }
    }
    ExactFills {
        corners,
        cuts: fills.cuts + 1,
    }
}

/// TS: orderings. Every order of `items`.
pub(crate) fn orderings<T: Clone>(items: &[T]) -> Vec<Vec<T>> {
    if items.len() <= 1 {
        return vec![items.to_vec()];
    }
    let mut all = Vec::new();
    for (i, item) in items.iter().enumerate() {
        let rest: Vec<T> = items[..i].iter().chain(&items[i + 1..]).cloned().collect();
        for tail in orderings(&rest) {
            let mut order = Vec::with_capacity(items.len());
            order.push(item.clone());
            order.extend(tail);
            all.push(order);
        }
    }
    all
}

/// TS: exactVenueWorlds. Undefined where the book is not such a book or its worlds are past the
/// bounds. TS default: `budget` a fresh `MAX_EXACT_STEPS` (`None` here); the TS `RangeError`s
/// caught inside it stay internal.
pub(crate) fn exact_venue_worlds(
    book: &Book,
    side: PositionSide,
    policy: &EnforcedPolicy,
    position: &SidePosition,
    options: ExactOptions<'_>,
) -> Option<ExactWorlds> {
    let ExactOptions {
        stop_override,
        opening,
        budget,
        closer_terms,
    } = options;
    let fresh = ExactBudget::fresh();
    let budget = budget.unwrap_or(&fresh);
    let ctx = &book.ctx;
    let reference = book
        .reference_price
        .filter(|price| valid_price(Some(*price)))?;
    let is_long = side == PositionSide::Long;
    let entry_side = entry_side_of(side);
    // these worlds take every stop as carried out: one that may be too small leaves it to the walk
    let small = |size: f64, price: Option<f64>| {
        minimum_of(book, side)
            .zip(valid_or_undefined(price))
            .is_some_and(|(minimum, price)| is_small(&ctx.market, minimum, size, price))
    };
    let small_row = |order: &Rc<Order>| {
        let own = stop_override.filter(|own| own.order_id == order.id);
        let size = match own.and_then(|own| own.native_size) {
            Some(StopSize::Native(size)) => size,
            Some(StopSize::Whole) => 0.0,
            None => (book.native_remaining)(order),
        };
        if order.side == entry_side {
            let reserved = book.bracket_stop_of.as_ref().and_then(|of| of(order));
            small(size, order.stop_loss) || small(size, reserved.flatten())
        } else {
            small(size, Some(own.map_or(order.price, |own| own.price)))
        }
    };
    if minimum_of(book, side).is_some()
        && (book.orders.iter().any(small_row)
            || book
                .extra_entries
                .iter()
                .flatten()
                .any(|entry| small(entry.native_size, entry.stop.flatten()))
            || opening.is_some_and(|opening| {
                opening
                    .legs
                    .iter()
                    .any(|leg| small(leg.native_size, opening.attached_stop))
            }))
    {
        return None;
    }
    let buffer = policy.buffer_bps / 10_000.0;
    let fee_rate = taker_fee_of(ctx);
    // the least a fill may be; an entry no larger fills wholly or not at all
    let lot = book.lot_step;
    let may_part = |size: f64| !valid_price(lot) || size > lot.unwrap_or(f64::NAN) + EPSILON;
    let after = |a: f64, b: f64| if is_long { a < b } else { a > b };
    let market_exit = |price: f64| price * if is_long { 1.0 - buffer } else { 1.0 + buffer };
    let at_once_fill = |price: f64| {
        (if valid_price(Some(price)) {
            price
        } else {
            reference
        }) * if is_long { 1.0 + buffer } else { 1.0 - buffer }
    };
    let mut stops: Vec<ExactStop> = Vec::new();
    let mut entries: Vec<ExactEntry> = Vec::new();
    let mut optional = 0usize;
    let mut overridden = false;
    let mut fires_at_once = false;
    let entry_stops = waiting_entry_stops(book);
    for order in &book.orders {
        if order.side == entry_side {
            if !is_working_opening_order(order, entry_side, book.leg_of.as_ref()) {
                continue;
            }
            let size = (book.native_remaining)(order);
            if size == 0.0 {
                continue;
            }
            if order.order_type != OrderType::Limit
                || !valid_price(Some(order.price))
                || !after(order.price, reference)
            {
                return None;
            }
            if !valid_size(Some(size))
                || book
                    .worst_fill_of
                    .as_ref()
                    .is_some_and(|of| of(order).is_some())
                || book.bracket_unread_of.as_ref().is_some_and(|of| of(order))
            {
                return None;
            }
            let reserved = book.bracket_stop_of.as_ref().and_then(|of| of(order));
            let row_stop = valid_or_undefined(order.stop_loss);
            let listed = listed_stop_of(side, order, &entry_stops, stop_override);
            let listed_size = listed_size_of(book, order, &entry_stops, stop_override);
            if is_partly_stopped(listed_size, size) {
                return None;
            }
            // the venue holds one bracket the gate can name, or surely none
            let bracket = match reserved {
                Some(None) => {
                    if row_stop.is_some() {
                        return None;
                    }
                    None
                }
                None => Some(row_stop.or(listed)?),
                Some(Some(reserved)) => {
                    if !valid_price(Some(reserved)) || row_stop.is_some_and(|row| row != reserved) {
                        return None;
                    }
                    Some(reserved)
                }
            };
            // Identical bracket evidence is not an alternate stop.
            if book
                .known_stops_of
                .as_ref()
                .and_then(|of| of(order))
                .is_some_and(|known| known.iter().any(|stop| Some(*stop) != bracket))
            {
                return None;
            }
            if bracket.is_some() && farther_of(side, bracket, listed) != bracket {
                return None;
            }
            if bracket.is_some_and(|bracket| !after(bracket, order.price)) {
                return None;
            }
            entries.push(ExactEntry {
                id: format!("entry:{}", entries.len()),
                index: Some(optional),
                price: Some(order.price),
                fill_price: order.price,
                size,
                partial: may_part(size),
                bracket,
            });
            optional += 1;
            continue;
        }
        if order.order_type == OrderType::Limit || order.order_type == OrderType::Market {
            continue;
        }
        let own = stop_override.filter(|own| own.order_id == order.id);
        // as in the walk (TEAL-1404)
        let is_entry_leg = is_waiting_entry_leg(order, &book.orders);
        if is_entry_leg && own.is_none() {
            continue;
        }
        let full = match own.and_then(|own| own.native_size) {
            None => order.close == Some(true) || order.amount == 0.0,
            Some(size) => size == StopSize::Whole,
        };
        if !(order.reduce_only || full) || !WORKING_STOP.contains(&order.status) {
            continue;
        }
        let own_trigger = own.map_or(order.price, |own| own.price);
        if !valid_price(Some(own_trigger)) {
            return None;
        }
        if is_entry_leg {
            if own.is_some_and(|to| prices_entry_stop(book, entry_side, &entry_stops, order, to)) {
                overridden = true;
            }
            continue;
        }
        // past the market a stop fires at once, first, at the market (TEAL-495); a take profit there is no stop
        let fires_now = !after(own_trigger, reference);
        if fires_now && (own.is_some() || !LOSS_SIDE_STOP.contains(&order.order_type)) {
            if own.is_some() {
                return None;
            }
            continue;
        }
        let trigger = if fires_now { reference } else { own_trigger };
        let limit = order
            .extra
            .as_ref()
            .and_then(|extra| extra.conditional_order_price);
        // a limit on the wrong side of its trigger never fills as protection
        if let Some(limit) = limit.filter(|limit| valid_price(Some(*limit)))
            && (if is_long {
                limit > trigger
            } else {
                limit < trigger
            })
        {
            if own.is_some() {
                overridden = true;
            }
            continue;
        }
        let size = if full {
            StopSize::Whole
        } else if let Some(StopSize::Native(size)) = own.and_then(|own| own.native_size) {
            StopSize::Native(size)
        } else {
            StopSize::Native((book.native_remaining)(order))
        };
        if own.is_some() {
            overridden = true;
        }
        if size == StopSize::Native(0.0) {
            continue;
        }
        if let StopSize::Native(size) = size
            && !valid_size(Some(size))
        {
            return None;
        }
        if fires_now {
            fires_at_once = true;
        }
        let buffered = market_exit(trigger);
        // fired at once, a limit short of the market is marketable and fills there
        let exit = match limit {
            Some(limit)
                if !fires_now
                    && valid_price(Some(limit))
                    && (if is_long {
                        limit < buffered
                    } else {
                        limit > buffered
                    }) =>
            {
                limit
            }
            _ => buffered,
        };
        stops.push(ExactStop {
            id: order.id.clone(),
            price: trigger,
            exit,
            size,
            bracket: false,
            position: order.extra.as_ref().and_then(|extra| extra.stop_scope)
                == Some(OrderStopScope::Position),
        });
    }
    let mut extra_ids = Vec::new();
    let mut extra_sends = Vec::new();
    let added_entry_worlds = closer_terms
        && (fires_at_once
            || book.extra_entries.iter().flatten().any(|entry| {
                entry.side == entry_side
                    && !entry.close_only
                    && entry.native_size != 0.0
                    && !entry.market_filled
            }));
    for entry in book.extra_entries.iter().flatten() {
        if entry.side != entry_side || entry.close_only || entry.native_size == 0.0 {
            continue;
        }
        if !valid_size(Some(entry.native_size)) || entry.trigger.is_some() {
            return None;
        }
        if !entry.market_filled
            && (!closer_terms
                || entry.filled
                || !valid_price(Some(entry.price))
                || !after(entry.price, reference))
        {
            return None;
        }
        if entry.worst_fill.is_some()
            || entry.latest_rest.is_some()
            || entry.alternate_terms
            || entry.bracket_unread
        {
            return None;
        }
        if added_entry_worlds {
            let reservation = book.reservation_of.as_ref().and_then(|of| of(entry));
            let mut ids = Vec::new();
            for id in entry.id.iter().chain(
                reservation
                    .as_ref()
                    .and_then(|reservation| reservation.order_id.as_ref()),
            ) {
                if !ids.contains(id) {
                    ids.push(id.clone());
                }
            }
            for id in ids {
                if extra_ids.contains(&id) || book.orders.iter().any(|row| row.id == id) {
                    return None;
                }
                extra_ids.push(id);
            }
            if let Some(reservation) = reservation {
                if extra_sends.contains(&reservation.send_id) {
                    return None;
                }
                extra_sends.push(reservation.send_id);
            }
        }
        let bracket = entry.stop?;
        if bracket.is_some_and(|bracket| {
            !(valid_price(Some(bracket))
                && after(
                    bracket,
                    if entry.market_filled {
                        reference
                    } else {
                        entry.price
                    },
                ))
        }) {
            return None;
        }
        if entry
            .known_stops
            .iter()
            .flatten()
            .any(|known| Some(*known) != bracket)
        {
            return None;
        }
        entries.push(ExactEntry {
            id: format!("entry:{}", entries.len()),
            index: if entry.filled {
                None
            } else {
                optional += 1;
                Some(optional - 1)
            },
            price: (!entry.market_filled).then_some(entry.price),
            fill_price: if entry.market_filled {
                at_once_fill(entry.price)
            } else {
                entry.price
            },
            size: entry.native_size,
            partial: !entry.filled && may_part(entry.native_size),
            bracket,
        });
    }
    if let Some(opening) = opening {
        let bracket = opening.attached_stop;
        if bracket.is_some_and(|bracket| !(valid_price(Some(bracket)) && after(bracket, reference)))
        {
            return None;
        }
        for leg in &opening.legs {
            if leg.native_size == 0.0 {
                continue;
            }
            if !valid_size(Some(leg.native_size)) || leg.trigger.is_some() {
                return None;
            }
            let rests = !leg.market_filled;
            if rests
                && (!valid_price(Some(leg.price))
                    || !after(leg.price, reference)
                    || bracket.is_some_and(|bracket| !after(bracket, leg.price)))
            {
                return None;
            }
            entries.push(ExactEntry {
                id: format!("opening:{}", entries.len()),
                index: rests.then(|| {
                    optional += 1;
                    optional - 1
                }),
                price: rests.then_some(leg.price),
                fill_price: if rests {
                    leg.price
                } else {
                    at_once_fill(leg.price)
                },
                size: leg.native_size,
                partial: may_part(leg.native_size),
                bracket,
            });
        }
    }
    if (stop_override.is_some() && !overridden)
        || stops.is_empty()
        || entries.len() > MAX_EXACT_ENTRIES
    {
        return None;
    }
    // what fills at once may fill before a stop that fires at once or after it: the gate prices neither order
    let at_once_reference = if fires_at_once && entries.iter().any(|entry| entry.price.is_none()) {
        if !closer_terms
            || entries
                .iter()
                .any(|entry| entry.price.is_none() && entry.partial)
        {
            return None;
        }
        Some(reference)
    } else {
        None
    };
    // a part filling at a stop's price before it fires and the rest after it is no world listed here
    let triggers: Vec<f64> = stops
        .iter()
        .map(|stop| stop.price)
        .chain(entries.iter().filter_map(|entry| entry.bracket))
        .collect();
    if entries.iter().any(|entry| {
        entry.partial
            && entry.price.is_some_and(|price| {
                triggers
                    .iter()
                    .any(|trigger| same_value_zero(*trigger, price))
            })
    }) {
        return None;
    }
    if !valid_price(lot) && entries.iter().any(|entry| entry.partial) {
        return None;
    }
    // an inverse trade valued in quote realizes a loss that depends on which lots each stop closes
    if ctx.balance_in_quote
        && ctx.market.is_inverse == Some(true)
        && entries.iter().any(|entry| entry.partial)
    {
        return None;
    }
    let sized_ids: Vec<String> = stops
        .iter()
        .filter(|stop| stop.size != StopSize::Whole)
        .map(|stop| stop.id.clone())
        .collect();
    if sized_ids.len() > MAX_EXACT_SIZED_STOPS {
        return None;
    }
    let bracketed = entries.iter().any(|entry| entry.bracket.is_some());
    let mut scope_choices = vec![ExactScope::PerOrder];
    if bracketed {
        for set in 0..1usize << sized_ids.len() {
            let mut replaces: Vec<String> = Vec::new();
            for (i, id) in sized_ids.iter().enumerate() {
                if set & (1 << i) != 0 && !replaces.contains(id) {
                    replaces.push(id.clone());
                }
            }
            scope_choices.extend([false, true].map(|keeps_partials| ExactScope::Full {
                replaces: replaces.clone(),
                keeps_partials,
            }));
        }
    }
    let drops: &[ExactDrop] = if bracketed {
        &[ExactDrop::None, ExactDrop::Position, ExactDrop::All]
    } else {
        &[ExactDrop::None]
    };
    let max_loss = std::iter::once(reference)
        .chain(stops.iter().map(|stop| stop.exit))
        .chain(
            entries
                .iter()
                .filter_map(|entry| entry.bracket.map(market_exit)),
        )
        .map(|price| resolve_max_loss(book, side, &policy.max_loss, price))
        .reduce(math_min)
        .unwrap_or(f64::NAN);
    let entries: Vec<Rc<ExactEntry>> = entries.into_iter().map(Rc::new).collect();
    let bracketed_ids: Vec<String> = entries
        .iter()
        .filter(|entry| entry.bracket.is_some())
        .map(|entry| entry.id.clone())
        .collect();
    let venue = Venue {
        ctx,
        is_long,
        position,
        lot: lot.unwrap_or(f64::NAN),
        fee_rate,
        budget,
        stops: &stops,
        buffer,
        at_once_reference,
        sized_ids: &sized_ids,
        bracketed: &bracketed_ids,
    };
    let mut worlds: Vec<ExactWorld> = Vec::new();
    'worlds: for kept in 0..1u32 << optional {
        let filled: Vec<Rc<ExactEntry>> = entries
            .iter()
            .filter(|entry| entry.index.is_none_or(|index| kept & (1 << index) != 0))
            .cloned()
            .collect();
        let at_once: Vec<Rc<ExactEntry>> = filled
            .iter()
            .filter(|entry| entry.price.is_none())
            .cloned()
            .collect();
        for order in orderings(&at_once) {
            // the worlds walked, by the choices each met and what it made of them
            let mut walked: Vec<(u32, HashMap<u32, usize>)> = Vec::new();
            for scopes in bracket_scopes(&filled, &scope_choices) {
                let scopes: Vec<(String, ExactScope)> = scopes
                    .into_iter()
                    .map(|(entry, scope)| (entry.id.clone(), scope.clone()))
                    .collect();
                // with no per-order bracket filled, dropping every bracket is the position world again
                let per_order = scopes
                    .iter()
                    .any(|(_, scope)| *scope == ExactScope::PerOrder);
                for drop in drops {
                    if *drop == ExactDrop::All && !per_order {
                        continue;
                    }
                    let choices = venue.choices_of(&scopes, *drop);
                    let same = walked
                        .iter()
                        .find_map(|(met, made)| made.get(&(choices & met)).copied());
                    let world = if let Some(same) = same {
                        budget.steps.set(budget.steps.get() - 1);
                        if budget.steps.get() < 0 {
                            return None;
                        }
                        ExactWorld {
                            scopes: scopes.clone(),
                            drop: *drop,
                            ..worlds[same].clone()
                        }
                    } else {
                        let Ok(world) =
                            venue.walk_world(kept, &order, &filled, scopes.clone(), *drop)
                        else {
                            return None;
                        };
                        let made = (choices & world.met, worlds.len());
                        match walked.iter_mut().find(|(met, _)| *met == world.met) {
                            Some((_, seen)) => {
                                seen.insert(made.0, made.1);
                            }
                            None => walked.push((world.met, HashMap::from([made]))),
                        }
                        world
                    };
                    let loss = world.loss;
                    worlds.push(world);
                    // an opening past the max loss in one world does not fit, whatever the rest read
                    if opening.is_some() && loss > max_loss + LOSS_EPSILON {
                        break 'worlds;
                    }
                }
            }
        }
    }
    let mut sized: Vec<String> = Vec::new();
    for id in &sized_ids {
        if !sized.contains(id) {
            sized.push(id.clone());
        }
    }
    Some(ExactWorlds {
        worlds,
        sized,
        max_loss,
    })
}
