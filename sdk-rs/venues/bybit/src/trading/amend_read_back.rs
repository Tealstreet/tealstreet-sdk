//! TEAL-226: a `/v5/order/amend` ack is only "accepted", so the stored row moves
//! once a read of the order by id shows the edit, on every variant. Rules and
//! their reasons: the README's "Amend read-back".
use super::{STOP_LOSS_SUFFIX, TAKE_PROFIT_SUFFIX, spot_order_filter};
use crate::account::{Mapped, Request, map_order};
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
    let mut push = |order: &Order, price: Option<f64>, amount: Option<f64>| {
        rows.push(ProvenRow {
            id: order.id.clone(),
            observed: (order.price, order.amount),
            price,
            amount,
        });
    };
    let order = store.order(&input.order_id)?;
    let filter = spot.then(|| spot_order_filter(order.kind));
    if price.is_some() || amount.is_some() {
        push(order, price, amount);
    }
    for (suffix, level) in [
        (STOP_LOSS_SUFFIX, parse(&input.stop_loss)),
        (TAKE_PROFIT_SUFFIX, parse(&input.take_profit)),
    ] {
        // A leg moves with a size edit; the parent's size is what is checked.
        if (level.is_some() || amount.is_some())
            && let Some(leg) = store.order(&format!("{}{suffix}", input.order_id))
        {
            push(leg, level, None);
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

    /// Whether the read shows every requested value on a still-resting order.
    fn confirmed_by(&self, read: &Mapped) -> bool {
        read.orders[0].status == OrderStatus::Open
            && self.rows.iter().all(|row| {
                read.orders.iter().any(|order| {
                    order.id == row.id
                        && row.price.is_none_or(|price| near(order.price, price))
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
    /// own row. A failed, refused or unconfirming read moves nothing; the census
    /// it asks for corrects the row.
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
                    .and_then(|row| map_order(row, cx.store, cx.now, hyro))
            });
        let Some(mapped) = mapped.filter(|mapped| read.confirmed_by(mapped)) else {
            return self.refresh_order_source(cx);
        };
        let now = cx.now;
        let mut moved = false;
        for row in &read.rows {
            let still_as_sent = cx.store.order(&row.id).is_some_and(|order| {
                order.status == OrderStatus::Open && reads(order, row.observed)
            });
            if !still_as_sent
                || self
                    .account
                    .newer_write_since(&read.order_id, read.mark, mapped.updated)
            {
                continue;
            }
            if let Some(order) = mapped.orders.iter().find(|order| order.id == row.id) {
                cx.store.upsert_order(Order {
                    last_update: now,
                    ..order.clone()
                });
                moved = true;
            }
        }
        if moved {
            self.account
                .note_amend_proven(&read.order_id, mapped.updated);
        }
    }
}
