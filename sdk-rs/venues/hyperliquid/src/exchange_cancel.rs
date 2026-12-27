//! Resting orders Hyperliquid ended by itself (TEAL-1190). `orderUpdates` names the cause in the
//! status; a cancel anyone asked for is plain `canceled`, and a refused placement ends in
//! `Rejected`, which the send itself reports.
//! https://hyperliquid.gitbook.io/hyperliquid-docs/for-developers/api/info-endpoint#query-order-status-by-oid-or-cloid
use safe_cex_engine::exchange_cancel::CancelReason;
use safe_cex_engine::model::OrderType;
use safe_cex_engine::{Cx, ErrorKind, Outcome, VenueError};

use crate::wire::OrderUpdate;
use crate::{Hyperliquid, Pending};

fn reason(status: &str) -> Option<CancelReason> {
    Some(match status {
        "marginCanceled" => CancelReason::Margin,
        "reduceOnlyCanceled" => CancelReason::ReduceOnly,
        "openInterestCapCanceled" => CancelReason::OpenInterestCap,
        "selfTradeCanceled" => CancelReason::SelfTrade,
        "delistedCanceled" => CancelReason::Delisted,
        "liquidatedCanceled" => CancelReason::Liquidated,
        "vaultWithdrawalCanceled" => CancelReason::VaultWithdrawal,
        _ => return None,
    })
}

impl Hyperliquid {
    /// Call before the frame suppresses the order: an order this client cancelled already is.
    pub(crate) fn note_exchange_cancel(
        &self,
        cx: &mut Cx<'_, Pending>,
        update: &OrderUpdate<'_>,
        id: &str,
    ) {
        let (row, status) = (&update.order, update.status.as_ref());
        let Some(reason) = reason(status) else {
            return;
        };
        if self.account.suppressed.contains_key(id) {
            return;
        }
        // Live rows can omit the order type, so an order nothing here knows could be a stop. It
        // also keeps a replayed row silent: the first one already dropped the order. No time
        // check, because nothing calibrates this venue's clock.
        let known = cx.store.order(id).or_else(|| {
            let sent = self.account.records.get(row.cloid.as_deref()?)?;
            Some(&sent.order)
        });
        let Some(mut order) = known
            .filter(|order| {
                // A triggered stop-limit rests like a limit order; only its type still says so.
                order.kind == OrderType::Limit
                    && !row.is_trigger
                    && matches!(row.order_type.as_ref(), "" | "Limit")
            })
            .cloned()
        else {
            return;
        };
        order.id = id.to_owned();
        order.amount = row.orig_sz;
        order.filled = (row.orig_sz - row.sz).max(0.);
        let error = VenueError::new(format!(
            "Hyperliquid cancelled your {} order {id}: {status}",
            order.symbol
        ))
        .kind(ErrorKind::Rejected)
        .outcome(Outcome::Rejected)
        .venue_code(status);
        cx.exchange_cancelled(&order, reason, &error);
    }
}
