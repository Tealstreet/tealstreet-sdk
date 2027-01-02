//! A COSIGNED page's removal (`dispose` with `signStop`): which of the algos' own orders the
//! stop left uncancelled, and the page that is told.
use super::*;
use safe_cex_engine::model::{OrderSide, OrderType};
use safe_cex_engine::write_plan::ElementResult;

#[derive(Clone, Debug, PartialEq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct LeftOrder {
    pub symbol: String,
    pub side: OrderSide,
    /// None for a placement whose outcome never came back.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub order_id: Option<String>,
}

/// The page that removed the account. It hears exactly one `account:stopped`, so it knows when
/// to erase its signer; dropped unanswered, the stop's end is unknown.
pub(crate) struct LeavingPage {
    pub(super) socket: u64,
    pub(super) outbox: safe_cex_remote_signer::Outbox,
    name: String,
    told: bool,
}

impl LeavingPage {
    pub(crate) fn new(socket: u64, name: String, outbox: safe_cex_remote_signer::Outbox) -> Self {
        Self {
            socket,
            outbox,
            name,
            told: false,
        }
    }

    /// Another tab or device holds the account: its algos keep running.
    pub(crate) fn still_held(mut self) {
        self.tell("held", Vec::new());
    }

    pub(crate) fn stopped(mut self, open: Vec<LeftOrder>) {
        self.tell("stopped", open);
    }

    fn tell(&mut self, outcome: &str, open: Vec<LeftOrder>) {
        self.told = true;
        let data = serde_json::json!({"outcome": outcome, "open": open});
        (self.outbox)(crate::envelope::msg(&self.name, "account:stopped", data));
    }
}

impl Drop for LeavingPage {
    fn drop(&mut self) {
        if !self.told {
            self.tell("unknown", Vec::new());
        }
    }
}

/// The port chases and TWAPs trade through. They cancel only orders they placed, so their cancels
/// are the only work a released page still signs. EXEC keeps the plain [`Port`]: its cancels can
/// name orders the user placed.
pub(super) struct OwnOrdersPort(pub(super) Rc<Port>);

impl AccountPort for OwnOrdersPort {
    fn store(&self) -> Ref<'_, AlgoStore> {
        self.0.store()
    }
    fn subscribe(&self) -> mpsc::UnboundedReceiver<Change> {
        self.0.subscribe()
    }
    fn next_command_id(&self) -> CommandId {
        self.0.next_command_id()
    }
    fn command(&self, command: Command) -> CommandFuture {
        let (answer, audit) = self.hand_off(command, None);
        audited(answer, audit)
    }
    fn fences_commands(&self) -> bool {
        self.0.fences_commands()
    }
    fn command_with_authority(
        &self,
        command: Command,
        authority: safe_cex_engine::CommandAuthority,
    ) -> CommandFuture {
        self.0.command_with_authority(command, authority)
    }
    fn cancel_own_orders(
        &self,
        command: Command,
        _: Option<&str>,
        sent: Option<safe_cex_algos::Sent>,
    ) -> CommandFuture {
        let (answer, audit) = self.hand_off(command, telling(sent, None));
        audited(answer, audit)
    }
    fn place(&self, command: Command) -> CommandFuture {
        let legs = Legs::of(&command);
        let (answer, audit) = self.hand_off(command, None);
        audited(self.0.once_decided(answer, legs), audit)
    }
    fn capabilities(&self) -> safe_cex_engine::Capabilities {
        self.0.capabilities()
    }
    fn emit(&self, op: &str, data: String) {
        self.0.emit(op, data);
    }
}

