//! Resting orders Hyperliquid ended by itself (TEAL-1190). `orderUpdates` names the cause in the
//! status; a cancel anyone asked for is plain `canceled`, and a refused placement ends in
//! `Rejected`, which the send itself reports.
//! https://hyperliquid.gitbook.io/hyperliquid-docs/for-developers/api/info-endpoint#query-order-status-by-oid-or-cloid
use safe_cex_engine::exchange_cancel::CancelReason;
use safe_cex_engine::model::OrderType;
use safe_cex_engine::{Cx, ErrorKind, Outcome, VenueError};

use crate::wire::{OrderRow, OrderUpdate};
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
    /// Call for every live row before it is stored: a later row can omit the type, and a read
    /// after the trigger stores the order as a limit.
    pub(crate) fn remember_stop(&mut self, cx: &Cx<'_, Pending>, row: &OrderRow<'_>, id: &str) {
        let typed = !matches!(row.order_type.as_ref(), "" | "Limit" | "Market");
        let known = cx
            .store
            .order(id)
            .is_some_and(|order| !matches!(order.kind, OrderType::Limit | OrderType::Market));
        if typed || known || row.is_trigger || row.trigger_px.is_some_and(|px| px > 0.) {
            self.account.stops.insert(id.to_owned());
        }
    }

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
        // Unknown here is silent: it could be a stop, or a replay of an order already dropped.
        // An untyped `open` row alone counts as a limit, as a triggered stop says `triggered`.
        // No time check, because nothing calibrates this venue's clock.
        let known = cx.store.order(id).or_else(|| {
            let sent = self.account.records.get(row.cloid.as_deref()?)?;
            Some(&sent.order)
        });
        let Some(mut order) = known
            .filter(|order| order.kind == OrderType::Limit && !self.account.stops.contains(id))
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
