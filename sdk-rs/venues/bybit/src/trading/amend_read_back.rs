//! TEAL-226: a `/v5/order/amend` ack is only "accepted", so the stored row moves
//! once a read of the order by id shows the edit, on every variant. Rules and
//! their reasons: the README's "Amend read-back".
use super::{STOP_LOSS_SUFFIX, TAKE_PROFIT_SUFFIX, spot_order_filter};
use crate::account::{
    Mapped, ReadOrder, Request, admitted_order_numbers, advance_fill, advance_mapped_fills,
    conflicts, map_order, valid_order,
};
use crate::sign::Query;
use crate::wire::{Listed, OrderRow};
use crate::{BybitLinear, Pending, Rest, Then};
use safe_cex_engine::model::{Order, OrderStatus};
use safe_cex_engine::{Cx, Level, Store, VenueError, log::code};

/// An acknowledged amend's read-back: the rows it may move, as they read when sent.
pub struct ReadBack {
    category: String,
    symbol: String,
    /// The venue order the amend names; attached legs are fields of it.
    order_id: String,
    filter: Option<&'static str>,
    rows: Vec<ProvenRow>,
    /// The order write sequence when the amend was sent.
    mark: u64,
}

struct ProvenRow {
    id: String,
    /// The (price, amount) the row showed when the amend was sent.
    observed: (f64, f64),
    /// The price or level the amend asked for, and the size.
    price: Option<f64>,
    amount: Option<f64>,
    /// An attached leg the amend clears (its level set to 0).
    cleared: bool,
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct AmendBody {
    category: String,
    symbol: String,
    order_id: String,
    price: Option<String>,
    trigger_price: Option<String>,
    qty: Option<String>,
    stop_loss: Option<String>,
    take_profit: Option<String>,
}

fn near(got: f64, want: f64) -> bool {
    (got - want).abs() <= want.abs() * 1e-9 + 1e-12
}

fn reads(order: &Order, (price, amount): (f64, f64)) -> bool {
    near(order.price, price) && near(order.amount, amount)
}

/// The rows an ordinary amend body names: the order for a price, trigger or size
/// edit, and each attached leg it re-prices or (with a size edit) resizes.
pub(super) fn plan(store: &Store, body: &str, spot: bool, mark: u64) -> Option<ReadBack> {
    let input = serde_json::from_str::<AmendBody>(body).ok()?;
    let parse = |value: &Option<String>| {
        value
            .as_deref()
            .and_then(|v| v.parse::<f64>().ok())
            .filter(|v| v.is_finite() && *v > 0.0)
    };
    let price = parse(&input.price).or(parse(&input.trigger_price));
    let amount = parse(&input.qty);
    let mut rows = Vec::new();
    let mut push = |order: &Order, price: Option<f64>, amount: Option<f64>, cleared: bool| {
        rows.push(ProvenRow {
            id: order.id.clone(),
            observed: (order.price, order.amount),
            price,
            amount,
            cleared,
        });
    };
    let order = store.order(&input.order_id)?;
    let filter = spot.then(|| spot_order_filter(order.kind));
    if price.is_some() || amount.is_some() {
        push(order, price, amount, false);
    }
    for (suffix, level) in [
        (STOP_LOSS_SUFFIX, &input.stop_loss),
        (TAKE_PROFIT_SUFFIX, &input.take_profit),
    ] {
        let cleared = level.as_deref().and_then(|v| v.parse::<f64>().ok()) == Some(0.0);
        let level = parse(level);
        // A leg moves with a size edit; the parent's size is what is checked.
        if (cleared || level.is_some() || amount.is_some())
            && let Some(leg) = store.order(&format!("{}{suffix}", input.order_id))
        {
            push(leg, level, None, cleared);
        }
    }
    (!rows.is_empty()).then_some(ReadBack {
        category: input.category,
        symbol: input.symbol,
        order_id: input.order_id,
        filter,
        rows,
        mark,
    })
}

impl ReadBack {
    pub(crate) fn order_id(&self) -> &str {
        &self.order_id
    }

    /// Whether the read shows every requested value, and no cleared leg, on a
    /// still-resting order.
    fn confirmed_by(&self, read: &Mapped) -> bool {
        read.orders[0].status == OrderStatus::Open
            && self.rows.iter().all(|row| {
                let shown = read.orders.iter().find(|order| order.id == row.id);
                if row.cleared {
                    return shown.is_none();
                }
                shown.is_some_and(|order| {
                    row.price.is_none_or(|price| near(order.price, price))
                        && row.amount.is_none_or(|amount| near(order.amount, amount))
                })
            })
    }
}

impl BybitLinear {
    pub(super) fn send_amend_read_back(&mut self, cx: &mut Cx<'_, Pending>, read: ReadBack) {
        let query = Query::new()
            .str("category", &read.category)
            .str("symbol", &read.symbol)
            .str("orderId", &read.order_id)
            .opt_str("orderFilter", read.filter);
        self.send_read(
            cx,
            Rest::get("/v5/order/realtime", query).signed(),
            Then::Account(Request::AmendReadBack(Box::new(read))),
        );
    }

