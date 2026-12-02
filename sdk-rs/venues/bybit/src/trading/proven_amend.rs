//! A mainnet `/v5/order/amend` Bybit acknowledges moves its stored rows at once
//! (TEAL-219). Demo, HyroTrader and Brazil keep their own local lifecycle
//! (`apply_local_write`); this path runs only where that one does not.
use super::{LocalOrder, STOP_LOSS_SUFFIX, TAKE_PROFIT_SUFFIX};
use crate::account::{Mapped, inverse_remaining, is_inverse_symbol};
use crate::{BybitLinear, Pending};
use safe_cex_engine::model::{Order, OrderExtra, OrderStatus};
use safe_cex_engine::{Cx, Store};

/// The rows an amend moves, as they read when it was sent.
pub(super) struct ProvenAmend {
    rows: Vec<ProvenRow>,
}

struct ProvenRow {
    id: String,
    /// The (price, amount) the row showed when the amend was sent.
    observed: (f64, f64),
    price: f64,
    amount: Option<f64>,
}

/// The (price, amount) pairs a stored row held before proven amends no frame has
/// shown yet. Bybit's ack carries no order `updatedTime` to order frames against,
/// so a frame still reading a superseded pair predates the edit.
pub(crate) struct AmendFence {
    superseded: Vec<(f64, f64)>,
    after: (f64, f64),
}

impl AmendFence {
    fn predates(&self, order: &Order) -> bool {
        !self.holds(order) && self.superseded.iter().any(|&pair| reads(order, pair))
    }

    pub(crate) fn holds(&self, order: &Order) -> bool {
        reads(order, self.after)
    }
}

fn near(got: f64, want: f64) -> bool {
    (got - want).abs() <= want.abs() * 1e-9 + 1e-12
}

fn reads(order: &Order, (price, amount): (f64, f64)) -> bool {
    near(order.price, price) && near(order.amount, amount)
}

fn live(order: &Order) -> bool {
    !matches!(order.status, OrderStatus::Closed | OrderStatus::Canceled)
}

/// Recomputes `remaining` after an edit or a fill, in the units `map_order` uses:
/// a leg's linear remainder is its whole amount, an inverse one its coin value.
fn reshape(order: &mut Order, filled: f64, resized: bool) {
    let leftover = (order.amount - filled).max(0.0);
    if is_inverse_symbol(&order.symbol) {
        let extra = order.extra.get_or_insert_with(OrderExtra::default);
        let native = match extra.remaining_native {
            Some(native) if !resized => native,
            _ => leftover,
        };
        extra.remaining_native = Some(native);
        extra.remaining_notional = Some(native);
        order.remaining = inverse_remaining(native, order.price);
    } else if order.parent_id.is_some() {
        order.remaining = order.amount;
    } else {
        order.remaining = leftover;
    }
}

/// The rows an ordinary amend body names: the order for a price, trigger or size
/// edit, and each attached leg it re-prices or (with a size edit) resizes.
pub(super) fn plan(store: &Store, body: &str) -> Option<ProvenAmend> {
    let input = serde_json::from_str::<LocalOrder>(body).ok()?;
    let id = input.order_id?;
    let parse = |value: &Option<String>| {
        value
            .as_deref()
            .and_then(|v| v.parse::<f64>().ok())
            .filter(|v| v.is_finite() && *v > 0.0)
    };
    let price = parse(&input.price).or(parse(&input.trigger_price));
    let amount = parse(&input.qty);
    let mut rows = Vec::new();
    let mut push = |order: &Order, price: Option<f64>| {
        rows.push(ProvenRow {
            id: order.id.clone(),
            observed: (order.price, order.amount),
            price: price.unwrap_or(order.price),
            amount,
        });
    };
    if (price.is_some() || amount.is_some())
        && let Some(order) = store.order(&id)
    {
        push(order, price);
    }
    for (suffix, level) in [
        (STOP_LOSS_SUFFIX, parse(&input.stop_loss)),
        (TAKE_PROFIT_SUFFIX, parse(&input.take_profit)),
    ] {
        if (level.is_some() || amount.is_some())
            && let Some(leg) = store.order(&format!("{id}{suffix}"))
        {
            push(leg, level);
        }
    }
    (!rows.is_empty()).then_some(ProvenAmend { rows })
}

