//! How an order Binance answered "unknown order" for ended: `-2011`, and `-2013` on an algo
//! order, cover filled, cancelled and absent alike, so the order's own row decides (TEAL-1262).
use crate::sign::Query;
use crate::trading::CancelTarget;
use crate::{BinanceFutures, Pending};
use safe_cex_engine::gone_order::{GoneRead, OrderEnd};
use safe_cex_engine::{CommandId, Cx};
use serde::Deserialize;
use std::collections::VecDeque;

/// Targets kept for their status read; an evicted one's cancel ends unconfirmed.
const KEPT: usize = 256;

/// What a gone order was cancelled by. A client id alone may name a newer order since.
#[derive(Default)]
pub(crate) struct GoneTargets(VecDeque<(CancelTarget, bool)>);

pub struct Request {
    token: u64,
    target: CancelTarget,
    algo: bool,
}

impl BinanceFutures {
    /// `end` is what Binance's answer already proves; otherwise the order is read.
    pub(crate) fn cancel_found_gone(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        command: CommandId,
        target: &CancelTarget,
        algo: bool,
        end: Option<OrderEnd>,
    ) {
        if end.is_none() {
            let kept = &mut self.trading.gone.0;
            kept.retain(|(held, _)| held.id != target.id);
            if kept.len() == KEPT {
                kept.pop_front();
            }
            kept.push_back((target.clone(), algo));
        }
        cx.cancel_found_gone(command, &target.id, end);
        if !algo {
            self.entry_gone(command, target, end);
        }
    }

    pub(crate) fn gone_order_get(&mut self, cx: &mut Cx<'_, Pending>, read: GoneRead) {
        let kept = self.trading.gone.0.iter().find(|(t, _)| t.id == read.id);
        let Some((target, algo)) = kept.cloned().filter(|_| !self.background_paused(cx.now)) else {
            return cx.gone_order_read(read.token, None);
        };
        let query = match (algo, target.native) {
            (true, Some(native)) => Query::new().str("algoId", &native.to_string()),
            (true, None) => return cx.gone_order_read(read.token, None),
            (false, Some(native)) => Query::new()
                .str("symbol", &target.symbol)
                .str("orderId", &native.to_string()),
            (false, None) => Query::new()
                .str("symbol", &target.symbol)
                .str("origClientOrderId", &target.id),
        };
        let path = if algo {
            self.paths.conditional_order
        } else {
            self.paths.order
        };
        let request = Request {
            token: read.token,
            target,
            algo,
        };
        self.background_signed_read(cx, path, query, None, Pending::GoneOrder(request));
    }

    pub(crate) fn gone_order_response(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        request: Request,
        body: Option<&str>,
    ) {
        let end = body.and_then(|body| {
            if request.algo {
                algo_end(body, &request.target)
            } else {
                self.order_end(body, &request.target)
            }
        });
        cx.gone_order_read(request.token, end);
    }

    /// `None` while the row is live or not this order's.
    pub(crate) fn order_end(&self, body: &str, target: &CancelTarget) -> Option<OrderEnd> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Row {
            #[serde(deserialize_with = "crate::options::native_id")]
            order_id: u64,
            symbol: String,
            status: String,
            #[serde(default)]
            client_order_id: Option<String>,
            #[serde(default)]
            orig_qty: Option<String>,
            #[serde(default)]
            executed_qty: Option<String>,
        }
        let row: Row = serde_json::from_str(body).ok()?;
        let own = match target.native {
            Some(native) => row.order_id == native,
            None => row.client_order_id.as_deref() == Some(target.id.as_str()),
        };
        if !own || row.symbol != target.symbol {
            return None;
        }
        match row.status.as_str() {
            // COIN-M and Options count contracts, so the message leaves the amounts out.
            "FILLED" if self.is_inverse() || self.is_options() => Some(OrderEnd::Filled(None)),
            "FILLED" => {
                let size = |value: Option<String>| {
                    value
                        .and_then(|value| value.parse().ok())
                        .unwrap_or(f64::NAN)
                };
                Some(OrderEnd::filled(size(row.executed_qty), size(row.orig_qty)))
            }
            "CANCELED" | "CANCELLED" | "EXPIRED" | "EXPIRED_IN_MATCH" | "REJECTED" => {
                Some(OrderEnd::Cancelled)
            }
            _ => None,
        }
    }
}

fn algo_end(body: &str, target: &CancelTarget) -> Option<OrderEnd> {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Row {
        algo_id: u64,
        algo_status: String,
    }
    let row: Row = serde_json::from_str(body).ok()?;
    if target.native != Some(row.algo_id) {
        return None;
    }
    match row.algo_status.as_str() {
        "CANCELED" | "EXPIRED" | "REJECTED" => Some(OrderEnd::Cancelled),
        // It fired; its own order's row, not this one, would say how much filled.
        "TRIGGERED" | "FINISHED" => Some(OrderEnd::Triggered),
        _ => None,
    }
}
