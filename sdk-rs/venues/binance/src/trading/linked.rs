//! Spot orders Binance linked in an order list (OCO, OTO, OTOCO, OPO, OPOCO): cancelling one
//! cancels the whole list, so nothing here ends an order the trader did not name unsaid.
use super::*;
use crate::account::OrderList;
use safe_cex_engine::error::CANCEL_LINKED;
use safe_cex_engine::model::Market;

/// The most that reading an order's list may add to an edit, or to a cancel's answer.
pub(super) const LIST_READ_MS: u32 = 2_000;

const UNCHECKED_AMEND: &str = "This order was not changed. Binance didn’t say whether it is linked to another order, and moving a linked order would cancel both. Try again shortly";
const UNNAMED_PARTNER: &str = "The order you cancelled was linked to another order on Binance, and that one may have been cancelled too. Check your open orders";

/// An open order as a text names it.
fn described(order: &Order) -> String {
    let name = match order.kind {
        OrderType::StopLoss => "stop loss",
        OrderType::TakeProfit => "take profit",
        OrderType::Limit => "limit order",
        _ => "order",
    };
    if order.price > 0.0 {
        format!("{name} at {}", number(order.price))
    } else {
        name.to_owned()
    }
}

/// What had filled of `named`, when `partner` is the stop loss that waits for it: that part has
/// no stop once both are cancelled.
fn filled_without_stop(store: &Store, named: &str, partner: &Order) -> Option<String> {
    let entry = store.last_known_order(named)?;
    let waits = partner.kind == OrderType::StopLoss && partner.side != entry.side;
    let base = |market: &Market| market.base.clone();
    (waits && entry.filled > 0.0).then(|| {
        let coin = store.market(&entry.symbol).map_or_else(String::new, base);
        format!("{} {coin}", number(entry.filled))
    })
}

fn open(order: &Order) -> bool {
    !matches!(order.status, OrderStatus::Closed | OrderStatus::Canceled)
}

/// An order that may have ended with the cancelled one.
#[derive(Clone)]
pub(super) struct Partner {
    id: String,
    name: String,
    /// See `filled_without_stop`.
    filled: Option<String>,
}

/// The order a list's cancel report is for, by its ID before the cancel.
fn reported_id(ack: &CancelAck) -> Option<&str> {
    ack.orig_client_order_id
        .as_deref()
        .or(ack.client_order_id.as_deref())
}

impl BinanceFutures {
    /// `None`: not known. We never place a list, so an order of ours is in none.
    fn order_list(&self, id: &str) -> Option<OrderList> {
        (self.account.lists.get(id).copied())
            .or_else(|| id.starts_with(BROKER_PREFIX).then_some(OrderList::Outside))
    }

    pub(super) fn is_linked(&self, id: &str) -> bool {
        self.is_spot()
            && matches!(
                self.order_list(id),
                Some(OrderList::In(_) | OrderList::Unnumbered)
            )
    }

    pub(crate) fn list_family(&self, order: &Order) -> Option<String> {
        match self.order_list(&order.id).filter(|_| self.is_spot())? {
            // No client ID can hold a space, so no order's own ID reads as a list.
            OrderList::In(list) => Some(format!("list {list}")),
            _ => None,
        }
    }

    fn cancel_is_under_way(&self, id: &str) -> bool {
        let names = |job: &Job| {
            (job.report.as_ref()).is_some_and(|report| report.cancels.iter().any(|own| own == id))
        };
        self.trading.jobs.values().any(names)
    }

