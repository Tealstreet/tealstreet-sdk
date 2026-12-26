//! Orders Bitunix ended by itself (TEAL-1190). Its `order` channel gives no reason, so the only
//! cases told are its own `SYSTEM_CANCELED` and a post-only order closed as it was created.
use safe_cex_engine::exchange_cancel::CancelReason;
use safe_cex_engine::model::{OrderStatus, OrderType, TimeInForce};
use safe_cex_engine::{Cx, ErrorKind, Outcome, VenueError};

use crate::wire::{OrderRow, time_ms};
use crate::{BitunixFutures, Pending};

/// A crossing post-only order closed 0.3 ms after its CREATE (live 2026-12-24); a cancel from
/// anyone needs the created order's id first, so a round trip.
const AT_ONCE_MS: f64 = 10.;

impl BitunixFutures {
    /// Call before the CLOSE is applied: the stored order still holds its last venue time, and an
    /// order this client cancelled is already in `terminal`.
    pub(crate) fn note_exchange_cancel(&self, cx: &mut Cx<'_, Pending>, row: &OrderRow<'_>) {
        let id = row.order_id.as_ref();
        let status = row.order_status.as_ref();
        let at = time_ms(&row.mtime);
        if row.event != "CLOSE"
            || !matches!(status, "CANCELED" | "SYSTEM_CANCELED")
            || self.account.terminal.contains_key(id)
        {
            return;
        }
        // A reduce-only order ends with its position, so only the others are told. An order still
        // open here also rules out a replayed row; no time check, because nothing calibrates this
        // venue's clock.
        let Some(mut order) = cx
            .store
            .order(id)
            .filter(|order| {
                order.status == OrderStatus::Open
                    && order.kind == OrderType::Limit
                    && !order.reduce_only
            })
            .cloned()
        else {
            return;
        };
        if let Some(filled) = row.deal_amount {
            order.filled = order.filled.max(filled.0);
        }
        let post_only = order.time_in_force == Some(TimeInForce::PostOnly);
        let at_once = (0. ..=AT_ONCE_MS).contains(&(at - order.last_update));
        if post_only && at_once && order.filled == 0. {
            let error = VenueError::post_only_refused(
                "Bitunix closed your post-only order at once. It probably would have filled \
                 immediately.",
                status,
            );
            cx.exchange_cancelled(&order, CancelReason::PostOnlyInferred, &error);
        } else if status == "SYSTEM_CANCELED"
            && !matches!(
                order.time_in_force,
                Some(TimeInForce::ImmediateOrCancel | TimeInForce::FillOrKill)
            )
        {
            let error = VenueError::new(format!(
                "Bitunix cancelled your {} order {id}: {status}",
                order.symbol
            ))
            .kind(ErrorKind::Rejected)
            .outcome(Outcome::Rejected)
            .venue_code(status);
            cx.exchange_cancelled(&order, CancelReason::Other, &error);
        }
    }
}
