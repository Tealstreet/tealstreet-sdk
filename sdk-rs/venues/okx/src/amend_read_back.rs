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

/// How far a venue time may run ahead of the clock and still order writes.
const MAX_VENUE_TIME_AHEAD_MS: f64 = 300_000.0;

/// A row's venue time. One far ahead of the clock would hold every later write
/// off for good, so it counts as untimed.
pub(crate) fn venue_ms(raw: &str, now: f64) -> Option<u64> {
    raw.parse::<u64>()
        .ok()
        .filter(|ms| *ms > 0 && (*ms as f64) <= now + MAX_VENUE_TIME_AHEAD_MS)
}

/// Whether `orders` differ in price or size from the stored rows, or the stored
/// order holds a leg `orders` lacks: membership is compared both ways.
pub(crate) fn conflicts(store: &safe_cex_engine::Store, orders: &[Order]) -> bool {
    let native = crate::trading::native_id;
    let Some(parent) = orders.first().map(|order| native(&order.id)) else {
        return false;
    };
    let missing = store.orders().iter().any(|stored| {
        native(&stored.id) == parent && !orders.iter().any(|order| order.id == stored.id)
    });
    missing
        || orders.iter().any(|order| {
            store
                .order(&order.id)
                .is_none_or(|stored| !reads(stored, (order.price, order.amount)))
        })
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
        let at = venue_ms(row.u_time, cx.now);
        let mapped = self.orders(cx, row);
        match self.account.read_order(&read.native, read.mark, at) {
            // A newer write already stands; older frames cannot move it back, but
            // the read's fill, which never runs backwards, is taken (Codex on #4026).
            ReadOrder::Older => return self.advance_fill(cx, &mapped),
            // Nothing orders the read against an untimed write: re-read.
            ReadOrder::Unordered => {
                self.advance_fill(cx, &mapped);
                return self.census(cx);
            }
            // A write at the read's own time showing something else: re-read.
            ReadOrder::Tie if conflicts(cx.store, &mapped) => {
                self.advance_fill(cx, &mapped);
                return self.census(cx);
            }
            ReadOrder::Tie | ReadOrder::Current => {}
        }
        // Ordered after every write the order took, a timed read is the newest state
        // there is; only an untimed one needs the row as planned (CodeRabbit on #4026).
        let ordered = at.is_some();
        // A fill never runs backwards: each row's larger fill, as stored or as read.
        let fills: Vec<Order> = mapped
            .iter()
            .filter_map(|shown| {
                let stored = cx.store.order(&shown.id)?;
                Some(if stored.filled > shown.filled {
                    stored.clone()
                } else {
                    shown.clone()
                })
            })
            .collect();
        // A timed read fences the whole order, so it reconciles every row the order
        // has, stored or read, not only those the amend named (Codex on #4026).
        let mut ids: Vec<String> = read.rows.iter().map(|(id, _)| id.clone()).collect();
        if ordered {
            let native = crate::trading::native_id;
            let stored = cx
                .store
                .orders()
                .iter()
                .filter(|order| native(&order.id) == read.native)
                .map(|order| order.id.clone());
            for id in mapped.iter().map(|order| order.id.clone()).chain(stored) {
                if !ids.contains(&id) {
                    ids.push(id);
                }
            }
        }
        let (mut moved, mut behind) = (Vec::new(), false);
        for id in &ids {
            let observed = read
                .rows
                .iter()
                .find(|(row, _)| row == id)
                .map(|(_, observed)| *observed);
            let Some(shown) = mapped.iter().find(|order| order.id == *id) else {
                // Filed under another id (a trigger's new kind) or gone from the read:
                // its frame or census moves it.
                behind = true;
                continue;
            };
            let stored = cx.store.order(id);
            if stored.is_some_and(|order| reads(order, (shown.price, shown.amount))) {
                continue;
            }
            let movable = stored.is_some_and(|order| {
                matches!(order.status, OrderStatus::Open | OrderStatus::Updating)
                    && (ordered || observed.is_some_and(|observed| reads(order, observed)))
            });
            // Untimed and changed since planning, or no longer resting: re-read.
            if !movable {
                behind = true;
                continue;
            }
            moved.push(Order {
                last_update: cx.now,
                ..shown.clone()
            });
        }
        // Moved or already shown, the read's time joins the order's writes. Left
        // behind, it fences nothing, so the census's rows can land.
        let fence = at.filter(|_| !behind);
        self.apply_amend_rows(cx, row, &read.native, fence, moved);
        self.advance_fill(cx, &fills);
        if behind {
            self.census(cx);
        }
    }
}
