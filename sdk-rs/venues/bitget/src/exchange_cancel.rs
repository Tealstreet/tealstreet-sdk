//! Orders Bitget ended by itself (TEAL-1190). The order channel's `cancelReason` tells them from
//! cancels anyone asked for. Bitget publishes no complete list; the unified account's values were
//! read live 2026-12-24: a crossing post-only is `post_only_fill_cancel` (Classic says
//! `post_only_cancel`), an unmatched IOC `ioc_not_full_cancel`, a FOK `fok_not_full_cancel`, and
//! every requested cancel, from here or elsewhere, `normal_cancel`.
use safe_cex_engine::exchange_cancel::{CancelReason, is_fresh};
use safe_cex_engine::model::{Order, OrderStatus, OrderType};
use safe_cex_engine::{Cx, ErrorKind, Outcome, VenueError};

use crate::wire::OrderRow;
use crate::{BitgetFutures, Pending};

pub(crate) fn post_only(reason: &str) -> bool {
    matches!(reason, "post_only_cancel" | "post_only_fill_cancel")
}

/// A cancel somebody asked for, an edit, or an IOC or FOK ending as its own terms say.
fn asked_for(reason: &str) -> bool {
    matches!(reason, "" | "normal_cancel" | "cancel")
        || reason.starts_with("ioc_")
        || reason.starts_with("fok_")
        || reason.contains("modify")
}

impl BitgetFutures {
    /// `order` is the row's own order, read before this frame marks it terminal: an order this
    /// client cancelled is already in `terminal`.
    pub(crate) fn note_exchange_cancel(
        &self,
        cx: &mut Cx<'_, Pending>,
        raw: &OrderRow<'_>,
        order: &Order,
    ) {
        let reason = raw.cancel_reason.as_ref();
        if order.status != OrderStatus::Canceled
            || asked_for(reason)
            || self.order_terminal_now(&order.id, cx.now)
            || !is_fresh(cx.now, order.last_update)
        {
            return;
        }
        if post_only(reason) {
            let error = VenueError::post_only_refused("Bitget post-only order cancelled", reason)
                .venue_code(reason);
            cx.exchange_cancelled(order, CancelReason::PostOnly, &error);
            return;
        }
        // A stop, a target or a reduce-only order ends with its position or its partner.
        if order.reduce_only || !matches!(order.kind, OrderType::Limit | OrderType::Market) {
            return;
        }
        let error = VenueError::new(format!(
            "Bitget cancelled your {} order {}: {reason}",
            order.symbol, order.id
        ))
        .kind(ErrorKind::Rejected)
        .outcome(Outcome::Rejected)
        .venue_code(reason);
        cx.exchange_cancelled(order, CancelReason::Other, &error);
    }
}