    /// A read that confirms the edit moves each row still as sent to the read's
    /// own row. A failed, refused or unconfirming read moves nothing, and nor does
    /// one a row changed under since the send; the census each asks for corrects it.
    pub(crate) fn on_amend_read_back(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        read: &ReadBack,
        outcome: Result<&str, VenueError>,
    ) {
        let body = match outcome {
            Ok(body) => body,
            Err(error) => {
                cx.notice_error(Level::Warn, code::REQUEST_FAILED, &error);
                return self.refresh_order_source(cx);
            }
        };
        let hyro = self.variant.is_hyro();
        let mapped = serde_json::from_str::<Listed<OrderRow<'_>>>(body)
            .ok()
            .and_then(|listed| listed.result)
            .and_then(|page| {
                page.list
                    .iter()
                    .find(|row| row.order_id.as_ref() == read.order_id)
                    // A malformed number (a leg level among them) proves nothing,
                    // under the frame and census paths' own admission (Codex on #4026).
                    .filter(|row| admitted_order_numbers(row, hyro))
                    .and_then(|row| map_order(row, cx.store, cx.now, hyro))
            });
        // A row the frame and census paths would refuse confirms nothing either.
        let Some(mapped) = mapped.filter(|mapped| mapped.orders.iter().all(valid_order)) else {
            return self.refresh_order_source(cx);
        };
        // Unconfirming, it moves nothing but its fill, which never runs backwards.
        if !read.confirmed_by(&mapped) {
            advance_mapped_fills(cx, std::slice::from_ref(&mapped));
            return self.refresh_order_source(cx);
        }
        match self
            .account
            .read_order(&read.order_id, read.mark, mapped.updated)
        {
            // A newer write already stands; older frames cannot move it back, but
            // the read's fill, which never runs backwards, is taken (Codex on #4026).
            ReadOrder::Older => return advance_fill(cx, &mapped.orders[0]),
            // Nothing orders the read against an untimed write: re-read.
            ReadOrder::Unordered => {
                advance_fill(cx, &mapped.orders[0]);
                return self.refresh_order_source(cx);
            }
            // A write at the read's own time showing something else: re-read.
            ReadOrder::Tie if conflicts(cx.store, &mapped.orders) => {
                advance_fill(cx, &mapped.orders[0]);
                return self.refresh_order_source(cx);
            }
            ReadOrder::Tie | ReadOrder::Current => {}
        }
        let now = cx.now;
        // Ordered after every write the order took, a timed read is the newest state
        // there is; only an untimed one needs the row as sent (CodeRabbit on #4026).
        let ordered = mapped.updated.is_some();
        // The parent's fill never runs backwards: the larger of the stored and read.
        let filled = cx
            .store
            .order(&read.order_id)
            .map(|order| order.filled.max(mapped.orders[0].filled));
        // A timed read fences the whole order, so it reconciles every row the order
        // has, stored or read, not only those the amend named (Codex on #4026).
        let mut ids: Vec<String> = read.rows.iter().map(|row| row.id.clone()).collect();
        if ordered {
            let stored = cx
                .store
                .orders()
                .iter()
                .filter(|order| order.parent_id.as_deref() == Some(read.order_id.as_str()))
                .map(|order| order.id.clone());
            for id in mapped
                .orders
                .iter()
                .map(|order| order.id.clone())
                .chain(stored)
            {
                if !ids.contains(&id) {
                    ids.push(id);
                }
            }
        }
        let mut behind = false;
        for id in &ids {
            let observed = read
                .rows
                .iter()
                .find(|row| row.id == *id)
                .map(|row| row.observed);
            let shown = mapped.orders.iter().find(|order| order.id == *id);
            let stored = cx.store.order(id);
            let already = match (stored, shown) {
                (None, None) => true,
                (Some(stored), Some(shown)) => reads(stored, (shown.price, shown.amount)),
                _ => false,
            };
            let movable = stored.is_some_and(|order| {
                order.status == OrderStatus::Open
                    && (ordered || observed.is_some_and(|observed| reads(order, observed)))
            });
            if already {
                continue;
            }
            // A timed read showing a leg the store lacks adds it to a resting parent.
            if stored.is_none()
                && ordered
                && shown.is_some_and(|order| order.parent_id.is_some())
                && cx
                    .store
                    .order(&read.order_id)
                    .is_some_and(|parent| parent.status == OrderStatus::Open)
            {
                cx.store.upsert_order(Order {
                    last_update: now,
                    ..shown.expect("checked above").clone()
                });
                continue;
            }
            // Untimed and changed since the send, no longer resting, or a row the
            // store lacks: re-read.
            if !movable {
                behind = true;
                continue;
            }
            match shown {
                Some(order) => cx.store.upsert_order(Order {
                    last_update: now,
                    ..order.clone()
                }),
                None => cx.store.remove_orders(&[id.as_str()]),
            }
        }
        if let Some(filled) = filled {
            advance_fill(
                cx,
                &Order {
                    filled,
                    ..mapped.orders[0].clone()
                },
            );
        }
        // Moved or already shown, the read's time joins the order's writes. Left
        // behind, it fences nothing, so the re-read's rows can land.
        let at = mapped.updated.filter(|_| !behind);
        self.account.note_amend_proven(&read.order_id, at);
        if behind {
            self.refresh_order_source(cx);
        }
    }
}
