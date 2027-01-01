//! TS: enforcedRisk.ts `smallStops`. A partial stop must still be worth the venue's minimum when it fires
//! (TEAL-1424). Whether a stop is partial is judged against all that may be open when price reaches it.

use super::EPSILON;
use super::exposure::{valid_price, valid_size};
use crate::types::{Book, Market, PositionSide};

/// A size that may fill: an entry, or a leg of the order being judged.
pub(crate) struct Part {
    /// The venue order it belongs to: layers of one order are not beside each other.
    pub(crate) order_id: Option<String>,
    /// Where it fills; `None` for one that fills at once.
    pub(crate) at: Option<f64>,
    pub(crate) size: f64,
}

pub(crate) struct SmallStops<'a> {
    market: &'a Market,
    is_long: bool,
    minimum: f64,
    held: f64,
    parts: Vec<Part>,
    /// Where each venue stop left in closes, and how much.
    closes: Vec<(f64, f64)>,
}

/// The side's minimum, where its venue has one.
pub(crate) fn minimum_of(book: &Book, side: PositionSide) -> Option<f64> {
    let minimum = book.partial_stop_minimum?;
    match side {
        PositionSide::Long => minimum.long,
        PositionSide::Short => minimum.short,
    }
    .filter(|minimum| valid_price(Some(*minimum)))
}

/// TS: isSmallStop. A native size worth less than `minimum` at `price`, in the market's quote currency.
pub(crate) fn is_small(market: &Market, minimum: f64, size: f64, price: f64) -> bool {
    let contract = market.contract_size.unwrap_or(1.0);
    let worth = if market.is_inverse == Some(true) {
        size * contract
    } else {
        size * contract * price
    };
    valid_size(Some(size)) && worth < minimum * (1.0 - EPSILON)
}

impl<'a> SmallStops<'a> {
    pub(crate) fn of(
        book: &'a Book,
        side: PositionSide,
        held: f64,
        parts: Vec<Part>,
    ) -> Option<Self> {
        Some(Self {
            market: &book.ctx.market,
            is_long: side == PositionSide::Long,
            minimum: minimum_of(book, side)?,
            held,
            parts,
            closes: Vec::new(),
        })
    }

    fn is_nearer(&self, a: f64, b: f64) -> bool {
        if self.is_long { a > b } else { a < b }
    }

    /// What may be open as price reaches `at`, apart from the entry `without`.
    fn open_at(&self, at: f64, without: Option<usize>) -> f64 {
        let own = without.map(|index| &self.parts[index]);
        let is_own = |index: usize, part: &Part| {
            without == Some(index)
                || (part.order_id.is_some() && own.is_some_and(|own| own.order_id == part.order_id))
        };
        let entered = self
            .parts
            .iter()
            .enumerate()
            .filter(|(index, part)| {
                valid_size(Some(part.size))
                    && !is_own(*index, part)
                    && part.at.is_none_or(|filled| self.is_nearer(filled, at))
            })
            .fold(self.held, |total, (_, part)| total + part.size);
        let closed = self
            .closes
            .iter()
            .filter(|(closed_at, _)| self.is_nearer(*closed_at, at))
            .fold(0.0, |total, (_, size)| total + size);
        (entered - closed).max(0.0)
    }

    /// Which of the venue's stops, each its trigger and size (0 for a whole one), are under it. Those at one
    /// trigger are judged alike, for the venue promises no order between them.
    pub(crate) fn dropped(&mut self, stops: &[(f64, f64)]) -> Vec<bool> {
        let mut dropped = vec![false; stops.len()];
        let mut order: Vec<usize> = (0..stops.len()).collect();
        order.sort_by(|a, b| {
            let (a, b) = (stops[*a].0, stops[*b].0);
            if self.is_long {
                b.total_cmp(&a)
            } else {
                a.total_cmp(&b)
            }
        });
        let mut start = 0;
        while start < order.len() {
            let at = stops[order[start]].0;
            let end = order[start..]
                .iter()
                .position(|index| stops[*index].0 != at)
                .map_or(order.len(), |length| start + length);
            let open = self.open_at(at, None);
            let mut closes = 0.0;
            for index in &order[start..end] {
                let size = stops[*index].1;
                if size == 0.0 {
                    closes = open;
                } else if size < open * (1.0 - EPSILON)
                    && is_small(self.market, self.minimum, size, at)
                {
                    dropped[*index] = true;
                } else {
                    closes += size;
                }
            }
            self.closes.push((at, closes.min(open)));
            start = end;
        }
        dropped
    }

    /// Whether the stop entry `index` brings is under it: small, and beside something else still open.
    pub(crate) fn drops_bracket(&self, index: usize, stop: f64) -> bool {
        let size = self.parts[index].size;
        is_small(self.market, self.minimum, size, stop)
            && self.open_at(stop, Some(index)) > size * EPSILON
    }
}