    /// Why a cancel that names one linked order but not its open partner is not sent. The
    /// trader's "cancel anyway" is: its answer then names the partner that ended.
    pub(super) fn partner_kept(&self, store: &Store, command: &Command) -> Option<String> {
        let named: Vec<&str> = match command {
            Command::CancelOrders { ids, .. } => ids.iter().map(String::as_str).collect(),
            Command::CancelOrdersWithSymbols { orders, .. } => {
                orders.iter().map(|order| order.id.as_str()).collect()
            }
            _ => return None,
        };
        if !self.is_spot() {
            return None;
        }
        let mut told = HashSet::new();
        let kept: Vec<_> = (named.iter())
            .filter_map(|id| {
                let Some(OrderList::In(list)) = self.order_list(id) else {
                    return None;
                };
                if !told.insert(list) {
                    return None;
                }
                let partners: Vec<&Order> = (store.orders().iter())
                    .filter(|order| {
                        open(order)
                            && !named.contains(&order.id.as_str())
                            && self.order_list(&order.id) == Some(OrderList::In(list))
                            && !self.cancel_is_under_way(&order.id)
                    })
                    .collect();
                let filled =
                    (partners.iter()).find_map(|order| filled_without_stop(store, id, order));
                (!partners.is_empty()).then_some((partners, filled))
            })
            .collect();
        let (first, _) = kept.first()?;
        let (these, them) = if kept.len() > 1 {
            (
                "These orders were not cancelled. Binance linked them",
                "them",
            )
        } else if first.len() > 1 {
            ("This order was not cancelled. Binance linked it", "them")
        } else {
            ("This order was not cancelled. Binance linked it", "both")
        };
        let all = if them == "both" {
            "both"
        } else {
            "all of them"
        };
        let partners: Vec<_> = (kept.iter())
            .flat_map(|(partners, _)| partners.iter().map(|order| described(order)))
            .collect();
        let filled: String = (kept.iter())
            .filter_map(|(_, filled)| filled.as_ref())
            .map(|filled| format!(" {filled} has filled and would have no stop loss."))
            .collect();
        Some(format!(
            "{these} to your {}, {CANCEL_LINKED} {all}.{filled} To cancel {them}, cancel them together or use Cancel all, which cancels every order on this coin",
            partners.join(" and your ")
        ))
    }

    /// The read an edit needs first when nothing says whether its order is linked.
    pub(super) fn list_check(&self, order: &Order) -> Option<Planned> {
        if !self.is_spot() || self.order_list(&order.id).is_some() {
            return None;
        }
        Some(Planned {
            receipts: Vec::new(),
            method: Method::Get,
            path: self.paths.order,
            query: Query::new()
                .str("symbol", &order.symbol)
                .str("origClientOrderId", &order.id),
            call: Call::ListCheck(self.cancel_target(order)),
            roles: Vec::new(),
        })
    }

    pub(super) fn list_check_readback(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        command: CommandId,
        target: &CancelTarget,
        response: Result<Response<'_>, &str>,
    ) {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Row {
            symbol: String,
            order_id: u64,
            client_order_id: String,
            order_list_id: i64,
        }
        let list = response
            .ok()
            .filter(|r| (200..300).contains(&r.status) && venue_error(r).is_none())
            .and_then(|r| serde_json::from_str::<Row>(r.body).ok())
            .filter(|row| {
                row.symbol == target.symbol
                    && row.client_order_id == target.id
                    && target.native.is_none_or(|native| native == row.order_id)
            })
            .map(|row| OrderList::of(Some(row.order_list_id)));
        if let Some(list) = list {
            self.account.lists.insert(target.id.clone(), list);
        }
        let refusal = match list {
            Some(OrderList::Outside) => None,
            Some(_) => Some(not_sent(LINKED_AMEND).kind(ErrorKind::Unsupported)),
            None => Some(not_sent(UNCHECKED_AMEND)),
        };
        if let Some(job) = self.trading.jobs.get_mut(&command)
            && let Some(refusal) = refusal
        {
            job.stop = true;
            job.planning_error = Some(refusal);
        }
        self.read_done(cx, command);
    }

    fn read_done(&mut self, cx: &mut Cx<'_, Pending>, command: CommandId) {
        let Some(job) = self.trading.jobs.get_mut(&command) else {
            return;
        };
        job.outstanding = job.outstanding.saturating_sub(1);
        if job.outstanding == 0 {
            self.advance(cx, command);
        }
    }