impl BybitLinear {
    /// Moves each row the acknowledged amend names, only while it is live and
    /// still reads what it read when sent: a frame that changed or ended it
    /// meanwhile is newer than the ack.
    pub(super) fn apply_proven_amend(&mut self, cx: &mut Cx<'_, Pending>, amend: &ProvenAmend) {
        let now = cx.now;
        for row in &amend.rows {
            let Some(before) = cx.store.order(&row.id).cloned() else {
                continue;
            };
            let after = (row.price, row.amount.unwrap_or(before.amount));
            if !live(&before) || !reads(&before, row.observed) || reads(&before, after) {
                continue;
            }
            let filled = match &before.parent_id {
                Some(parent) => cx.store.order(parent).map_or(0.0, |p| p.filled),
                None => before.filled,
            };
            cx.store.update_order(&row.id, |order| {
                order.price = after.0;
                order.amount = after.1;
                reshape(order, filled, row.amount.is_some());
                order.last_update = now;
            });
            self.fence_amend(&row.id, (before.price, before.amount), after);
        }
        // A fence never outlives its row.
        let store = &*cx.store;
        self.trading
            .amend_fences
            .retain(|id, _| store.order(id).is_some_and(live));
    }

    /// An earlier unshown edit's pairs stay superseded, so its frames stay stale.
    fn fence_amend(&mut self, id: &str, before: (f64, f64), after: (f64, f64)) {
        let fence = self
            .trading
            .amend_fences
            .entry(id.to_owned())
            .or_insert_with(|| AmendFence {
                superseded: Vec::new(),
                after,
            });
        for pair in [fence.after, before] {
            let same = |(p, a): (f64, f64)| near(p, pair.0) && near(a, pair.1);
            if !same(after) && !fence.superseded.iter().any(|&known| same(known)) {
                fence.superseded.push(pair);
            }
        }
        fence.after = after;
    }

    /// A resting-order frame sent before a proven amend keeps no price or size; it
    /// only advances fill progress, which never runs backwards. Any other frame
    /// clears the fences of the rows it carries. Returns whether it was stale.
    pub(crate) fn stale_amend_frame(&mut self, cx: &mut Cx<'_, Pending>, mapped: &Mapped) -> bool {
        if self.trading.amend_fences.is_empty() {
            return false;
        }
        let fences = &self.trading.amend_fences;
        let stale = mapped.orders.iter().any(|order| {
            fences
                .get(&order.id)
                .is_some_and(|fence| fence.predates(order))
        });
        if !stale {
            for order in &mapped.orders {
                self.trading.amend_fences.remove(&order.id);
            }
            return false;
        }
        let frame = &mapped.orders[0];
        if cx
            .store
            .order(&frame.id)
            .is_some_and(|stored| frame.filled > stored.filled)
        {
            let now = cx.now;
            cx.store.update_order(&frame.id, |order| {
                order.filled = frame.filled;
                reshape(order, frame.filled, true);
                order.last_update = now;
            });
            if is_inverse_symbol(&frame.symbol) {
                for suffix in [STOP_LOSS_SUFFIX, TAKE_PROFIT_SUFFIX] {
                    cx.store
                        .update_order(&format!("{}{suffix}", frame.id), |leg| {
                            reshape(leg, frame.filled, true);
                            leg.last_update = now;
                        });
                }
            }
        }
        true
    }

    /// A terminal frame or an acknowledged cancel ends the order's fences.
    pub(crate) fn end_amend_fences(&mut self, id: &str) {
        if self.trading.amend_fences.is_empty() {
            return;
        }
        for suffix in ["", STOP_LOSS_SUFFIX, TAKE_PROFIT_SUFFIX] {
            self.trading.amend_fences.remove(&format!("{id}{suffix}"));
        }
    }

    /// A committed order census keeps a fence only while its row still reads as proven.
    pub(crate) fn census_amend_fences(&mut self, store: &Store) {
        self.trading
            .amend_fences
            .retain(|id, fence| store.order(id).is_some_and(|o| live(o) && fence.holds(o)));
    }
}