impl OwnOrdersPort {
    fn hand_off(
        &self,
        command: Command,
        fence: Option<safe_cex_native::CommandFence>,
    ) -> (CommandFuture, Option<AuditLine>) {
        if matches!(command, Command::PlaceOrders { .. }) {
            self.0.own_orders.drop_settled(&self.0.store());
        }
        let settle = self.0.own_orders.watch(&command);
        let authority = self.stop_cancel_authority(&command);
        let extra = serde_json::Map::new();
        let (sent, audit) = self
            .0
            .hand_off(command, false, authority, fence, ALGO_ORIGIN, extra);
        let answer: CommandFuture = Box::pin(async move {
            let result = sent.await;
            settle.settled(&result);
            result
        });
        (answer, audit)
    }
    fn stop_cancel_authority(
        &self,
        command: &Command,
    ) -> Option<safe_cex_engine::CommandAuthority> {
        (cancels_by_id(command) && self.0.page_signs && self.0.handle.fences_command_writes()).then(
            || {
                Arc::new(|| {
                    Some(Box::new(safe_cex_remote_signer::StopCancel)
                        as safe_cex_engine::AuthorityGuard)
                }) as safe_cex_engine::CommandAuthority
            },
        )
    }
}

/// Never an account- or symbol-wide cancel, which would reach orders the user placed.
fn cancels_by_id(command: &Command) -> bool {
    matches!(
        command,
        Command::CancelOrders { .. } | Command::CancelOrdersWithSymbols { .. }
    )
}

/// A placement whose answer was lost can still land for a while: only a complete read of the
/// account's open orders this much later shows that it did not.
const LOST_PLACEMENT_LANDS_MS: f64 = 60_000.;
/// Past this many unknown placements, the oldest are merged by market and side.
const PLACEMENTS_KEPT: usize = 64;
/// A cancel accepted just before the stop may still have an open row; older ones do not.
const CANCELS_KEPT_BEFORE_STOP: usize = 256;

struct Placement {
    order: LeftOrder,
    client_id: Option<String>,
    /// Host time its answer, or the last search for it, came back empty; None while awaited.
    lost: Option<f64>,
}

#[derive(Default)]
struct Book {
    stopping: bool,
    next: u64,
    /// Limit placements whose outcome is not known.
    placing: HashMap<u64, Placement>,
    /// Orders the stop must see cancelled.
    owed: Vec<LeftOrder>,
    /// The last accepted cancels by order id, with the symbol where the cancel named one.
    cancelled: VecDeque<(Option<String>, String)>,
    /// Cancels sent and not answered.
    cancelling: usize,
    answered: Rc<tokio::sync::Notify>,
}

#[derive(Clone, Default)]
pub(super) struct OwnOrders(Rc<RefCell<Book>>);

enum Watched {
    Placement(u64),
    /// The chaser's search for a placement whose answer was lost.
    Lookup(String),
    Cancel(Vec<(Option<String>, String)>),
    Other,
}

/// One algo command's end. Dropped unsettled, a placement's outcome stays unknown.
pub(super) struct Settle {
    book: Rc<RefCell<Book>>,
    watched: Watched,
}

impl OwnOrders {
    pub(super) fn watch(&self, command: &Command) -> Settle {
        let watched = match command {
            Command::PlaceOrders { orders, .. } => orders
                .iter()
                .find(|order| order.kind != OrderType::Market)
                .map_or(Watched::Other, |order| {
                    let mut book = self.0.borrow_mut();
                    book.next += 1;
                    let id = book.next;
                    book.placing.insert(
                        id,
                        Placement {
                            order: LeftOrder {
                                symbol: order.symbol.clone(),
                                side: order.side,
                                order_id: None,
                            },
                            client_id: order.client_order_id.clone(),
                            lost: None,
                        },
                    );
                    book.merge_oldest_lost();
                    Watched::Placement(id)
                }),
            Command::Query {
                query:
                    safe_cex_engine::Query::OrderByClientId {
                        client_order_id, ..
                    },
                ..
            } => {
                let mut book = self.0.borrow_mut();
                if let Some(placement) = book.placement_as(client_order_id) {
                    placement.lost = None;
                }
                Watched::Lookup(client_order_id.clone())
            }
            Command::CancelOrders { ids, .. } => {
                Watched::Cancel(ids.iter().map(|id| (None, id.clone())).collect())
            }
            Command::CancelOrdersWithSymbols { orders, .. } => Watched::Cancel(
                orders
                    .iter()
                    .map(|order| (Some(order.symbol.clone()), order.id.clone()))
                    .collect(),
            ),
            _ => Watched::Other,
        };
        if matches!(watched, Watched::Cancel(_)) {
            self.0.borrow_mut().cancelling += 1;
        }
        Settle {
            book: self.0.clone(),
            watched,
        }
    }