    /// The named order's own row of a cancel's answer. Binance may answer with that order, or
    /// with the whole list it ended.
    pub(super) fn spot_cancel_answer(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        command: CommandId,
        target: &CancelTarget,
        body: &str,
    ) -> Option<CancelAck> {
        match serde_json::from_str::<SpotCancelReply>(body).ok()? {
            SpotCancelReply::Order(ack) => {
                if self.valid_cancel_ack(target, &ack)
                    && let OrderList::In(list) = OrderList::of(ack.order_list_id)
                {
                    self.ask_who_else_ended(cx.store, command, target, list);
                }
                Some(ack)
            }
            SpotCancelReply::List(list) => {
                let (own, others): (Vec<_>, Vec<_>) = list_reports(list, &target.symbol)
                    .ok()?
                    .into_iter()
                    .partition(|ack| self.valid_cancel_ack(target, ack));
                let own = own.into_iter().next()?;
                let mut ended = Vec::new();
                let ended_with_it =
                    |ack: &&CancelAck| ack.status != "FILLED" && canceled_status(&ack.status);
                for ack in others.iter().filter(ended_with_it) {
                    let Some(id) = reported_id(ack) else {
                        continue;
                    };
                    let row = cx.store.order(id).cloned();
                    if let Some(row) = &row {
                        let partner = self.cancel_target(row);
                        if self.valid_cancel_ack(&partner, ack) {
                            self.apply_cancel_ack(cx, &partner, ack);
                        }
                    }
                    if !self.cancel_is_under_way(id) {
                        ended.push((
                            row.as_ref().map_or("other order".to_owned(), described),
                            (row.as_ref())
                                .and_then(|row| filled_without_stop(cx.store, &target.id, row)),
                        ));
                    }
                }
                self.tell_partners_ended(cx, &target.symbol, &ended);
                Some(own)
            }
        }
    }

    /// A single order's answer names its list, not the orders that ended with it.
    fn ask_who_else_ended(
        &mut self,
        store: &Store,
        command: CommandId,
        target: &CancelTarget,
        list: i64,
    ) {
        let candidates: Vec<Partner> = (store.orders().iter())
            .filter(|order| {
                order.symbol == target.symbol
                    && order.id != target.id
                    && open(order)
                    && self.order_list(&order.id) != Some(OrderList::Outside)
                    && !self.cancel_is_under_way(&order.id)
            })
            .map(|order| Partner {
                id: order.id.clone(),
                name: described(order),
                filled: filled_without_stop(store, &target.id, order),
            })
            .collect();
        if candidates.is_empty() {
            return;
        }
        if let Some(job) = self.trading.jobs.get_mut(&command)
            && job.amendment.is_none()
        {
            job.steps.push_back(vec![Planned {
                receipts: Vec::new(),
                method: Method::Get,
                path: "/api/v3/orderList",
                query: Query::new().str("orderListId", &list.to_string()),
                call: Call::ListMembers {
                    symbol: target.symbol.clone(),
                    candidates,
                },
                roles: Vec::new(),
            }]);
        }
    }

    /// The cancel itself is settled: whatever this answers, only the notice depends on it.
    pub(super) fn list_members_readback(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        command: CommandId,
        symbol: &str,
        candidates: &[Partner],
        response: Result<Response<'_>, &str>,
    ) {
        #[derive(Deserialize)]
        struct List {
            orders: Vec<CancelListMember>,
        }
        let list = response
            .ok()
            .filter(|r| (200..300).contains(&r.status) && venue_error(r).is_none())
            .and_then(|r| serde_json::from_str::<List>(r.body).ok());
        match list {
            Some(list) => {
                let ended: Vec<_> = (candidates.iter())
                    .filter(|partner| {
                        let own = |member: &CancelListMember| {
                            member.symbol == symbol && member.client_order_id == partner.id
                        };
                        list.orders.iter().any(own)
                    })
                    .map(|partner| (partner.name.clone(), partner.filled.clone()))
                    .collect();
                self.tell_partners_ended(cx, symbol, &ended);
            }
            None => cx.notice(Level::Warn, code::ORDER_PARTIALLY_FILLED, UNNAMED_PARTNER),
        }
        self.read_done(cx, command);
    }

    fn tell_partners_ended(
        &self,
        cx: &mut Cx<'_, Pending>,
        symbol: &str,
        ended: &[(String, Option<String>)],
    ) {
        if ended.is_empty() {
            return;
        }
        let names: Vec<&str> = ended.iter().map(|(name, _)| name.as_str()).collect();
        let filled = (ended.iter().find_map(|(_, filled)| filled.as_ref()))
            .map_or_else(String::new, |filled| {
                format!(". {filled} had filled and has no stop loss now")
            });
        // The code every host shows as a warning when the venue ended more than was asked.
        cx.notice(
            Level::Warn,
            code::ORDER_PARTIALLY_FILLED,
            format!(
                "Binance also cancelled your {symbol} {}: it was linked to the order you cancelled{filled}",
                names.join(" and your ")
            ),
        );
    }
}
