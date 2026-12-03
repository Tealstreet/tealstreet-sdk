//! TEAL-226: an amend ack is "simply a confirmation of the request", so the stored
//! row moves once a read of the order by id shows the edit. Rules and their
//! reasons: the README's "Amend read-back".
use crate::account::{OrderRow, differs, id, status, with_larger_fill};
use crate::sign::Params;
use crate::wire::RestEnvelope;
use crate::{Cryptocom, Pending};
use safe_cex_engine::model::{Order, OrderStatus};
use safe_cex_engine::request_context::RetryPolicy;
use safe_cex_engine::selected_read::{AdmittedRead, ReadPolicy, ReadRequest, SelectedRead};
use safe_cex_engine::{Cx, Level, Method, VenueError, log::code, num};

/// An acknowledged amend's read-back: the order and what it asked for.
#[derive(Clone)]
pub struct ReadBack {
    id: String,
    advanced: bool,
    price: f64,
    quantity: f64,
}

pub struct Request {
    pub(crate) context: AdmittedRead,
    read: ReadBack,
}

fn near(got: f64, want: f64) -> bool {
    (got - want).abs() <= want.abs() * 1e-9 + 1e-12
}

impl ReadBack {
    pub(crate) fn new(order: &Order, advanced: bool, price: f64, quantity: f64) -> Self {
        Self {
            id: order.id.clone(),
            advanced,
            price,
            quantity,
        }
    }

    pub(crate) fn id(&self) -> &str {
        &self.id
    }

    /// The read's row if it rests and shows the requested price and quantity.
    fn confirms(&self, row: &OrderRow<'_>) -> bool {
        let price = if self.advanced {
            row.ref_price.or(row.trigger_price)
        } else {
            row.limit_price
        };
        id(row.order_id) == self.id
            && status(row.status.or(row.order_status).unwrap_or("")) == OrderStatus::Open
            && price.is_some_and(|price| near(num::parse(price), self.price))
            && near(num::parse(row.quantity), self.quantity)
    }
}

impl Cryptocom {
    pub(crate) fn send_amend_read_back(&mut self, cx: &mut Cx<'_, Pending>, read: ReadBack) {
        let path = if read.advanced {
            "private/advanced/get-order-detail"
        } else {
            "private/get-order-detail"
        };
        let policy = ReadPolicy {
            timeout_ms: 20_000,
            pacing: None,
            retry: RetryPolicy::Never,
        };
        let admitted = match SelectedRead::background(cx, self.selected_read(), policy) {
            Ok(admitted) => admitted,
            Err(_) => {
                cx.notice(
                    Level::Warn,
                    code::REQUEST_FAILED,
                    "Crypto.com amend read-back was not admitted",
                );
                return self.owe_order_census(cx);
            }
        };
        let url = format!("{}/{path}", self.rest);
        let params = Params::default().text("order_id", &read.id);
        let queued = admitted.queue(
            cx,
            ReadRequest {
                method: Method::Post,
                url: url.clone(),
                body: None,
                stream: None,
            },
            |identity| {
                Box::new(crate::sign::Envelope::http(
                    identity.clone(),
                    path,
                    params,
                    &url,
                ))
            },
            |context| Pending::AmendReadBack(Box::new(Request { context, read })),
        );
        if let Err((pending, error)) = queued {
            self.amend_read_back_failed(cx, pending, error.read_venue_error());
        }
    }

    pub(crate) fn amend_read_back_failed(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        pending: Pending,
        error: VenueError,
    ) {
        if let Pending::AmendReadBack(request) = pending {
            let _ = cx.finish_http_context(request.context.context());
        }
        cx.notice_error(Level::Warn, code::REQUEST_FAILED, &error);
        self.owe_order_census(cx);
    }

    /// A read that confirms the edit is the newest state there is unless the stored
    /// row is newer: the row moves to it, stamped with its venue time, keeping the
    /// larger fill. A failed, refused, unconfirming or untimed read moves nothing, and
    /// nor does one at the stored row's own time showing something else; each owes
    /// an order census.
    pub(crate) fn amend_read_back_response(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        request: Request,
        body: &str,
    ) {
        let read = &request.read;
        let row = serde_json::from_str::<RestEnvelope<'_>>(body)
            .ok()
            .filter(|envelope| envelope.code == 0)
            .and_then(|envelope| envelope.result)
            .and_then(|result| serde_json::from_str::<OrderRow<'_>>(result.get()).ok());
        let Some(row) = row.filter(|row| read.confirms(row)) else {
            return self.owe_order_census(cx);
        };
        let Some(stored) = cx.store.order(&read.id).cloned() else {
            return self.owe_order_census(cx);
        };
        let shown = row.order(cx.now, Some(&stored));
        // A read with no venue time cannot be ordered against the stream; one the
        // clock decoder had to stamp locally is no better.
        if row.update_time.or(row.time_updated) != Some(shown.last_update) {
            return self.owe_order_census(cx);
        }
        // A newer write already stands; older frames cannot move it back, but the
        // read's fill, which never runs backwards, is taken (Codex on #4026).
        if stored.last_update > shown.last_update {
            return Self::advance_fill(cx, &stored, &shown);
        }
        if stored.last_update == shown.last_update && differs(&stored, &shown) {
            Self::advance_fill(cx, &stored, &shown);
            return self.owe_order_census(cx);
        }
        self.order_written(&read.id);
        cx.store.upsert_order(with_larger_fill(shown, &stored));
    }

    /// The stored row with `shown`'s fill when larger, and what is left of it.
    fn advance_fill(cx: &mut Cx<'_, Pending>, stored: &Order, shown: &Order) {
        if shown.filled > stored.filled {
            let filled = shown.filled;
            cx.store.update_order(&stored.id, |stored| {
                stored.filled = filled;
                stored.remaining = (stored.amount - filled).max(0.0);
            });
        }
    }
}
