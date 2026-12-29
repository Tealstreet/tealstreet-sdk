//! How an order Bitunix's cancel found gone ended: `20007` covers a fill and a cancel alike,
//! so the order's own row decides (TEAL-1262).
use crate::account::ReadCustody;
use crate::sign::Params;
use crate::trading::{ORDER_DETAIL, TPSL_HISTORY, history_rows};
use crate::wire::OrderRow;
use crate::{BitunixFutures, Pending, error};
use safe_cex_engine::gone_order::{GoneRead, OrderEnd};
use safe_cex_engine::{CommandId, Cx, Response};
use serde::Deserialize;
use std::collections::VecDeque;

/// Orders kept for their status read; an evicted one's cancel ends unconfirmed.
const KEPT: usize = 256;

/// What a gone engine id is at Bitunix: the cancel ends the metadata that says so.
#[derive(Clone)]
struct Target {
    native: String,
    /// A standalone TP/SL order, which only the TP/SL history lists.
    tpsl: bool,
    /// An entry's own leg, settled from the entry's row (`OrderEnd::of_attached`).
    attached: bool,
}

#[derive(Default)]
pub(crate) struct GoneTargets(VecDeque<(String, Target)>);

pub struct Read {
    token: u64,
    target: Target,
    pub(crate) custody: Option<ReadCustody>,
}

impl BitunixFutures {
    /// The engine keeps a plain cancel open until `id` proves how it ended. `tpsl` is the
    /// native TP/SL order the cancel named, if it named one.
    pub(crate) fn cancel_found_gone(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        command: CommandId,
        id: &str,
        tpsl: Option<&str>,
    ) {
        let target = match tpsl {
            Some(native) => Target {
                native: native.to_owned(),
                tpsl: true,
                attached: false,
            },
            None => {
                let native = self.account.native_order_id(id, false);
                let native = native.split_once("__").map_or(native, |(entry, _)| entry);
                Target {
                    native: native.to_owned(),
                    tpsl: false,
                    attached: native != id,
                }
            }
        };
        let kept = &mut self.trading.gone.0;
        kept.retain(|(held, _)| held != id);
        if kept.len() == KEPT {
            kept.pop_front();
        }
        kept.push_back((id.to_owned(), target));
        cx.cancel_found_gone(command, id, None);
    }

    pub(crate) fn gone_order_get(&mut self, cx: &mut Cx<'_, Pending>, read: GoneRead) {
        let kept = self.trading.gone.0.iter().find(|(id, _)| *id == read.id);
        let Some(target) = kept.map(|(_, target)| target.clone()) else {
            return cx.gone_order_read(read.token, None);
        };
        let (path, params) = if target.tpsl {
            if read.symbol.is_empty() {
                return cx.gone_order_read(read.token, None);
            }
            let params = Params::default()
                .str("limit", "100")
                .str("symbol", &read.symbol);
            (TPSL_HISTORY, params)
        } else {
            let params = Params::default().str("orderId", &target.native);
            (ORDER_DETAIL, params)
        };
        let pending = Pending::GoneOrder(Read {
            token: read.token,
            target,
            custody: None,
        });
        self.signed_request(cx, path, params, pending);
    }

    /// `response` is none when the read failed.
    pub(crate) fn gone_order_settled(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        read: Read,
        response: Option<&Response<'_>>,
    ) {
        let end = response
            .and_then(|response| error::response_data(response, false).ok())
            .and_then(|data| {
                let end = order_end(data, &read.target)?;
                if read.target.attached {
                    end.of_attached(entry_filled(data))
                } else {
                    Some(end)
                }
            });
        cx.gone_order_read(read.token, end);
    }
}

/// An order's fill, only as its row states it: `OrderRow` reads a missing one as zero.
fn entry_filled(data: &str) -> Option<f64> {
    #[derive(Deserialize)]
    struct Fill {
        #[serde(
            rename = "tradeQty",
            default,
            deserialize_with = "safe_cex_engine::de::lenient_optional_number"
        )]
        filled: Option<f64>,
    }
    serde_json::from_str::<Fill>(data).ok()?.filled
}

/// `None` while the order is live, not listed, or not the one asked for. A fired TP/SL reads
/// as `None` too: Bitunix documents no status that says what its execution did.
fn order_end(data: &str, target: &Target) -> Option<OrderEnd> {
    let rows: Vec<OrderRow<'_>> = if target.tpsl {
        history_rows(data)?.1
    } else {
        vec![serde_json::from_str(data).ok()?]
    };
    let mut rows = rows.iter().filter(|row| row.order_id == target.native);
    let (Some(row), None) = (rows.next(), rows.next()) else {
        return None;
    };
    match &*row.order_status {
        "FILLED" if !target.tpsl => Some(OrderEnd::filled(row.trade_qty.0, row.qty.0)),
        "CANCELED" | "CANCELLED" | "SYSTEM_CANCELED" => Some(OrderEnd::Cancelled),
        _ => None,
    }
}
