//! How an order Bitget's cancel found gone ended: "does not exist" covers a fill, a trigger
//! and a cancel alike, so the order's own row decides (TEAL-1262).
use crate::account::order_status;
use crate::sign::{self, encode};
use crate::wire::{Envelope, Identifier, Number};
use crate::{BitgetFutures, Pending, paths, read_policy};
use safe_cex_engine::gone_order::{GoneRead, OrderEnd};
use safe_cex_engine::model::OrderStatus;
use safe_cex_engine::request_context::{Context, Scope};
use safe_cex_engine::{CommandId, Cx, Method, Response};
use serde::Deserialize;
use std::collections::VecDeque;

/// Orders kept for their status read; an evicted one's cancel ends unconfirmed.
const KEPT: usize = 256;

/// The one list that can say how an order ended, fixed by the endpoint that cancelled it.
#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Book {
    Regular,
    /// A Classic trigger order, under the plan type its lists take.
    Plan(&'static str),
    Strategy,
}

#[derive(Clone, PartialEq)]
pub(crate) struct Target {
    pub(crate) native: String,
    /// `native` is the client id: Bitget's own never arrived.
    pub(crate) by_client: bool,
    pub(crate) symbol: String,
    pub(crate) book: Book,
}

#[derive(Default)]
pub(crate) struct GoneTargets(VecDeque<(String, CommandId, Target)>);

pub struct Read {
    context: Context,
    token: u64,
    id: String,
    target: Target,
}

impl BitgetFutures {
    /// The engine keeps a plain cancel open until `id` proves how it ended. No target
    /// means nothing can say.
    pub(crate) fn cancel_found_gone(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        command: CommandId,
        id: &str,
        target: Option<Target>,
    ) {
        let kept = &mut self.trading.gone.0;
        kept.retain(|(held, ..)| held != id);
        if let Some(target) = target {
            if kept.len() == KEPT {
                kept.pop_front();
            }
            kept.push_back((id.to_owned(), command, target));
        }
        cx.cancel_found_gone(command, id, None);
    }

    pub(crate) fn gone_order_get(&mut self, cx: &mut Cx<'_, Pending>, read: GoneRead) {
        let kept = self.trading.gone.0.iter().find(|(id, ..)| *id == read.id);
        let Some(target) = kept.map(|(.., target)| target.clone()) else {
            return cx.gone_order_read(read.token, None);
        };
        // Bitget asked for silence; the engine asks again while its bound allows.
        if cx.now < self.account.rest_paused_until {
            return cx.gone_order_read(read.token, None);
        }
        let key = if target.by_client {
            "clientOid"
        } else {
            "orderId"
        };
        let (id, product) = (encode(&target.native), self.product());
        let path = match target.book {
            Book::Regular if self.account.uta => format!("{}?{key}={id}", paths::UTA_ORDER_INFO),
            Book::Regular => format!(
                "{}?symbol={}&productType={product}&{key}={id}",
                paths::ORDER_DETAIL,
                encode(&target.symbol)
            ),
            Book::Plan(plan) => format!(
                "{}?symbol={}&productType={product}&planType={plan}&{key}={id}",
                paths::PLAN_HISTORY,
                encode(&target.symbol)
            ),
            Book::Strategy => format!(
                "{}?category={}&type=tpsl&limit=100",
                paths::UTA_STRATEGY_HISTORY,
                product.to_uppercase()
            ),
        };
        let (credential, identity) = self.read_selection(&path);
        let Ok(context) = cx.http_context(Scope::Background, read_policy(credential)) else {
            return cx.gone_order_read(read.token, None);
        };
        let pending = Pending::GoneOrder(Read {
            context: context.clone(),
            token: read.token,
            id: read.id,
            target,
        });
        if let Err((Pending::GoneOrder(read), _)) = cx.request_signed_managed(
            context,
            None,
            Method::Get,
            format!("{}{path}", paths::REST),
            None,
            Box::new(sign::Http::new(identity, path)),
            pending,
        ) {
            self.gone_order_settled(cx, read, None);
        }
    }

    /// `response` is none when the read failed.
    pub(crate) fn gone_order_settled(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        read: Read,
        response: Option<&Response<'_>>,
    ) {
        let delivered = cx
            .validate_background_read_http_delivery(&read.context)
            .is_ok();
        let _ = cx.finish_http_context(&read.context);
        if let Some(response) = response {
            self.observe_rest_pause(cx.now, response);
        }
        let end = response
            .filter(|response| delivered && response.status == 200)
            .and_then(|response| order_end(response.body, &read.target));
        // An entry's preset leg settles from the entry's row.
        let own = |id: &str| {
            let (end, filled) = end?;
            if read.target.book == Book::Regular && id != read.target.native {
                end.of_attached(filled)
            } else {
                Some(end)
            }
        };
        // So its one row settles the entry and its legs alike.
        for (id, command, target) in &self.trading.gone.0 {
            if *target == read.target
                && let Some(end) = own(id)
            {
                cx.cancel_found_gone(*command, id, Some(end));
            }
        }
        cx.gone_order_read(read.token, own(&read.id));
    }
}

/// The end and the fill its row shows; `None` while the order is live, not listed, or not
/// the one asked for.
fn order_end(body: &str, target: &Target) -> Option<(OrderEnd, Option<f64>)> {
    #[derive(Default, Deserialize)]
    #[serde(rename_all = "camelCase", default)]
    struct Row<'a> {
        #[serde(borrow)]
        order_id: Identifier<'a>,
        #[serde(borrow)]
        client_oid: Identifier<'a>,
        state: Option<String>,
        plan_status: Option<String>,
        order_status: Option<String>,
        status: Option<String>,
        size: Number,
        qty: Number,
        base_volume: Number,
        cum_exec_qty: Number,
    }
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Page<'a> {
        #[serde(borrow, alias = "list")]
        entrusted_list: Option<Vec<Row<'a>>>,
    }
    let rows = if target.book == Book::Regular {
        vec![
            serde_json::from_str::<Envelope<Row<'_>>>(body)
                .ok()?
                .checked()
                .ok()?,
        ]
    } else {
        serde_json::from_str::<Envelope<Page<'_>>>(body)
            .ok()?
            .checked()
            .ok()?
            .entrusted_list?
    };
    let mut rows = rows.iter().filter(|row| {
        let id = if target.by_client {
            &row.client_oid
        } else {
            &row.order_id
        };
        id.text() == target.native
    });
    let (Some(row), None) = (rows.next(), rows.next()) else {
        return None;
    };
    let status = [&row.state, &row.plan_status, &row.order_status, &row.status]
        .into_iter()
        .flatten()
        .find(|status| !status.is_empty())?;
    let filled = row.base_volume.0.or(row.cum_exec_qty.0);
    let end = match order_status(status)? {
        OrderStatus::Canceled => OrderEnd::Cancelled,
        OrderStatus::Closed if target.book != Book::Regular => OrderEnd::Triggered,
        OrderStatus::Closed => OrderEnd::filled(
            filled.unwrap_or_default(),
            row.size.0.or(row.qty.0).unwrap_or_default(),
        ),
        _ => return None,
    };
    Some((end, filled))
}
