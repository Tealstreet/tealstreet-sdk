//! One notice for each order the exchange ended by itself (TEAL-1190).
//!
//! It is `order.rejected` with the order's own facts beside the error's fields, so a host or app
//! that does not know them still shows the message, and one that does builds its own text.
use std::collections::VecDeque;

use crate::Cx;
use crate::engine::CoreCx;
use crate::error::{ErrorCause, VenueError};
use crate::log::{Level, LogEvent, Value, code};
use crate::model::{Order, OrderIdentityReceipt};
use crate::{Command, CommandId};

/// The field that marks an `order.rejected` event as an exchange cancel; its value is
/// [`CancelReason::as_str`].
pub const EXCHANGE_CANCEL: &str = "exchangeCancel";

/// Orders remembered so a repeated terminal row raises no second notice.
const REPORTED: usize = 64;
/// A terminal row older than this is history a feed replayed, not something that just happened.
const FRESH_MS: f64 = 60_000.;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CancelReason {
    PostOnly,
    /// The venue gave no reason; a post-only order closed unfilled as it was created.
    PostOnlyInferred,
    Margin,
    ReduceOnly,
    OpenInterestCap,
    SelfTrade,
    Delisted,
    Liquidated,
    VaultWithdrawal,
    /// A closing order the venue dropped whole because the position was smaller.
    LargerThanPosition,
    /// Any other reason: apps show the venue's own text.
    Other,
}

impl CancelReason {
    /// The reason a venue's classified error already proves.
    pub fn of(error: &VenueError) -> Self {
        match error.cause_code {
            Some(ErrorCause::PostOnlyWouldTake) => Self::PostOnly,
            Some(ErrorCause::ReduceOnlyNoPosition) => Self::ReduceOnly,
            _ => Self::Other,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::PostOnly => "postOnly",
            Self::PostOnlyInferred => "postOnlyInferred",
            Self::Margin => "margin",
            Self::ReduceOnly => "reduceOnly",
            Self::OpenInterestCap => "openInterestCap",
            Self::SelfTrade => "selfTrade",
            Self::Delisted => "delisted",
            Self::Liquidated => "liquidated",
            Self::VaultWithdrawal => "vaultWithdrawal",
            Self::LargerThanPosition => "largerThanPosition",
            Self::Other => "other",
        }
    }
}

/// Orders already reported, oldest first.
#[derive(Default)]
pub(crate) struct Reported(VecDeque<String>);

impl Reported {
    fn first(&mut self, order: &Order) -> bool {
        let key = format!("{}\n{}", order.symbol, order.id);
        if self.0.contains(&key) {
            return false;
        }
        if self.0.len() == REPORTED {
            self.0.pop_front();
        }
        self.0.push_back(key);
        true
    }
}

impl<P> Cx<'_, P> {
    /// Whether a terminal row's venue time is recent enough to tell the user about. Only for a
    /// venue that calibrates the protocol clock: without that, a wrong computer clock decides.
    pub fn is_fresh(&self, venue_at: f64) -> bool {
        self.protocol_now() - venue_at <= FRESH_MS
    }

    /// Tells the user the exchange ended `order` by itself, once per order. `error` is what the
    /// venue said; its message is the text older apps show. The caller has already ruled out a
    /// cancel anyone asked for, and passes the venue's own order, never a derived leg.
    #[inline]
    pub fn exchange_cancelled(&mut self, order: &Order, reason: CancelReason, error: &VenueError) {
        self.core()
            .exchange_cancelled(order, reason, error, Vec::new())
    }

    /// [`Self::exchange_cancelled`] for a row that may not map to an order (an unknown market):
    /// then only the error is told, as a plain `order.rejected`.
    pub fn exchange_cancelled_row(&mut self, order: Option<&Order>, error: &VenueError) {
        match order {
            Some(order) => self.exchange_cancelled(order, CancelReason::of(error), error),
            None => self.notice_error(Level::Error, code::ORDER_REJECTED, error),
        }
    }
}

