//! A `closeOrder` stop names no side in one-way mode: fired against a position the other way, it
//! closes that one (TEAL-1543). KuCoin removes such a stop with its position, so only one that was
//! placed after that position had gone is left to be cancelled here.
use super::*;
use safe_cex_engine::log::code;
use safe_cex_engine::{Level, Store};

/// How long a list may be behind a market order that went out just before the stop.
const SETTLE_MS: f64 = 2_000.0;

/// The wait before a cancel is sent again doubles each time, up to 64 s.
const MOST_DOUBLINGS: u32 = 5;

const MOST: usize = 64;

/// A stop this engine sent as `closeOrder`, known by its client order ID alone: one placed on
/// KuCoin's site never has a record.
#[derive(Clone)]
pub(super) struct SideStop {
    client_order_id: String,
    symbol: String,
    side: OrderSide,
    /// The position it closes was open when it was prepared, or has been since.
    shown: bool,
    /// When it was first seen resting, last seen with its position, or last not cancelled.
    seen: Option<f64>,
    /// How many cancels in a row KuCoin did not confirm. The trader hears of the first.
    failures: u32,
}

impl SideStop {
    fn wait_ms(&self) -> f64 {
        let doublings = self.failures.saturating_sub(1).min(MOST_DOUBLINGS);
        SETTLE_MS * f64::from(1u32 << doublings)
    }
}

#[derive(Default)]
pub(crate) struct State(VecDeque<SideStop>);

pub struct Request {
    id: String,
    symbol: String,
    kind: OrderType,
    why: Why,
    /// KuCoin knew no such order, so the stop book is asked too.
    fallback: bool,
}
pub(super) enum Why {
    PositionGone(SideStop),
    /// It came with an entry that never filled. `told`: the trader knows a cancel was not confirmed.
    /// `entry`: its client order ID when a notice says what was cancelled.
    UnfilledEntry {
        told: bool,
        entry: Option<String>,
    },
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
    /// Kept with the step: only a stop that is really sent is remembered.
    pub(super) fn side_stop(
        store: &Store,
        order: &PlaceOrderOpts,
        client: &str,
    ) -> Option<SideStop> {
        (!store.hedged()).then(|| SideStop {
            client_order_id: client.into(),
            symbol: order.symbol.clone(),
            side: order.side,
            shown: closes_open(store, &order.symbol, order.side) == Some(true),
            seen: None,
            failures: 0,
        })
    }

    pub(super) fn side_stop_sent(&mut self, stop: Option<&SideStop>) {
        let Some(stop) = stop else { return };
        let stops = &mut self.trading.side_stops.0;
        stops.retain(|old| old.client_order_id != stop.client_order_id);
        // One that KuCoin refused is never listed, so those go first.
        if stops.len() >= MOST {
            let unseen = stops.iter().position(|old| old.seen.is_none());
            stops.remove(unseen.unwrap_or(0));
        }
        stops.push_back(stop.clone());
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
            let listed = cx.store.order_by_client_id(&stop.client_order_id);
            let Some(order) = listed.filter(|order| {
                order.close == Some(true)
                    && matches!(order.kind, OrderType::StopLoss | OrderType::TakeProfit)
            }) else {
                return stop.seen.is_none();
            };
            let seen = *stop.seen.get_or_insert(cx.now);
            if asked < seen || !cx.store.positions_complete_for(&stop.symbol) {
                return true;
            }
            match closes_open(cx.store, &stop.symbol, stop.side) {
                // KuCoin may still list a position that has just closed, so the stop stays watched.
                Some(true) => {
                    stop.shown = true;
                    stop.seen = Some(cx.now);
                    stop.failures = 0;
                    return true;
                }
                // A stop sent for a position still to come waits for it.
                None if !stop.shown => return true,
                _ if asked < seen + stop.wait_ms() => return true,
                _ => {}
            }
            wrong.push(Request {
                id: order.id.clone(),
                symbol: stop.symbol.clone(),
                kind: order.kind,
                why: Why::PositionGone(stop.clone()),
                fallback: false,
            });
            false
        });
        for request in wrong {
            self.side_stop_cancel(cx, request);
        }
    }

    fn side_stop_cancel(&mut self, cx: &mut Cx<'_, Pending>, request: Request) {
        let path = cancel(&request.id, &api_symbol(cx.store, &request.symbol)).path;
        self.signed(cx, Method::Delete, &path, None, Pending::SideStop(request));
    }

    /// Cancels the stop or take profit of an entry that never filled.
    pub(super) fn entry_leg_cancel(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        symbol: &str,
        kind: OrderType,
        id: &str,
        why: Why,
    ) {
        let request = Request {
            id: id.into(),
            symbol: symbol.into(),
            kind,
            why,
            fallback: false,
        };
        self.side_stop_cancel(cx, request);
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
            if let Why::UnfilledEntry { entry, .. } = &asked.why {
                self.entry_leg_answered(cx, entry.as_deref(), Some(asked.kind));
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
            } else if let Why::UnfilledEntry { entry, .. } = &asked.why {
                self.entry_leg_answered(cx, entry.as_deref(), None);
            }
            return;
        } else {
            // A cancel by order ID can be repeated: the next list that still shows the stop decides.
            match &asked.why {
                Why::UnfilledEntry { told, entry } => {
                    self.entry_leg_left(&asked.id, cx.now);
                    self.entry_leg_answered(cx, entry.as_deref(), None);
                    if *told {
                        return;
                    }
                    format!(
                        "Your {symbol} order did not go through, but KuCoin didn’t confirm \
                         cancelling its {word}. The {word} may still be open. Check your open orders."
                    )
                }
                Why::PositionGone(stop) => {
                    let mut stop = stop.clone();
                    stop.seen = Some(cx.now);
                    stop.failures += 1;
                    self.side_stop_sent(Some(&stop));
                    if stop.failures > 1 {
                        return;
                    }
                    format!(
                        "The position your {symbol} {word} was for is no longer open, but KuCoin \
                         didn’t confirm cancelling the {word}. It may still be open and could close \
                         a position you open in the other direction. Check your open orders."
                    )
                }
            }
        };
        let fields = vec![
            ("symbol", asked.symbol.into()),
            ("orderId", asked.id.into()),
            ("orderType", asked.kind.as_str().into()),
        ];
        let code = match asked.why {
            Why::UnfilledEntry { .. } => code::ENTRY_STOP,
            Why::PositionGone(_) => code::STOP_WITHOUT_POSITION,
        };
        cx.event(Level::Warn, code, message, fields);
    }
}
