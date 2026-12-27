//! How an order Phemex's cancel found gone ended: `OM_ORDER_NOT_FOUND` covers a fill and a
//! cancel alike, so the order's own row decides (TEAL-1262).
use crate::history::history_rows;
use crate::read_owners::Background;
use crate::trading::{encode, native};
use crate::wire::optional_number;
use crate::{Pending, PhemexPerpetuals};
use safe_cex_engine::gone_order::{GoneRead, OrderEnd};
use safe_cex_engine::selected_read::{ReadRequest, ReadRole};
use safe_cex_engine::{CommandId, Cx, Method};
use serde::Deserialize;
use std::collections::VecDeque;

/// Orders kept for their status read; an evicted one's cancel ends unconfirmed.
const KEPT: usize = 256;

/// The Phemex symbol each gone order was cancelled under, by engine id: a just-placed
/// order can be gone before the store ever held its row.
#[derive(Default)]
pub(crate) struct GoneSymbols(VecDeque<(String, String)>);

pub struct Request {
    token: u64,
    /// The engine id, which may be an attached leg of the order read.
    id: String,
}

impl PhemexPerpetuals {
    /// `end` is what the answer already proves of the order itself.
    pub(crate) fn cancel_found_gone(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        command: CommandId,
        id: &str,
        symbol: &str,
        end: Option<OrderEnd>,
    ) {
        let end = end.and_then(|end| own_end(id, end, None));
        if end.is_none() {
            let kept = &mut self.trading.gone.0;
            kept.retain(|(held, _)| held != id);
            if kept.len() == KEPT {
                kept.pop_front();
            }
            kept.push_back((id.to_owned(), symbol.to_owned()));
        }
        cx.cancel_found_gone(command, id, end);
    }

    pub(crate) fn gone_order_get(&mut self, cx: &mut Cx<'_, Pending>, read: GoneRead) {
        let kept = self.trading.gone.0.iter().find(|(id, _)| *id == read.id);
        let (Some((_, symbol)), Ok(order)) = (kept, native(&read.id)) else {
            return cx.gone_order_read(read.token, None);
        };
        // The venue asked for silence; the engine asks again while its bound allows.
        if cx.now < self.paused_until {
            return cx.gone_order_read(read.token, None);
        }
        let path = "/api-data/g-futures/orders/by-order-id";
        let query = format!("symbol={}&orderID={}", encode(symbol), encode(order));
        let Ok(admitted) = self.background_read(cx, ReadRole::Read { scope: None }) else {
            return cx.gone_order_read(read.token, None);
        };
        let request = Request {
            token: read.token,
            id: read.id,
        };
        let queued = admitted.queue(
            cx,
            ReadRequest {
                method: Method::Get,
                url: format!("{}{path}?{query}", self.rest()),
                body: None,
                stream: None,
            },
            |identity| {
                Box::new(crate::dispatch_signing::Http::new(
                    identity.clone(),
                    self.options.testnet,
                    Method::Get,
                    path.into(),
                    query,
                    None,
                ))
            },
            |read| {
                Pending::GoneOrder(Background {
                    read,
                    native: request,
                })
            },
        );
        if let Err((Pending::GoneOrder(read), _)) = queued {
            self.gone_order_settled(cx, read, None);
        }
    }

    /// `body` is the venue's answer, none when the read failed.
    pub(crate) fn gone_order_settled(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        read: Background<Request>,
        body: Option<&str>,
    ) {
        let _ = cx.finish_http_context(read.read.context());
        let Request { token, id } = read.native;
        let end = native(&id)
            .ok()
            .zip(body)
            .and_then(|(order, body)| order_end(body, order))
            .and_then(|(end, filled)| own_end(&id, end, filled));
        cx.gone_order_read(token, end);
    }
}

/// `end` as it holds for `id` itself, which may be a leg attached to the order that ended.
fn own_end(id: &str, end: OrderEnd, filled: Option<f64>) -> Option<OrderEnd> {
    if native(id).is_ok_and(|order| order == id) {
        Some(end)
    } else {
        end.of_attached(filled)
    }
}

/// The end and the fill its row shows; `None` while the order is live, not listed, or not
/// the one asked for.
fn order_end(body: &str, id: &str) -> Option<(OrderEnd, Option<f64>)> {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Row<'a> {
        #[serde(borrow, alias = "orderID")]
        order_id: std::borrow::Cow<'a, str>,
        #[serde(borrow)]
        ord_status: std::borrow::Cow<'a, str>,
        #[serde(default, deserialize_with = "optional_number")]
        order_qty_rq: Option<f64>,
        #[serde(default, deserialize_with = "optional_number")]
        cum_qty_rq: Option<f64>,
    }
    let rows: Vec<Row<'_>> = serde_json::from_str(history_rows(body)?).ok()?;
    let mut rows = rows.iter().filter(|row| row.order_id == id);
    let (Some(row), None) = (rows.next(), rows.next()) else {
        return None;
    };
    let end = match &*row.ord_status {
        "Filled" => OrderEnd::filled(
            row.cum_qty_rq.unwrap_or_default(),
            row.order_qty_rq.unwrap_or_default(),
        ),
        "Canceled" | "Deactivated" | "Rejected" => OrderEnd::Cancelled,
        "Triggered" => OrderEnd::Triggered,
        _ => return None,
    };
    Some((end, row.cum_qty_rq))
}
