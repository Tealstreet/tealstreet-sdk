//! A COSIGNED page's removal (`dispose` with `signStop`): which of the algos' own orders the
//! stop left uncancelled, and the page that is told.
use super::*;
use safe_cex_engine::model::{OrderSide, OrderType};
use std::collections::HashSet;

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

/// The algos send these two forms, only for orders they placed.
pub(super) fn cancels_own_orders(command: &Command) -> bool {
    matches!(
        command,
        Command::CancelOrders { .. } | Command::CancelOrdersWithSymbols { .. }
    )
}

#[derive(Default)]
struct Book {
    stopping: bool,
    next: u64,
    /// Limit placements the venue has not answered.
    placing: HashMap<u64, LeftOrder>,
    /// Orders the stop must see cancelled.
    owed: Vec<LeftOrder>,
    cancelled: HashSet<String>,
}

#[derive(Clone, Default)]
pub(super) struct OwnOrders(Rc<RefCell<Book>>);

enum Watched {
    Placement(u64),
    Cancel(Vec<String>),
    Other,
}

/// One algo command's end. Dropped unsettled, a placement during a stop stays unanswered.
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
                        LeftOrder {
                            symbol: order.symbol.clone(),
                            side: order.side,
                            order_id: None,
                        },
                    );
                    Watched::Placement(id)
                }),
            Command::CancelOrders { ids, .. } => Watched::Cancel(ids.clone()),
            Command::CancelOrdersWithSymbols { orders, .. } => {
                Watched::Cancel(orders.iter().map(|order| order.id.clone()).collect())
            }
            _ => Watched::Other,
        };
        Settle {
            book: self.0.clone(),
            watched,
        }
    }

    pub(super) fn begin_stop(&self, chasers: &[ActiveChaser], twaps: &[Value], store: &AlgoStore) {
        let mut book = self.0.borrow_mut();
        book.stopping = true;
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

    /// What may still rest: nothing proved the order cancelled, filled or never placed.
    pub(super) fn left(&self, store: &AlgoStore) -> Vec<LeftOrder> {
        let book = self.0.borrow();
        book.owed
            .iter()
            .filter(|order| {
                order.order_id.as_deref().is_some_and(|id| {
                    let row = row(store, id);
                    !book.cancelled.contains(id)
                        && row.is_none_or(|row| {
                            !ended(row) && !book.cancelled.contains(row.id.as_str())
                        })
                })
            })
            .chain(book.placing.values())
            .cloned()
            .collect()
    }
}

/// An order's row, also under the client id it was placed with.
fn row<'a>(store: &'a AlgoStore, id: &str) -> Option<&'a safe_cex_engine::model::Order> {
    store.order(id).or_else(|| {
        store
            .orders
            .iter()
            .find(|order| order.client_order_id.as_deref() == Some(id))
    })
}

fn ended(order: &safe_cex_engine::model::Order) -> bool {
    matches!(order.status, OrderStatus::Closed | OrderStatus::Canceled)
}

impl Book {
    fn owe(&mut self, symbol: &str, side: OrderSide, id: &str, store: &AlgoStore) {
        if row(store, id).is_some_and(ended)
            || self
                .owed
                .iter()
                .any(|order| order.order_id.as_deref() == Some(id))
        {
            return;
        }
        self.owed.push(LeftOrder {
            symbol: symbol.to_owned(),
            side,
            order_id: Some(id.to_owned()),
        });
    }
}

impl Settle {
    pub(super) fn settled(mut self, result: &Result<String, VenueError>) {
        let mut book = self.book.borrow_mut();
        match std::mem::replace(&mut self.watched, Watched::Other) {
            Watched::Cancel(ids) => {
                if result.is_ok() {
                    book.cancelled.extend(ids);
                }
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
                if !book.stopping {
                    book.placing.remove(&id);
                } else if let Some(ids) = ids
                    && let Some(placed) = book.placing.remove(&id)
                {
                    book.owed.extend(ids.into_iter().map(|id| LeftOrder {
                        order_id: Some(id),
                        ..placed.clone()
                    }));
                }
            }
            Watched::Other => {}
        }
    }
}

impl Drop for Settle {
    fn drop(&mut self) {
        if let Watched::Placement(id) = self.watched
            && let Ok(mut book) = self.book.try_borrow_mut()
            && !book.stopping
        {
            book.placing.remove(&id);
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
        assert!(cancels_own_orders(&cancel("a")));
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
            assert!(!cancels_own_orders(&command));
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

    #[test]
    fn placements_that_ended_before_the_stop_are_not_reported() {
        let orders = OwnOrders::default();
        orders
            .watch(&place("limit"))
            .settled(&failed(Outcome::Unknown));
        drop(orders.watch(&place("limit")));
        orders.begin_stop(&[], &[], &AlgoStore::default());
        assert!(left(&orders).is_empty());
    }
}