    /// Forgets the lost placements the account's orders have answered since.
    fn drop_settled(&self, store: &AlgoStore) {
        self.0
            .borrow_mut()
            .placing
            .retain(|_, placement| !placement.settled(store));
    }

    pub(super) fn begin_stop(&self, chasers: &[ActiveChaser], twaps: &[Value], store: &AlgoStore) {
        let mut book = self.0.borrow_mut();
        book.stopping = true;
        book.placing
            .retain(|_, placement| !placement.settled(store));
        for chase in chasers {
            for id in &chase.current_order_ids {
                book.owe(&chase.symbol, chase.side, id, store);
            }
        }
        for twap in twaps {
            let side = serde_json::from_value(twap["side"].clone());
            let (Some(symbol), Ok(side)) = (twap["symbol"].as_str(), side) else {
                continue;
            };
            for id in twap["currentOrderIds"].as_array().into_iter().flatten() {
                if let Some(id) = id.as_str() {
                    book.owe(symbol, side, id, store);
                }
            }
        }
    }

    /// A grid level still resting as the stop begins.
    pub(super) fn owe_grid(&self, symbol: &str, opening: OrderSide, id: &str, store: &AlgoStore) {
        let side = row(store, symbol, id).map_or(opening, |row| row.side);
        self.0.borrow_mut().owe(symbol, side, id, store);
    }

    /// Two tasks of a stopping chase can cancel one order: the later is refused at once, while
    /// the first still waits for the venue's answer.
    pub(super) async fn cancels_answered(&self) {
        let answered = self.0.borrow().answered.clone();
        while self.0.borrow().cancelling > 0 {
            answered.notified().await;
        }
    }

    /// What may still rest: nothing proved the order cancelled, filled or never placed.
    pub(super) fn left(&self, store: &AlgoStore) -> Vec<LeftOrder> {
        let book = self.0.borrow();
        let mut left: Vec<LeftOrder> = book
            .owed
            .iter()
            .filter(|order| {
                order
                    .order_id
                    .as_deref()
                    .is_some_and(|id| book.may_rest(store, &order.symbol, id))
            })
            .cloned()
            .collect();
        for Placement {
            order, client_id, ..
        } in book.placing.values()
        {
            let client_id = client_id.as_deref();
            if client_id.is_some_and(|id| !book.may_rest(store, &order.symbol, id)) {
                continue;
            }
            let found = client_id.and_then(|id| row(store, &order.symbol, id));
            let order = LeftOrder {
                order_id: found.map(|row| row.id.clone()),
                ..order.clone()
            };
            if order.order_id.is_none() || !left.contains(&order) {
                left.push(order);
            }
        }
        left
    }
}

/// An order's row, also under the client id it was placed with. Ids are unique only per symbol.
fn row<'a>(
    store: &'a AlgoStore,
    symbol: &str,
    id: &str,
) -> Option<&'a safe_cex_engine::model::Order> {
    let rows = || store.orders.iter().filter(|order| order.symbol == symbol);
    rows()
        .find(|order| order.id == id)
        .or_else(|| rows().find(|order| order.client_order_id.as_deref() == Some(id)))
}

fn ended(order: &safe_cex_engine::model::Order) -> bool {
    matches!(order.status, OrderStatus::Closed | OrderStatus::Canceled)
}

impl Placement {
    /// Its order ended, or a later complete read shows it does not rest.
    fn settled(&self, store: &AlgoStore) -> bool {
        let Some(lost) = self.lost else {
            return false;
        };
        let (symbol, side) = (self.order.symbol.as_str(), self.order.side);
        let rests = match self.client_id.as_deref() {
            Some(id) => match row(store, symbol, id) {
                Some(row) if ended(row) => return true,
                row => row.is_some(),
            },
            // Without its own id, any open order it could be keeps it.
            None => store
                .orders
                .iter()
                .any(|order| order.symbol == symbol && order.side == side && !ended(order)),
        };
        !rests
            && store
                .loaded
                .as_ref()
                .is_some_and(|loaded| loaded.orders && !loaded.orders_stale)
            && store
                .account_orders_read_at
                .is_some_and(|read| read > lost + LOST_PLACEMENT_LANDS_MS)
    }
}