impl CoreCx<'_> {
    /// `mark` is [`crate::refused_trigger::mark`]'s, or empty.
    #[inline(never)]
    pub(crate) fn exchange_cancelled(
        &mut self,
        order: &Order,
        reason: CancelReason,
        error: &VenueError,
        mark: Vec<(&'static str, Value)>,
    ) {
        if !self.exchange_cancels().first(order) {
            return;
        }
        let mut fields: Vec<(&'static str, Value)> = vec![
            (EXCHANGE_CANCEL, Value::StaticStr(reason.as_str())),
            ("orderId", order.id.as_str().into()),
            ("symbol", order.symbol.as_str().into()),
            ("side", crate::refused_trigger::side_word(order.side)),
            ("orderType", Value::StaticStr(order.kind.as_str())),
        ];
        fields.extend(mark);
        if let Some(id) = &order.client_order_id {
            fields.push(("clientOrderId", id.as_str().into()));
        }
        for (name, value) in [
            // A market order has none.
            (
                "price",
                if order.price > 0. {
                    order.price
                } else {
                    f64::NAN
                },
            ),
            ("amount", order.amount),
            // Only when some of it filled: a host waiting on a placement takes its presence for a fill.
            (
                "filled",
                if order.filled > 0. {
                    order.filled
                } else {
                    f64::NAN
                },
            ),
            // In the unit of the two above; a venue row's own `remaining` can be in another.
            ("remaining", (order.amount - order.filled).max(0.)),
        ] {
            if value.is_finite() {
                fields.push((name, value.into()));
            }
        }
        self.notice_error_with(Level::Error, code::ORDER_REJECTED, error, fields);
    }
}

/// Orders a running algo placed and watches itself, whose exchange cancels are its business: a
/// chase re-prices after every post-only bounce. Hosts keep one per account.
#[derive(Default, Debug)]
pub struct ManagedOrders {
    /// Commands in flight, by the client that sent them and its own id.
    commands: Vec<(u64, CommandId)>,
    /// Native and client order ids, oldest first.
    ids: VecDeque<String>,
}

const MANAGED_COMMANDS: usize = 256;
const MANAGED_IDS: usize = 1024;

impl ManagedOrders {
    /// Called before the command is handed to the engine.
    pub fn manage(&mut self, client: u64, command: &Command) {
        if let Command::PlaceOrders { command, .. }
        | Command::AmendOrder { command, .. }
        | Command::AmendOrderWithSymbol { command, .. } = command
        {
            // A command that never settled (its client left) makes room for a newer one.
            if self.commands.len() == MANAGED_COMMANDS {
                self.commands.remove(0);
            }
            self.commands.push((client, *command));
        }
    }

    /// The ids a write carries, known before it is sent, so before any cancel of it.
    pub fn progress(&mut self, client: u64, command: CommandId, receipts: &[OrderIdentityReceipt]) {
        if self.commands.contains(&(client, command)) {
            for receipt in receipts {
                self.remember(receipt.identity.clone());
            }
        }
    }

    /// The command settled; `ids` are the orders its result named.
    pub fn settled(&mut self, client: u64, command: CommandId, ids: impl FnOnce() -> Vec<String>) {
        if let Some(at) = self.commands.iter().position(|c| *c == (client, command)) {
            self.commands.remove(at);
            for id in ids() {
                self.remember(id);
            }
        }
    }

    fn remember(&mut self, id: String) {
        if id.is_empty() || self.ids.contains(&id) {
            return;
        }
        if self.ids.len() == MANAGED_IDS {
            self.ids.pop_front();
        }
        self.ids.push_back(id);
    }

    /// Lowers an exchange cancel of a managed order to `Info`: logged, never shown. A stop is
    /// never lowered: losing protection is the user's business whoever placed it.
    pub fn quiet(&self, event: &mut LogEvent) {
        let field = |name: &str| {
            event
                .fields
                .iter()
                .find(|(key, _)| *key == name)
                .and_then(|(_, value)| value.as_str())
        };
        let managed = field(EXCHANGE_CANCEL).is_some()
            && matches!(field("orderType"), Some("limit" | "market"))
            && [field("orderId"), field("clientOrderId")]
                .into_iter()
                .flatten()
                .any(|id| self.ids.iter().any(|known| known == id));
        if managed {
            event.level = Level::Info;
        }
    }
}

/// The ids in a placement or amend completion's result: a JSON array of strings, one string, or
/// Hyperliquid's replacement (`orderIds`, `clientOrderId`). Any other shape names none.
pub fn result_ids(result: &str) -> Vec<String> {
    let (mut ids, client) = named_in(result);
    ids.extend(client);
    ids
}

/// `result_ids` without the caller's own ID: what the venue calls the orders now.
#[cfg(feature = "cancel-split")]
pub(crate) fn venue_ids(result: &str) -> Vec<String> {
    named_in(result).0
}

fn named_in(result: &str) -> (Vec<String>, Option<String>) {
    #[derive(serde::Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Replacement {
        order_ids: Vec<String>,
        client_order_id: String,
    }
    serde_json::from_str::<Vec<String>>(result)
        .or_else(|_| serde_json::from_str::<String>(result).map(|id| vec![id]))
        .map(|ids| (ids, None))
        .or_else(|_| {
            serde_json::from_str::<Replacement>(result)
                .map(|own| (own.order_ids, Some(own.client_order_id)))
        })
        .unwrap_or_default()
}

#[cfg(test)]
#[path = "exchange_cancel_tests.rs"]
mod tests;
