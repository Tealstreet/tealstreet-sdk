//! TEAL-1424: a stop that covered the whole position can become a partial one Hyperliquid refuses when
//! it fires, once the position grows; and one sent while the position list was out of date was never
//! checked. Each is told once. The trader's order is never changed or cancelled here.
use super::cover::is_separate_id;
use super::small_stop::{Shortfall, is_auto_stop_id, is_known, stop_word};
use super::*;
use safe_cex_engine::Store;
use std::collections::{HashMap, HashSet};

/// Auto SL puts a whole-position stop in place of its own small one, and a filled part's separate stop
/// is replaced by a larger one; only one left behind is told.
const AUTO_STOP_GRACE_MS: f64 = 30_000.;

#[derive(Default)]
pub(crate) struct SmallStopWatch {
    told: HashSet<String>,
    /// Small stops that Tealstreet replaces itself, and when each was first seen as one.
    own_since: HashMap<String, f64>,
    timer: Option<TimerId>,
}

/// The size of the position `order` would close, when it is a sized stop closing only part of it.
fn position_it_splits(store: &Store, order: &Order) -> Option<f64> {
    let is_sized_stop = matches!(order.kind, OrderType::StopLoss | OrderType::TakeProfit)
        && order.status == OrderStatus::Open
        && order.reduce_only
        && order.remaining > 0.;
    if !is_sized_stop || store.market(&order.symbol)?.is_spot == Some(true) {
        return None;
    }
    let held: f64 = store
        .positions()
        .iter()
        .filter(|position| position.symbol == order.symbol)
        .filter(|position| (position.side == PositionSide::Long) == (order.side == OrderSide::Sell))
        .map(|position| position.contracts)
        .sum();
    (order.remaining < held * (1. - 1e-9)).then_some(held)
}

impl Hyperliquid {
    pub(crate) fn small_stop_timer(&mut self, cx: &mut Cx<'_, Pending>, timer: TimerId) {
        if self.account.small_stops.timer == Some(timer) {
            self.account.small_stops.timer = None;
            self.check_resting_stops(cx);
        }
    }

    /// After every private frame and read. While the position list is out of date nothing is judged.
    pub(crate) fn check_resting_stops(&mut self, cx: &mut Cx<'_, Pending>) {
        if self.spot || !is_known(cx.store) || !cx.store.loaded().orders {
            return;
        }
        let mut found = Vec::new();
        for order in cx.store.orders() {
            let Some(held) = position_it_splits(cx.store, order) else {
                continue;
            };
            if self.waits_for_entry(cx.store, order) || self.handles_stop(order) {
                continue;
            }
            let short = Shortfall::of(
                cx.store,
                &order.symbol,
                order.kind,
                order.side,
                order.remaining,
                order.price,
            );
            if let Some(short) = short {
                found.push((order.clone(), short, held));
            }
        }
        let watch = &mut self.account.small_stops;
        watch
            .own_since
            .retain(|id, _| found.iter().any(|(order, ..)| order.id == *id));
        watch.told.retain(|id| cx.store.order(id).is_some());
        let mut next: Option<f64> = None;
        for (order, short, held) in found {
            if watch.told.contains(&order.id) {
                continue;
            }
            let id = order.client_order_id.as_deref();
            if is_auto_stop_id(id) || is_separate_id(id) {
                let since = *watch.own_since.entry(order.id.clone()).or_insert(cx.now);
                let left = since + AUTO_STOP_GRACE_MS - cx.now;
                if left > 0. {
                    next = Some(next.map_or(left, |next| next.min(left)));
                    continue;
                }
            }
            watch.told.insert(order.id.clone());
            let message = format!(
                "Your {} {} at {} closes only part of your position and is worth {}. Hyperliquid can refuse it when it fires. {}",
                order.symbol,
                stop_word(order.kind),
                num::format(order.price),
                short.worth(),
                short.advice(held)
            );
            let mut fields = vec![
                ("symbol", order.symbol.into()),
                ("orderId", order.id.into()),
                ("orderType", order.kind.as_str().into()),
                ("price", order.price.into()),
                ("worth", short.worth.into()),
            ];
            if short.fits_in(held) {
                fields.push(("smallestSize", short.smallest.into()));
                fields.push(("smallestWorth", short.smallest_worth.into()));
                fields.push(("base", short.base.into()));
            }
            cx.event(Level::Warn, code::STOP_TOO_SMALL, message, fields);
        }
        if let Some(left) = next
            && watch.timer.is_none()
        {
            watch.timer = Some(cx.set_timer(left));
        }
    }

    /// The stop of an entry that still rests closes nothing yet.
    fn waits_for_entry(&self, store: &Store, order: &Order) -> bool {
        store.orders().iter().any(|entry| {
            !entry.reduce_only
                && entry.symbol == order.symbol
                && self
                    .attached_orders(&entry.id)
                    .iter()
                    .any(|leg| leg.id == order.id)
        })
    }
}