impl Book {
    /// Two unknown placements on one market and side are reported alike, so one can stand for
    /// both. It loses its own id: finding one order must not settle the other.
    fn merge_oldest_lost(&mut self) {
        let mut lost: Vec<u64> = self
            .placing
            .iter()
            .filter(|(_, placement)| placement.lost.is_some())
            .map(|(id, _)| *id)
            .collect();
        lost.sort_unstable();
        for (index, id) in lost.iter().enumerate() {
            if self.placing.len() <= PLACEMENTS_KEPT {
                return;
            }
            let order = self.placing[id].order.clone();
            let newer = lost[index + 1..]
                .iter()
                .find(|newer| self.placing[newer].order == order);
            if let Some(newer) = newer {
                self.placing.remove(id);
                if let Some(newer) = self.placing.get_mut(newer) {
                    newer.client_id = None;
                }
            }
        }
    }

    fn owe(&mut self, symbol: &str, side: OrderSide, id: &str, store: &AlgoStore) {
        if !row(store, symbol, id).is_some_and(ended) {
            self.owe_order(LeftOrder {
                symbol: symbol.to_owned(),
                side,
                order_id: Some(id.to_owned()),
            });
        }
    }

    fn owe_order(&mut self, order: LeftOrder) {
        if !self.owed.contains(&order) {
            self.owed.push(order);
        }
    }

    /// A cancel by id alone proves nothing while another symbol's owed order has that id.
    fn cancelled(&self, symbol: &str, id: &str) -> bool {
        let shared = || {
            self.owed
                .iter()
                .any(|order| order.symbol != symbol && order.order_id.as_deref() == Some(id))
        };
        self.cancelled.iter().any(|(on, cancelled)| {
            cancelled == id && on.as_deref().map_or_else(|| !shared(), |on| on == symbol)
        })
    }

    fn may_rest(&self, store: &AlgoStore, symbol: &str, id: &str) -> bool {
        !self.cancelled(symbol, id)
            && row(store, symbol, id)
                .is_none_or(|row| !ended(row) && !self.cancelled(symbol, &row.id))
    }

    fn cancel_answered(&mut self) {
        self.cancelling -= 1;
        self.answered.notify_one();
    }

    fn placed(&mut self, placement: u64, ids: Vec<String>) {
        let Some(Placement { order, .. }) = self.placing.remove(&placement) else {
            return;
        };
        // Before a stop the algo itself lists the order it placed.
        if self.stopping {
            for id in ids {
                self.owe_order(LeftOrder {
                    order_id: Some(id),
                    ..order.clone()
                });
            }
        }
    }

    fn placement_as(&mut self, client_id: &str) -> Option<&mut Placement> {
        self.placing
            .values_mut()
            .find(|placement| placement.client_id.as_deref() == Some(client_id))
    }

    /// A search that did not find the order.
    fn not_found(&mut self, client_id: &str) {
        if let Some(placement) = self.placement_as(client_id) {
            placement.lost = Some(safe_cex_native::now_ms());
        }
    }

    fn lost(&mut self, placement: u64) {
        if let Some(placement) = self.placing.get_mut(&placement) {
            placement.lost = Some(safe_cex_native::now_ms());
        }
    }

    fn found(&mut self, client_id: &str, answer: &str) {
        let Ok(answer) = serde_json::from_str::<Value>(answer) else {
            return;
        };
        let (Some(id), Ok(status)) = (
            answer["order"]["id"].as_str(),
            serde_json::from_value::<OrderStatus>(answer["order"]["status"].clone()),
        ) else {
            return;
        };
        if answer["found"] != true {
            return;
        }
        let ids = match status {
            OrderStatus::Closed | OrderStatus::Canceled => Vec::new(),
            _ => vec![id.to_owned()],
        };
        let placement = self
            .placing
            .iter()
            .find(|(_, placement)| placement.client_id.as_deref() == Some(client_id))
            .map(|(placement, _)| *placement);
        if let Some(placement) = placement {
            self.placed(placement, ids);
        }
    }
}

