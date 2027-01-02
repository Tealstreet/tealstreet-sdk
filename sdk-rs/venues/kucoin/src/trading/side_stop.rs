//! A `closeOrder` stop names no side in one-way mode: fired against a position the other way, it
//! closes that one (TEAL-1543). KuCoin removes such a stop with its position, so only one that was
//! placed after that position had gone is left to be cancelled here.
use super::*;
use safe_cex_engine::log::code;
use safe_cex_engine::{Level, Store};

/// How long a list may be behind a market order that went out just before the stop.
const SETTLE_MS: f64 = 2_000.0;

/// A stop this engine sent as `closeOrder`, known by its client order ID alone: one placed on
/// KuCoin's site never has a record.
struct SideStop {
    client_order_id: String,
    symbol: String,
    side: OrderSide,
    /// The position it closes was listed when it was sent.
    shown: bool,
    /// When it was first seen resting.
    seen: Option<f64>,
}
#[derive(Default)]
pub(crate) struct State(VecDeque<SideStop>);

pub struct Request {
    id: String,
    symbol: String,
    kind: OrderType,
    /// KuCoin knew no such order, so the stop book is asked too.
    fallback: bool,
    /// It came with an entry that never filled.
    unfilled_entry: bool,
}

/// Whether the open position is the one an order of this side closes; None without one.
fn closes_open(store: &Store, symbol: &str, side: OrderSide) -> Option<bool> {
    let closes = if side == OrderSide::Sell {
        PositionSide::Long
    } else {
        PositionSide::Short
    };
    let mut open = store
        .positions()
        .iter()
        .filter(|position| position.symbol == symbol && position.contracts > 0.0);
    open.next().map(|position| position.side == closes)
}

impl Kucoin {
    pub(super) fn side_stop_sent(&mut self, store: &Store, order: &PlaceOrderOpts, client: &str) {
        if store.hedged() {
            return;
        }
        let stops = &mut self.trading.side_stops.0;
        stops.retain(|stop| stop.client_order_id != client);
        stops.push_back(SideStop {
            client_order_id: client.into(),
            symbol: order.symbol.clone(),
            side: order.side,
            shown: closes_open(store, &order.symbol, order.side) == Some(true),
            seen: None,
        });
        // A placement checked before its cancel and never sent leaves a record, so the list is bounded.
        if stops.len() > 64 {
            stops.pop_front();
        }
    }

    /// After every list of positions. Only a current one that was asked for once the stop rested counts.
    pub(crate) fn side_stops_check(&mut self, cx: &mut Cx<'_, Pending>) {
        if self.trading.side_stops.0.is_empty()
            || !self.account.mode_known
            || cx.store.hedged()
            || !whole_stop::is_known(cx.store)
            || self.trading.active
            || self.trading.protective.busy()
        {
            return;
        }
        let Some(asked) = cx.store.positions_requested_at() else {
            return;
        };
        let mut wrong = Vec::new();
        self.trading.side_stops.0.retain_mut(|stop| {
            let Some(order) = cx.store.order_by_client_id(&stop.client_order_id) else {
                return stop.seen.is_none();
            };
            let seen = *stop.seen.get_or_insert(cx.now);
            if asked < seen || !cx.store.positions_complete_for(&stop.symbol) {
                return true;
            }
            match closes_open(cx.store, &stop.symbol, stop.side) {
                Some(true) => return false,
                // A stop sent for a position still to come waits for it.
                None if !stop.shown => return true,
                _ if asked < seen + SETTLE_MS => return true,
                _ => {}
            }
            wrong.push(Request {
                id: order.id.clone(),
                symbol: stop.symbol.clone(),
                kind: order.kind,
                fallback: false,
                unfilled_entry: false,
            });
            false
        });
        for stop in wrong {
            self.side_stop_cancel(cx, stop);
        }
    }

    fn side_stop_cancel(&mut self, cx: &mut Cx<'_, Pending>, stop: Request) {
        let path = cancel(&stop.id, &api_symbol(cx.store, &stop.symbol)).path;
        self.signed(cx, Method::Delete, &path, None, Pending::SideStop(stop));
    }

    /// Cancels the stop or take profit of an entry that never filled.
    pub(super) fn entry_leg_cancel(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        symbol: &str,
        kind: OrderType,
        id: &str,
    ) {
        let stop = Request {
            id: id.into(),
            symbol: symbol.into(),
            kind,
            fallback: false,
            unfilled_entry: true,
        };
        self.side_stop_cancel(cx, stop);
    }

    pub(crate) fn side_stop_response(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        mut asked: Request,
        status: u16,
        body: &str,
    ) {
        let word = if asked.kind == OrderType::TakeProfit {
            "take profit"
        } else {
            "stop loss"
        };
        let symbol = &asked.symbol;
        let message = if crate::success(status, body).is_ok() {
            self.account_order_terminal(cx, &asked.id);
            if asked.unfilled_entry {
                return;
            }
            format!(
                "Your {symbol} {word} was cancelled because the position it was for is no longer open."
            )
        } else if status == 404
            && serde_json::from_str::<Envelope>(body)
                .is_ok_and(|row| matches!(row.code, "404" | "404000"))
        {
            // Gone from both books: it ended on its own, and nothing was cancelled here.
            if !asked.fallback {
                asked.fallback = true;
                let path = format!("/api/v1/stopOrders/{}", encode(&asked.id));
                self.signed(cx, Method::Delete, &path, None, Pending::SideStop(asked));
            }
            return;
        } else if asked.unfilled_entry {
            format!(
                "Your {symbol} order did not go through, but KuCoin didn’t confirm cancelling its \
                 {word}. The {word} may still be open. Check your open orders."
            )
        } else {
            format!(
                "The position your {symbol} {word} was for is no longer open, but KuCoin didn’t \
                 confirm cancelling the {word}. It may still be open. Check your open orders."
            )
        };
        let fields = vec![
            ("symbol", asked.symbol.into()),
            ("orderId", asked.id.into()),
            ("orderType", asked.kind.as_str().into()),
        ];
        let code = if asked.unfilled_entry {
            code::ENTRY_STOP
        } else {
            code::STOP_WITHOUT_POSITION
        };
        cx.event(Level::Warn, code, message, fields);
    }
}
