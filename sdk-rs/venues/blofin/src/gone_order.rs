//! How an order BloFin's cancel found gone ended: "filled, triggered, canceled or does not
//! exist" covers them all, so the order's own row decides (TEAL-1262).
use crate::account::Request;
use crate::trading::Target;
use crate::wire::{Str, nullable_text};
use crate::{Blofin, Pending};
use safe_cex_engine::gone_order::{GoneRead, OrderEnd};
use safe_cex_engine::url::encode;
use safe_cex_engine::{CommandId, Cx};
use serde::Deserialize;
use std::collections::VecDeque;

/// Orders kept for their status read; an evicted one's cancel ends unconfirmed.
const KEPT: usize = 256;

/// What names a gone order at BloFin, by its engine id: the cancel ends its row and source.
#[derive(Default)]
pub(crate) struct GoneTargets(VecDeque<(String, Target)>);

impl Blofin {
    /// Each id the caller named for this target. `end` is what the answer already proves.
    pub(crate) fn cancel_found_gone(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        command: CommandId,
        target: &Target,
        end: Option<OrderEnd>,
    ) {
        for id in &target.named {
            let attached = target.attached(id);
            // An answer proving the entry cancelled shows no fill, so a leg needs its row.
            let end = end.filter(|_| !attached);
            if end.is_none() {
                let kept = &mut self.trading.gone.0;
                kept.retain(|(held, _)| held != id);
                if kept.len() == KEPT {
                    kept.pop_front();
                }
                kept.push_back((id.clone(), target.clone()));
            }
            cx.cancel_found_gone(command, id, end);
        }
    }

    pub(crate) fn gone_order_get(&mut self, cx: &mut Cx<'_, Pending>, read: GoneRead) {
        let kept = self.trading.gone.0.iter().find(|(id, _)| *id == read.id);
        let Some((_, target)) = kept else {
            return cx.gone_order_read(read.token, None);
        };
        let (id, instrument) = (encode(&target.id), encode(&target.inst_id));
        let path = match target.family {
            0 => format!("/api/v1/trade/order-detail?instId={instrument}&orderId={id}"),
            1 => format!("/api/v1/trade/orders-tpsl-history?instId={instrument}&tpslId={id}"),
            _ => format!(
                "/api/v1/trade/orders-algo-history?instId={instrument}&algoId={id}&orderType=trigger"
            ),
        };
        let request = Request::GoneOrder {
            token: read.token,
            family: target.family,
            id: target.id.clone(),
            attached: target.attached(&read.id),
        };
        self.private_read(cx, &path, request, false);
    }
}

impl Target {
    /// Whether `id` is a leg attached to this entry, not an order of its own.
    fn attached(&self, id: &str) -> bool {
        self.family == 0 && id != self.id
    }
}

/// `None` while the order is live, not listed, or not the one asked for. An `attached` leg is
/// settled from its entry's row.
pub(crate) fn order_end(body: &str, family: u8, id: &str, attached: bool) -> Option<OrderEnd> {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Row<'a> {
        #[serde(borrow, default, deserialize_with = "nullable_text")]
        order_id: Str<'a>,
        #[serde(borrow, default, deserialize_with = "nullable_text")]
        tpsl_id: Str<'a>,
        #[serde(borrow, default, deserialize_with = "nullable_text")]
        algo_id: Str<'a>,
        #[serde(borrow, default, deserialize_with = "nullable_text")]
        state: Str<'a>,
        #[serde(
            default,
            deserialize_with = "safe_cex_engine::de::lenient_optional_number"
        )]
        filled_size: Option<f64>,
    }
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Rows<'a> {
        Many(#[serde(borrow)] Vec<Row<'a>>),
        One(#[serde(borrow)] Row<'a>),
    }
    #[derive(Deserialize)]
    struct Reply<'a> {
        #[serde(borrow)]
        data: Rows<'a>,
    }
    let rows = match serde_json::from_str::<Reply<'_>>(body).ok()?.data {
        Rows::Many(rows) => rows,
        Rows::One(row) => vec![row],
    };
    let mut rows = rows.iter().filter(|row| {
        id == match family {
            0 => &*row.order_id,
            1 => &*row.tpsl_id,
            _ => &*row.algo_id,
        }
    });
    let (Some(row), None) = (rows.next(), rows.next()) else {
        return None;
    };
    let end = match &*row.state {
        // BloFin counts contracts, so the message leaves the amounts out.
        "filled" => OrderEnd::Filled(None),
        "canceled" | "partially_canceled" | "order_failed" => OrderEnd::Cancelled,
        "effective" => OrderEnd::Triggered,
        _ => return None,
    };
    if attached {
        end.of_attached(row.filled_size)
    } else {
        Some(end)
    }
}