impl Settle {
    pub(super) fn settled(mut self, result: &Result<String, VenueError>) {
        let mut book = self.book.borrow_mut();
        match std::mem::replace(&mut self.watched, Watched::Other) {
            Watched::Cancel(ids) => {
                book.cancel_answered();
                // One command can cancel many, and each has its own result.
                let applied = |index: usize| match result {
                    Ok(_) => true,
                    Err(error) => (error.elements.iter().flat_map(|rows| rows.iter())).any(|row| {
                        row.element.index == index
                            && matches!(row.result, ElementResult::Applied { .. })
                    }),
                };
                let ids = ids.into_iter().enumerate();
                let ids: Vec<_> = ids.filter(|(index, _)| applied(*index)).collect();
                if !ids.is_empty() {
                    book.cancelled.extend(ids.into_iter().map(|(_, id)| id));
                    while !book.stopping && book.cancelled.len() > CANCELS_KEPT_BEFORE_STOP {
                        book.cancelled.pop_front();
                    }
                }
            }
            Watched::Lookup(client_id) => {
                if let Ok(answer) = result {
                    book.found(&client_id, answer);
                }
                book.not_found(&client_id);
            }
            Watched::Placement(id) => {
                let ids = match result {
                    Ok(ids) => serde_json::from_str::<Vec<String>>(ids).ok(),
                    Err(error)
                        if matches!(error.outcome, Some(Outcome::NotSent | Outcome::Rejected)) =>
                    {
                        Some(
                            error
                                .partial
                                .as_ref()
                                .map(|partial| partial.order_ids.clone())
                                .unwrap_or_default(),
                        )
                    }
                    Err(_) => None,
                };
                match ids {
                    Some(ids) => book.placed(id, ids),
                    None => book.lost(id),
                }
            }
            Watched::Other => {}
        }
    }
}

