//! How an order OKX answered `51400` for ended: that code covers filled, cancelled and
//! absent alike, so the order's own row decides (TEAL-1262).
use crate::trading::{is_algo, native_id};
use crate::{Okx, Pending, wire};
use safe_cex_engine::credential_selection::SlotPolicy;
use safe_cex_engine::gone_order::{GoneRead, OrderEnd};
use safe_cex_engine::request_context::{Context, RetryPolicy};
use safe_cex_engine::selected_read::{ReadPolicy, ReadRequest, ReadRole, SelectedRead};
use safe_cex_engine::url::encode_component;
use safe_cex_engine::{Cx, Method, Response};

pub struct Request {
    token: u64,
    native: String,
    context: Context,
}

impl Okx {
    /// One row by id: `/trade/order` (60 per 2 s) or `/trade/order-algo` (20 per 2 s).
    pub(crate) fn gone_order_get(&mut self, cx: &mut Cx<'_, Pending>, read: GoneRead) {
        let token = read.token;
        if self.queue_gone_order(cx, read).is_none() {
            cx.gone_order_read(token, None);
        }
    }

    fn queue_gone_order(&mut self, cx: &mut Cx<'_, Pending>, read: GoneRead) -> Option<()> {
        let native = native_id(&read.id).to_owned();
        let (instrument, algo) = match &read.order {
            Some(order) => (
                cx.store.market(&order.symbol)?.id.clone(),
                is_algo(order.kind),
            ),
            None => self.trading.acknowledged_route(&read.id)?,
        };
        let id = encode_component(&native);
        let path = if algo {
            format!("/api/v5/trade/order-algo?algoId={id}")
        } else {
            let instrument = encode_component(&instrument);
            format!("/api/v5/trade/order?instId={instrument}&ordId={id}")
        };
        let slots = self.read_slots(SlotPolicy::default());
        let selected = SelectedRead::select(&slots, ReadRole::Read { scope: None });
        let policy = ReadPolicy {
            timeout_ms: 5_000,
            pacing: None,
            retry: RetryPolicy::Never,
        };
        let background = SelectedRead::background(cx, selected, policy).ok()?;
        let request = Request {
            token: read.token,
            native,
            context: background.context().clone(),
        };
        let demo = self.options.testnet;
        let url = format!("{}{path}", self.rest());
        background
            .queue(
                cx,
                ReadRequest {
                    method: Method::Get,
                    url,
                    body: None,
                    stream: None,
                },
                |identity| {
                    Box::new(crate::sign::Http::new(Some(identity.clone()), path).demo(demo))
                },
                |_| Pending::GoneOrder(request),
            )
            .ok()
            .map(|_| ())
    }

    pub(crate) fn gone_order_response(
        cx: &mut Cx<'_, Pending>,
        request: Request,
        response: Option<Response<'_>>,
    ) {
        let _ = cx.finish_http_context(&request.context);
        let end = response
            .filter(|response| (200..300).contains(&response.status))
            .and_then(|response| order_end(response.body, &request.native));
        cx.gone_order_read(request.token, end);
    }
}

/// `None` while the row is live, absent (`51603`) or not this order's.
pub(crate) fn order_end(body: &str, native: &str) -> Option<OrderEnd> {
    let envelope: wire::Envelope<'_> = serde_json::from_str(body).ok()?;
    if envelope.code != "0" {
        return None;
    }
    let rows: Vec<wire::OrderRow<'_>> = serde_json::from_str(envelope.data?.get()).ok()?;
    let [row] = rows.as_slice() else {
        return None;
    };
    if native
        != if row.algo_id.is_empty() {
            row.ord_id
        } else {
            row.algo_id
        }
    {
        return None;
    }
    match row.state {
        // OKX counts contracts, so the message leaves the amounts out.
        "filled" => Some(OrderEnd::Filled(None)),
        // `order_failed`: the algo fired, but OKX refused the order it would have placed.
        "canceled" | "mmp_canceled" | "order_failed" => Some(OrderEnd::Cancelled),
        "effective" | "partially_effective" | "partially_failed" => Some(OrderEnd::Triggered),
        _ => None,
    }
}
