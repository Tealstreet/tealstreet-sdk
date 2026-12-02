//! TEAL-226: an amend ack's sCode `0` is only "accepted", so the stored row moves
//! once a read of the order or algo by id shows the edit. Rules and their
//! reasons: the README's "Amend read-back".
use crate::account::ReadOrder;
use crate::wire::OrderRow;
use crate::{Okx, Pending};
use safe_cex_engine::model::{Order, OrderStatus};
use safe_cex_engine::{Cx, Level, VenueError, log::code, num};

/// An acknowledged amend's read-back: the rows it may move, as they read when planned.
pub struct ReadBack {
    inst_id: String,
    /// The ordId, or the algoId of an algo amend.
    native: String,
    algo: bool,
    /// Native fields of the read row and the values they must show.
    fields: Vec<(&'static str, f64)>,
    /// Each stored row the edit moves, with the (price, amount) it showed.
    rows: Vec<(String, (f64, f64))>,
    /// Where the order write sequence stood when the amend was planned.
    mark: u64,
}

fn near(got: f64, want: f64) -> bool {
    (got - want).abs() <= want.abs() * 1e-9 + 1e-12
}

fn reads(order: &Order, (price, amount): (f64, f64)) -> bool {
    near(order.price, price) && near(order.amount, amount)
}

fn field<'a>(row: &OrderRow<'a>, name: &str) -> &'a str {
    match name {
        "px" => row.px,
        "sz" => row.sz,
        "triggerPx" => row.trigger_px,
        "slTriggerPx" => row.sl_trigger_px,
        "tpTriggerPx" => row.tp_trigger_px,
        _ => "",
    }
}

pub(crate) fn venue_ms(raw: &str) -> Option<u64> {
    raw.parse::<u64>().ok().filter(|ms| *ms > 0)
}

impl ReadBack {
    pub(crate) fn new(
        inst_id: &str,
        native: &str,
        algo: bool,
        fields: Vec<(&'static str, f64)>,
        rows: Vec<(String, (f64, f64))>,
        mark: u64,
    ) -> Option<Self> {
        (!fields.is_empty() && !rows.is_empty()).then(|| Self {
            inst_id: inst_id.into(),
            native: native.into(),
            algo,
            fields,
            rows,
            mark,
        })
    }

    /// Only one ack naming the edited order leads to its read-back.
    pub(crate) fn acked_by(&self, ord_id: &str, algo_id: &str) -> bool {
        (if self.algo { algo_id } else { ord_id }) == self.native
    }

    pub(crate) fn path(&self) -> String {
        let encode = safe_cex_engine::url::encode_component;
        if self.algo {
            format!("/api/v5/trade/order-algo?algoId={}", encode(&self.native))
        } else {
            format!(
                "/api/v5/trade/order?instId={}&ordId={}",
                encode(&self.inst_id),
                encode(&self.native)
            )
        }
    }

    /// The read's row for this order, if it rests and shows every requested value.
    fn confirming<'r, 'a>(&self, rows: &'r [OrderRow<'a>]) -> Option<&'r OrderRow<'a>> {
        rows.iter().find(|row| {
            (if self.algo { row.algo_id } else { row.ord_id }) == self.native
                && matches!(
                    row.state,
                    "live" | "partially_filled" | "partially_effective" | "pause"
                )
                && self
                    .fields
                    .iter()
                    .all(|(name, want)| near(num::parse(field(row, name)), *want))
        })
    }
}

impl Okx {
    /// A read that confirms the edit moves each row still as planned to the read's
    /// own row. A failed, refused or unconfirming read moves nothing, and nor does
    /// one a row changed under since planning; the census each asks for corrects it.
    pub(crate) fn on_amend_read_back(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        read: &ReadBack,
        data: Result<&str, VenueError>,
    ) {
        let data = match data {
            Ok(data) => data,
            Err(error) => {
                cx.notice_error(Level::Warn, code::REQUEST_FAILED, &error);
                return self.census(cx);
            }
        };
        let rows = serde_json::from_str::<Vec<OrderRow<'_>>>(data).unwrap_or_default();
        let Some(row) = read.confirming(&rows) else {
            return self.census(cx);
        };
        let at = venue_ms(row.u_time);
        match self.account.read_order(&read.native, read.mark, at) {
            // A newer write already stands; older frames cannot move it back.
            ReadOrder::Older => return,
            // Nothing orders the read against an untimed write: re-read.
            ReadOrder::Unordered => return self.census(cx),
            ReadOrder::Current => {}
        }
        let mapped = self.orders(cx, row);
        let (mut moved, mut behind) = (Vec::new(), false);
        for (id, observed) in &read.rows {
            let Some(shown) = mapped.iter().find(|order| order.id == *id) else {
                // Filed under another id (a trigger's new kind): its frame or census moves it.
                behind = true;
                continue;
            };
            let stored = cx.store.order(id);
            if stored.is_some_and(|order| reads(order, (shown.price, shown.amount))) {
                continue;
            }
            let as_planned = stored.is_some_and(|order| {
                matches!(order.status, OrderStatus::Open | OrderStatus::Updating)
                    && reads(order, *observed)
            });
            // Changed since planning, e.g. by an earlier edit's proof: re-read.
            if !as_planned {
                behind = true;
                continue;
            }
            moved.push(Order {
                last_update: cx.now,
                ..shown.clone()
            });
        }
        // A fill never runs backwards, whatever the read shows.
        let fills: Vec<Order> = moved
            .iter()
            .filter_map(|order| {
                let stored = cx.store.order(&order.id)?;
                (stored.filled > order.filled).then(|| Order {
                    filled: stored.filled,
                    extra: stored.extra.clone(),
                    ..order.clone()
                })
            })
            .collect();
        // Moved or already shown, the read's time joins the order's writes.
        self.apply_amend_rows(cx, row, &read.native, at, moved);
        self.advance_fill(cx, &fills);
        if behind {
            self.census(cx);
        }
    }
}