impl Drop for Settle {
    fn drop(&mut self) {
        let Ok(mut book) = self.book.try_borrow_mut() else {
            return;
        };
        match &self.watched {
            Watched::Placement(id) => book.lost(*id),
            Watched::Cancel(_) => book.cancel_answered(),
            Watched::Lookup(client_id) => book.not_found(client_id),
            Watched::Other => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn place(kind: &str) -> Command {
        Command::PlaceOrders {
            command: 1,
            orders: vec![
                serde_json::from_value(
                    json!({"symbol":"BTCUSDT","type":kind,"side":"sell","amount":1.0,"price":7.0}),
                )
                .unwrap(),
            ],
        }
    }
    fn cancel(id: &str) -> Command {
        Command::CancelOrders {
            command: 2,
            ids: vec![id.into()],
        }
    }
    fn failed(outcome: Outcome) -> Result<String, VenueError> {
        Err(VenueError::new("no").outcome(outcome))
    }
    fn twap(ids: &[&str]) -> Vec<Value> {
        vec![json!({"id":"t","symbol":"BTCUSDT","side":"sell","currentOrderIds":ids})]
    }
    fn left(orders: &OwnOrders) -> Vec<Option<String>> {
        let left = orders.left(&AlgoStore::default());
        assert!(
            left.iter()
                .all(|order| order.symbol == "BTCUSDT" && order.side == OrderSide::Sell)
        );
        left.into_iter().map(|order| order.order_id).collect()
    }

    #[test]
    fn no_order_amend_or_account_wide_cancel_carries_the_marker() {
        assert!(cancels_by_id(&cancel("a")));
        for command in [
            place("limit"),
            Command::AmendOrder {
                command: 1,
                id: "a".into(),
                price: Some(1.),
                amount: None,
            },
            Command::CancelSymbolOrders {
                command: 1,
                symbol: "BTCUSDT".into(),
            },
            Command::SetLeverage {
                command: 1,
                symbol: "BTCUSDT".into(),
                leverage: 2.,
                side: None,
            },
        ] {
            assert!(!cancels_by_id(&command));
        }
    }

    #[test]
    fn only_an_order_with_no_confirmed_cancel_is_left() {
        let orders = OwnOrders::default();
        orders.begin_stop(&[], &twap(&["a", "b", "c"]), &AlgoStore::default());
        orders.watch(&cancel("a")).settled(&Ok("null".into()));
        orders
            .watch(&cancel("b"))
            .settled(&failed(Outcome::Unknown));
        drop(orders.watch(&cancel("c")));
        assert_eq!(left(&orders), [Some("b".into()), Some("c".into())]);
    }

    /// A grid cancels all its levels in one command.
    #[test]
    fn of_one_cancel_only_the_orders_that_were_not_cancelled_are_left() {
        use safe_cex_engine::write_plan::{
            AppliedEffect, Element, ElementOutcome, ElementOutcomes,
        };
        let orders = OwnOrders::default();
        orders.begin_stop(&[], &twap(&["a", "b"]), &AlgoStore::default());
        let cancel = Command::CancelOrders {
            command: 2,
            ids: vec!["a".into(), "b".into()],
        };
        let mut error = VenueError::new("no").outcome(Outcome::Unknown);
        let results = [
            ElementResult::Applied {
                effect: AppliedEffect::Cancel,
                target_order_id: None,
                position_key: None,
            },
            ElementResult::Unknown {
                error: Box::new(error.clone()),
            },
        ];
        let rows = results.into_iter().enumerate();
        let rows = rows.map(|(index, result)| ElementOutcome {
            element: Element {
                index,
                client_order_id: None,
                role: None,
            },
            result,
        });
        error.elements = Some(Box::new(ElementOutcomes(rows.collect())));
        orders.watch(&cancel).settled(&Err(error));
        assert_eq!(left(&orders), [Some("b".into())]);
    }

    #[test]
    fn a_limit_placement_the_stop_interrupts_is_owed_until_it_is_proved_gone() {
        for (kind, answer, expected) in [
            (
                "limit",
                Some(Ok(r#"["n"]"#.to_owned())),
                vec![Some("n".into())],
            ),
            ("limit", Some(failed(Outcome::NotSent)), vec![]),
            ("limit", Some(failed(Outcome::Unknown)), vec![None]),
            ("limit", None, vec![None]),
            ("market", Some(Ok(r#"["n"]"#.to_owned())), vec![]),
        ] {
            let orders = OwnOrders::default();
            let placing = orders.watch(&place(kind));
            orders.begin_stop(&[], &[], &AlgoStore::default());
            match answer {
                Some(answer) => placing.settled(&answer),
                None => drop(placing),
            }
            assert_eq!(left(&orders), expected, "{kind}");
        }
    }

    fn place_as(client_id: &str) -> Command {
        let mut command = place("limit");
        if let Command::PlaceOrders { orders, .. } = &mut command {
            orders[0].client_order_id = Some(client_id.into());
        }
        command
    }
    fn look_up(client_id: &str) -> Command {
        Command::Query {
            command: 3,
            query: safe_cex_engine::Query::OrderByClientId {
                symbol: "BTCUSDT".into(),
                client_order_id: client_id.into(),
            },
        }
    }
    fn store(symbol: &str, id: &str, client_id: &str, status: OrderStatus) -> AlgoStore {
        AlgoStore {
            orders: vec![
                serde_json::from_value(json!({
                    "id":id,"clientOrderId":client_id,"symbol":symbol,"status":status,
                    "type":"limit","side":"sell","price":7.0,"amount":1.0,"filled":0.0,
                    "remaining":1.0,"reduceOnly":false,"lastUpdate":0.0
                }))
                .unwrap(),
            ],
            ..Default::default()
        }
    }

    #[tokio::test(start_paused = true)]
    async fn the_stop_waits_for_a_cancel_already_sent() {
        let orders = OwnOrders::default();
        orders.begin_stop(&[], &twap(&["a"]), &AlgoStore::default());
        orders.cancels_answered().await;
        let first = orders.watch(&cancel("a"));
        orders
            .watch(&cancel("a"))
            .settled(&failed(Outcome::NotSent));
        let wait = || tokio::time::timeout(Duration::from_secs(1), orders.cancels_answered());
        assert!(wait().await.is_err());
        first.settled(&Ok("null".into()));
        assert!(wait().await.is_ok());
        assert!(left(&orders).is_empty());
        drop(orders.watch(&cancel("a")));
        assert!(wait().await.is_ok(), "a dropped cancel is not waited for");
    }

    /// A complete read of the account's open orders, `after` ms from now, listing `orders`.
    fn read(after: f64, orders: Vec<safe_cex_engine::model::Order>) -> AlgoStore {
        AlgoStore {
            orders,
            loaded: Some(safe_cex_engine::model::Loaded {
                orders: true,
                ..Default::default()
            }),
            account_orders_read_at: Some(safe_cex_native::now_ms() + after),
            ..Default::default()
        }
    }
    fn lost(command: &Command) -> OwnOrders {
        let orders = OwnOrders::default();
        orders.watch(command).settled(&failed(Outcome::Unknown));
        orders
    }

    #[test]
    fn only_placements_with_an_unknown_outcome_are_reported() {
        let orders = lost(&place("limit"));
        drop(orders.watch(&place("limit")));
        for answer in [failed(Outcome::Rejected), Ok(r#"["n"]"#.into())] {
            orders.watch(&place("limit")).settled(&answer);
        }
        orders.begin_stop(&[], &[], &AlgoStore::default());
        assert_eq!(left(&orders), [None, None]);
    }

    #[test]
    fn a_lost_placement_is_forgotten_only_once_the_accounts_orders_answer_it() {
        let later = LOST_PLACEMENT_LANDS_MS * 2.;
        let open = |id: &str| store("BTCUSDT", "n", id, OrderStatus::Open).orders;
        let stale = || {
            let mut store = read(later, vec![]);
            store.loaded.as_mut().unwrap().orders_stale = true;
            store
        };
        let ended = || store("BTCUSDT", "n", "c", OrderStatus::Closed).orders;
        for (name, command, store, kept) in [
            ("never read", place_as("c"), AlgoStore::default(), true),
            ("read too soon", place_as("c"), read(1_000., vec![]), true),
            ("list is stale", place_as("c"), stale(), true),
            ("not listed", place_as("c"), read(later, vec![]), false),
            ("listed", place_as("c"), read(later, open("c")), true),
            (
                "another listed",
                place_as("c"),
                read(later, open("d")),
                false,
            ),
            ("ended", place_as("c"), read(0., ended()), false),
            (
                "no id, none open",
                place("limit"),
                read(later, vec![]),
                false,
            ),
            (
                "no id, one open",
                place("limit"),
                read(later, open("d")),
                true,
            ),
        ] {
            let orders = lost(&command);
            orders.drop_settled(&store);
            assert_eq!(orders.0.borrow().placing.len(), usize::from(kept), "{name}");
        }
    }

    #[test]
    fn a_placement_still_awaited_or_searched_for_is_never_forgotten() {
        let gone = || read(LOST_PLACEMENT_LANDS_MS * 2., vec![]);
        let orders = OwnOrders::default();
        let _awaited = orders.watch(&place("limit"));
        orders.drop_settled(&gone());
        assert_eq!(left(&orders), [None]);

        let orders = lost(&place_as("c"));
        let search = orders.watch(&look_up("c"));
        orders.drop_settled(&gone());
        assert_eq!(left(&orders), [None]);
        search.settled(&Ok(r#"{"found":false}"#.into()));
        orders.drop_settled(&gone());
        assert!(left(&orders).is_empty());
    }

    #[test]
    fn unknown_placements_stay_bounded_and_every_market_is_still_reported() {
        let orders = OwnOrders::default();
        let mut other = place_as("other");
        if let Command::PlaceOrders { orders, .. } = &mut other {
            orders[0].symbol = "ETHUSDT".into();
        }
        orders.watch(&other).settled(&failed(Outcome::Unknown));
        for n in 0..PLACEMENTS_KEPT * 4 {
            let command = place_as(&format!("c{n}"));
            orders.watch(&command).settled(&failed(Outcome::Unknown));
        }
        assert_eq!(orders.0.borrow().placing.len(), PLACEMENTS_KEPT);
        // Finding every order still known by its id cannot answer for the merged ones.
        for n in 0..PLACEMENTS_KEPT * 4 {
            let answer = format!(r#"{{"found":true,"order":{{"id":"{n}","status":"closed"}}}}"#);
            orders
                .watch(&look_up(&format!("c{n}")))
                .settled(&Ok(answer));
        }
        orders.begin_stop(&[], &[], &AlgoStore::default());
        let left = orders.left(&AlgoStore::default()).into_iter();
        let mut left: Vec<_> = left.map(|order| order.symbol).collect();
        left.sort();
        assert_eq!(left, ["BTCUSDT", "ETHUSDT"]);
    }

    #[test]
    fn a_cancel_by_id_alone_settles_no_order_whose_id_another_symbol_shares() {
        let orders = OwnOrders::default();
        let other = json!({"id":"u","symbol":"ETHUSDT","side":"sell","currentOrderIds":["1"]});
        orders.begin_stop(
            &[],
            &[twap(&["1", "2"]).remove(0), other],
            &AlgoStore::default(),
        );
        for id in ["1", "2"] {
            orders.watch(&cancel(id)).settled(&Ok("null".into()));
        }
        let left = orders.left(&AlgoStore::default()).into_iter();
        let left: Vec<_> = left.map(|order| (order.symbol, order.order_id)).collect();
        assert_eq!(
            left,
            [
                ("BTCUSDT".into(), Some("1".into())),
                ("ETHUSDT".into(), Some("1".to_owned()))
            ]
        );
    }

    #[test]
    fn a_lost_placement_is_settled_by_its_row_or_its_lookup() {
        let lost = || {
            let orders = OwnOrders::default();
            orders
                .watch(&place_as("c"))
                .settled(&failed(Outcome::Unknown));
            orders.begin_stop(&[], &[], &AlgoStore::default());
            orders
        };
        let ids = |orders: &OwnOrders, store: &AlgoStore| -> Vec<Option<String>> {
            let left = orders.left(store).into_iter();
            left.map(|order| order.order_id).collect()
        };
        let none = AlgoStore::default();
        let orders = lost();
        let open = store("BTCUSDT", "n", "c", OrderStatus::Open);
        assert_eq!(ids(&orders, &open), [Some("n".into())]);
        let ended = store("BTCUSDT", "n", "c", OrderStatus::Canceled);
        assert!(ids(&orders, &ended).is_empty());
        let elsewhere = store("ETHUSDT", "n", "c", OrderStatus::Canceled);
        assert_eq!(ids(&orders, &elsewhere), [None]);
        orders.watch(&cancel("n")).settled(&Ok("null".into()));
        assert!(ids(&orders, &open).is_empty());

        for (answer, expected) in [
            (r#"{"found":false}"#, vec![None]),
            (
                r#"{"found":true,"order":{"id":"n","status":"open"}}"#,
                vec![Some("n".into())],
            ),
            (
                r#"{"found":true,"order":{"id":"n","status":"canceled"}}"#,
                vec![],
            ),
        ] {
            let orders = lost();
            orders.watch(&look_up("c")).settled(&Ok(answer.into()));
            assert_eq!(ids(&orders, &none), expected, "{answer}");
        }
    }

    #[test]
    fn the_same_id_on_another_symbol_is_another_order() {
        let orders = OwnOrders::default();
        let other = json!({"id":"u","symbol":"ETHUSDT","side":"sell","currentOrderIds":["1"]});
        let ended = store("ETHUSDT", "1", "c", OrderStatus::Closed);
        orders.begin_stop(&[], &[twap(&["1"]).remove(0), other], &ended);
        let left = |orders: &OwnOrders| -> Vec<String> {
            let left = orders.left(&AlgoStore::default()).into_iter();
            left.map(|order| order.symbol).collect()
        };
        assert_eq!(left(&orders), ["BTCUSDT"], "only the ETH one had ended");
        let on = |symbol: &str| Command::CancelOrdersWithSymbols {
            command: 4,
            orders: vec![safe_cex_engine::model::CancelOrderRef {
                id: "1".into(),
                symbol: symbol.into(),
            }],
            own_orders: true,
        };
        orders.watch(&on("ETHUSDT")).settled(&Ok("null".into()));
        assert_eq!(left(&orders), ["BTCUSDT"]);
        orders.watch(&on("BTCUSDT")).settled(&Ok("null".into()));
        assert!(left(&orders).is_empty());
    }
}
