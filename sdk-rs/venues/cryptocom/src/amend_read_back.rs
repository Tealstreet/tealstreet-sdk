//! TEAL-226: an amend ack is "simply a confirmation of the request", so the stored
//! row moves once a read of the order by id shows the edit. Rules and their
//! reasons: the README's "Amend read-back".
use crate::account::{OrderRow, id, status};
use crate::sign::Params;
use crate::wire::RestEnvelope;
use crate::{Cryptocom, Pending};
use safe_cex_engine::model::{Order, OrderStatus};
use safe_cex_engine::request_context::RetryPolicy;
use safe_cex_engine::selected_read::{AdmittedRead, ReadPolicy, ReadRequest, SelectedRead};
use safe_cex_engine::{Cx, Level, Method, VenueError, log::code, num};

/// An acknowledged amend's read-back: what it asked for, and the row as planned.
#[derive(Clone)]
pub struct ReadBack {
    id: String,
    advanced: bool,
    price: f64,
    quantity: f64,
    /// The (price, amount) the stored row showed when the amend was planned.
    observed: (f64, f64),
}

pub struct Request {
    pub(crate) context: AdmittedRead,
    read: ReadBack,
}

fn near(got: f64, want: f64) -> bool {
    (got - want).abs() <= want.abs() * 1e-9 + 1e-12
}

fn reads(order: &Order, (price, amount): (f64, f64)) -> bool {
    near(order.price, price) && near(order.amount, amount)
}

impl ReadBack {
    pub(crate) fn new(order: &Order, advanced: bool, price: f64, quantity: f64) -> Self {
        Self {
            id: order.id.clone(),
            advanced,
            price,
            quantity,
            observed: (order.price, order.amount),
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
                return self.reconcile(cx);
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
        self.reconcile(cx);
    }

    /// A read that confirms the edit moves a row still as planned to the read's own
    /// row, stamped with its venue time. A failed, refused or unconfirming read moves
    /// nothing, and nor does one the row changed under since planning; the census
    /// each asks for corrects it.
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
            return self.reconcile(cx);
        };
        // A read with no venue time cannot be ordered against the stream.
        let (Some(at), Some(stored)) = (
            row.update_time.or(row.time_updated),
            cx.store.order(&read.id).cloned(),
        ) else {
            return self.reconcile(cx);
        };
        // A newer write already stands; older frames cannot move it back.
        if stored.last_update > at {
            return;
        }
        let shown = row.order(cx.now, Some(&stored));
        if reads(&stored, (shown.price, shown.amount)) {
            // Already shown: the read's time still holds older frames off.
            cx.store
                .update_order(&read.id, |order| order.last_update = at);
            return;
        }
        if !(stored.status == OrderStatus::Open && reads(&stored, read.observed)) {
            // Changed since planning, e.g. by an earlier edit's proof: re-read.
            return self.reconcile(cx);
        }
        // A fill never runs backwards, whatever the read shows.
        let filled = shown.filled.max(stored.filled);
        self.order_written(&read.id);
        cx.store.upsert_order(Order {
            filled,
            remaining: (shown.amount - filled).max(0.0),
            ..shown
        });
    }
}
