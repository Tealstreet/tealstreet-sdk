// Rule 5 (#3726): display pins follow the new copy; outcome and no-send guards remain.
//! Behaviour ported from the TS `ChaserOrderManager`/`ChaserOrderInstance`
//! tests, against a fake account port on a paused clock.
use std::cell::{Cell, Ref, RefCell};
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use safe_cex_algos::{
    AccountPort, AlgoCx, AlgoFactory, AlgoStore, Change, CommandFuture, PriceLink, PriceState,
    Scope,
};
use safe_cex_chaser::{
    ChaserFactory, MAX_CHASES_PER_ACCOUNT, Progress, UNCONFIRMED_ORDER_STOP_REASON,
};
use safe_cex_engine::engine::{Command, CommandId, Fill};
use safe_cex_engine::error::{ErrorCause, ErrorKind, Outcome, VenueError};
use safe_cex_engine::model::{
    Limits, Market, MinMax, Order, OrderSide, OrderStatus, OrderType, Position, PositionSide,
    Precision, Ticker,
};
use tokio::sync::mpsc;
use tokio::task::LocalSet;

#[path = "chaser/lost_rows.rs"]
mod lost_rows;
#[path = "chaser/two_owner_deferral.rs"]
mod two_owner_deferral;
#[path = "chaser/unread_fills.rs"]
mod unread_fills;

type Responder = Box<dyn FnMut(&Command) -> Result<String, VenueError>>;

/// Which commands go into a dead link.
type Unanswered = Box<dyn Fn(&Command) -> bool>;

struct FakePort {
    store: RefCell<AlgoStore>,
    subscribers: RefCell<Vec<mpsc::UnboundedSender<Change>>>,
    commands: RefCell<Vec<Command>>,
    emitted: RefCell<Vec<(String, String)>>,
    responder: RefCell<Responder>,
    next_id: Cell<CommandId>,
    next_order: Cell<u32>,
    capabilities: Cell<safe_cex_engine::Capabilities>,
    /// Commands sent into a dead link: never answered.
    unanswered: RefCell<Option<Unanswered>>,
    /// Every cancel answers only after this long, like a sign waiting out its timeout.
    cancel_answer_ms: Cell<u64>,
    /// Every placement answers, and its row lands, only after this long.
    place_answer_ms: Cell<u64>,
    /// Final REST fills can remain in flight while another account starts.
    query_answer_ms: Cell<u64>,
    /// A placement's row is not in the store when it answers.
    rows_lag: Cell<bool>,
    /// Cancels answer done but leave the row as it was: Bybit 110001 for an
    /// order that filled unseen.
    cancels_find_nothing: Cell<bool>,
}

impl AccountPort for FakePort {
    fn store(&self) -> Ref<'_, AlgoStore> {
        self.store.borrow()
    }
    fn subscribe(&self) -> mpsc::UnboundedReceiver<Change> {
        let (sender, receiver) = mpsc::unbounded_channel();
        self.subscribers.borrow_mut().push(sender);
        receiver
    }
    fn next_command_id(&self) -> CommandId {
        self.next_id.set(self.next_id.get() + 1);
        self.next_id.get()
    }
    fn command(&self, command: Command) -> CommandFuture {
        if self
            .unanswered
            .borrow()
            .as_ref()
            .is_some_and(|dead| dead(&command))
        {
            self.commands.borrow_mut().push(command);
            return Box::pin(std::future::pending());
        }
        let delay = if is_cancel(&command) {
            self.cancel_answer_ms.get()
        } else if matches!(command, Command::PlaceOrders { .. }) {
            self.place_answer_ms.get()
        } else if matches!(command, Command::Query { .. }) {
            self.query_answer_ms.get()
        } else {
            0
        };
        let result = (self.responder.borrow_mut())(&command);
        self.commands.borrow_mut().push(command);
        Box::pin(async move {
            tokio::time::sleep(std::time::Duration::from_millis(delay)).await;
            result
        })
    }
    fn emit(&self, op: &str, data: String) {
        self.emitted.borrow_mut().push((op.into(), data));
    }
    fn capabilities(&self) -> safe_cex_engine::Capabilities {
        self.capabilities.get()
    }
}

impl FakePort {
    fn new(venue: &str) -> Rc<Self> {
        let mut store = AlgoStore {
            venue: venue.into(),
            ..AlgoStore::default()
        };
        store.markets.insert("BTCUSDT".into(), market());
        store.tickers.insert("BTCUSDT".into(), ticker(100.0, 100.5));
        Rc::new(Self {
            store: RefCell::new(store),
            subscribers: RefCell::new(Vec::new()),
            commands: RefCell::new(Vec::new()),
            emitted: RefCell::new(Vec::new()),
            responder: RefCell::new(Box::new(|_| Ok("[]".into()))),
            next_id: Cell::new(0),
            next_order: Cell::new(0),
            capabilities: Cell::new(safe_cex_engine::Capabilities {
                cancel_with_symbols: true,
                ..safe_cex_engine::Capabilities::BASE
            }),
            unanswered: RefCell::new(None),
            cancel_answer_ms: Cell::new(0),
            place_answer_ms: Cell::new(0),
            query_answer_ms: Cell::new(0),
            rows_lag: Cell::new(false),
            cancels_find_nothing: Cell::new(false),
        })
    }

    /// Placements return fresh ids `o1`, `o2`, ... and land as open rows.
    fn accept_placements(self: &Rc<Self>) {
        let port = Rc::downgrade(self);
        *self.responder.borrow_mut() = Box::new(move |command| {
            let port = port.upgrade().unwrap();
            if let Command::PlaceOrders { orders, .. } = command {
                port.next_order.set(port.next_order.get() + 1);
                let id = format!("o{}", port.next_order.get());
                let opts = &orders[0];
                if !port.rows_lag.get() {
                    port.store.borrow_mut().orders.push(order(
                        &id,
                        opts.price.unwrap(),
                        opts.amount,
                        0.0,
                        OrderStatus::Open,
                    ));
                }
                return Ok(format!(r#"["{id}"]"#));
            }
            // A cancel acknowledgement closes the row, as the engine does.
            let cancelled = match command {
                Command::CancelOrders { ids, .. } => ids.clone(),
                Command::CancelOrdersWithSymbols { orders, .. } => {
                    orders.iter().map(|order| order.id.clone()).collect()
                }
                _ => Vec::new(),
            };
            if !port.cancels_find_nothing.get() {
                let mut store = port.store.borrow_mut();
                for order in store
                    .orders
                    .iter_mut()
                    .filter(|order| cancelled.contains(&order.id))
                {
                    order.status = OrderStatus::Canceled;
                }
            }
            Ok("null".into())
        });
    }

    fn publish(&self, change: Change) {
        self.subscribers
            .borrow_mut()
            .retain(|sender| sender.send(change.clone()).is_ok());
    }

    fn set_ticker(&self, bid: f64, ask: f64) {
        self.store
            .borrow_mut()
            .tickers
            .insert("BTCUSDT".into(), ticker(bid, ask));
        self.publish(Change {
            tickers: true,
            ..Change::default()
        });
    }

    fn update_order(&self, id: &str, edit: impl FnOnce(&mut Order)) {
        {
            let mut store = self.store.borrow_mut();
            let row = store
                .orders
                .iter_mut()
                .find(|order| order.id == id)
                .unwrap();
            edit(row);
            store.update_ids.orders += 1;
        }
        self.publish(Change {
            orders: true,
            ..Change::default()
        });
    }

    fn remove_orders(&self) {
        {
            let mut store = self.store.borrow_mut();
            store.orders.clear();
            store.update_ids.orders += 1;
        }
        self.publish(Change {
            orders: true,
            ..Change::default()
        });
    }

    fn placements(&self) -> Vec<(f64, f64)> {
        self.commands
            .borrow()
            .iter()
            .filter_map(|command| match command {
                Command::PlaceOrders { orders, .. } => {
                    Some((orders[0].price.unwrap(), orders[0].amount))
                }
                _ => None,
            })
            .collect()
    }

    fn cancels(&self) -> Vec<String> {
        self.commands
            .borrow()
            .iter()
            .filter_map(|command| match command {
                Command::CancelOrdersWithSymbols { orders, .. } => Some(orders[0].id.clone()),
                Command::CancelOrders { ids, .. } => Some(ids[0].clone()),
                _ => None,
            })
            .collect()
    }

    /// The venue's cancel forms: Bybit has no symbol-qualified cancel.
    fn without_symbol_cancel(&self) {
        self.capabilities.set(safe_cex_engine::Capabilities::BASE);
    }

    /// Every cancel is refused before it is sent; other commands answer as before.
    fn refuse_cancels(&self) {
        let mut inner = std::mem::replace(
            &mut *self.responder.borrow_mut(),
            Box::new(|_| Ok("[]".into())),
        );
        *self.responder.borrow_mut() = Box::new(move |command| match command {
            Command::CancelOrders { .. } | Command::CancelOrdersWithSymbols { .. } => {
                Err(VenueError::new("cancel refused").outcome(Outcome::NotSent))
            }
            other => inner(other),
        });
    }

    fn errors(&self) -> Vec<String> {
        self.emitted
            .borrow()
            .iter()
            .filter(|(op, _)| op == "error")
            .map(|(_, data)| data.clone())
            .collect()
    }

    fn completes(&self) -> Vec<serde_json::Value> {
        self.emitted
            .borrow()
            .iter()
            .filter(|(op, _)| op == "chaser:complete")
            .map(|(_, data)| serde_json::from_str(data).unwrap())
            .collect()
    }

    fn messages(&self, op: &str) -> Vec<String> {
        self.emitted
            .borrow()
            .iter()
            .filter(|(emitted, _)| emitted == op)
            .map(|(_, data)| serde_json::from_str(data).unwrap())
            .collect()
    }
}

fn market() -> Market {
    Market {
        id: "BTCUSDT".into(),
        symbol: "BTCUSDT".into(),
        pretty_symbol: None,
        base: "BTC".into(),
        quote: "USDT".into(),
        active: true,
        precision: Precision {
            amount: 0.001,
            price: 0.5,
        },
        limits: Limits {
            amount: MinMax {
                min: 0.001,
                max: 100.0,
            },
            leverage: MinMax {
                min: 1.0,
                max: 100.0,
            },
            price: None,
        },
        contract_size: None,
        is_expiring: None,
        is_inverse: None,
        is_spot: None,
        is_perpetual: None,
        is_read_only: None,
        isolated_only: None,
        reduce_only_market: false,
        taker_fee: None,
        maker_fee: None,
    }
}

fn ticker(bid: f64, ask: f64) -> Ticker {
    Ticker {
        id: "BTCUSDT".into(),
        symbol: "BTCUSDT".into(),
        bid,
        ask,
        last: (bid + ask) / 2.0,
        ..Ticker::default()
    }
}

fn order(id: &str, price: f64, amount: f64, filled: f64, status: OrderStatus) -> Order {
    Order {
        id: id.into(),
        parent_id: None,
        status,
        symbol: "BTCUSDT".into(),
        kind: OrderType::Limit,
        side: OrderSide::Buy,
        price,
        amount,
        filled,
        remaining: amount - filled,
        reduce_only: false,
        close: None,
        client_order_id: None,
        time_in_force: None,
        last_update: 0.0,
        trigger_type: None,
        take_profit: None,
        stop_loss: None,
        extra: None,
    }
}

fn start(port: &Rc<FakePort>, payload: &str) -> (ChaserFactory, AlgoCx) {
    let cx = AlgoCx::new(port.clone(), Scope::new());
    let factory = ChaserFactory::new(cx.clone());
    factory.handle("chaser:start", payload, &cx).unwrap();
    (factory, cx)
}

const BUY_ONE: &str =
    r#"{"symbol":"BTCUSDT","size":1,"side":"buy","maxAttempts":10,"delay":0,"clientId":"c1"}"#;

#[tokio::test(start_paused = true)]
async fn amend_changes_only_the_next_chaser_attempt() {
    local(async {
        let port = FakePort::new("bybit");
        port.accept_placements();
        let (factory, cx) = start(&port, BUY_ONE);
        settle(1100).await;
        let id = factory.book().active_chasers()[0].id.clone();
        factory.handle("chaser:amend", &serde_json::json!({"id":id,"update":{"limitPrice":101.0,"offset":0.5,"maxAttempts":20}}).to_string(), &cx).unwrap();
        assert_eq!(port.placements(), vec![(100.0, 1.0)]);
        assert!(port.cancels().is_empty(), "amend never cancels or replaces a job/order");
        assert_eq!(factory.book().active_chasers()[0].id, id);
        assert_eq!(factory.book().active_chasers()[0].max_attempts, 20.0);
        let acknowledged = port.emitted.borrow().iter().find_map(|(op, data)|
            (op == "chaser:amended").then(|| serde_json::from_str::<serde_json::Value>(data).unwrap())).unwrap();
        assert_eq!(acknowledged["id"], id);
        assert_eq!(acknowledged["update"]["limitPrice"], 101.0);
        port.set_ticker(102.0, 102.5);
        settle(100).await;
        assert_eq!(port.placements(), vec![(100.0, 1.0), (101.0, 1.0)]);
        assert_eq!(factory.book().active_chasers()[0].size, 1.0);
    }).await;
}

#[tokio::test(start_paused = true)]
async fn amended_chaser_keeps_an_order_already_at_its_constrained_quote() {
    for (update, quote) in [
        (serde_json::json!({"limitPrice":101.0,"offset":0.5}), 101.0),
        (serde_json::json!({"offset":0.5}), 101.5),
    ] {
        local(async {
            let port = FakePort::new("bybit");
            port.accept_placements();
            let (factory, cx) = start(&port, BUY_ONE);
            settle(1100).await;
            let id = factory.book().active_chasers()[0].id.clone();
            factory
                .handle(
                    "chaser:amend",
                    &serde_json::json!({"id":id,"update":update}).to_string(),
                    &cx,
                )
                .unwrap();
            port.set_ticker(102.0, 102.5);
            settle(1100).await;
            assert_eq!(port.placements(), vec![(100.0, 1.0), (quote, 1.0)]);
            let attempts = factory.book().active_chasers()[0].attempts;
            for _ in 0..3 {
                port.set_ticker(102.0, 102.5);
                settle(1100).await;
            }
            assert_eq!(
                port.placements(),
                vec![(100.0, 1.0), (quote, 1.0)],
                "an unchanged touch must not re-place the same constrained quote: {update}"
            );
            assert_eq!(port.cancels().len(), 1);
            assert_eq!(factory.book().active_chasers()[0].attempts, attempts);
        })
        .await;
    }
}

#[tokio::test(start_paused = true)]
async fn an_amended_chaser_keeps_on_tick_quotes_on_decimal_ticks() {
    let mut misses = Vec::new();
    for side in ["buy", "sell"] {
        for cents in (1..=40).map(|n| n * 7) {
            local(async {
                let bid = 100_000.0 + f64::from(cents) / 10.0;
                let port = FakePort::new("bybit");
                port.accept_placements();
                port.store
                    .borrow_mut()
                    .markets
                    .get_mut("BTCUSDT")
                    .unwrap()
                    .precision
                    .price = 0.1;
                // Start away from the touch on the side that forces a re-quote.
                if side == "buy" {
                    port.set_ticker(99_000.0, 99_000.1);
                } else {
                    port.set_ticker(101_000.0, 101_000.1);
                }
                let (factory, cx) = start(
                    &port,
                    &format!(r#"{{"symbol":"BTCUSDT","size":1,"side":"{side}","maxAttempts":100,"delay":0}}"#),
                );
                settle(1100).await;
                let id = factory.book().active_chasers()[0].id.clone();
                factory
                    .handle(
                        "chaser:amend",
                        &serde_json::json!({"id":id,"update":{"offset":0.0}}).to_string(),
                        &cx,
                    )
                    .unwrap();
                let ask = safe_cex_chaser::adjust(bid + 0.1, 0.1);
                port.set_ticker(bid, ask);
                settle(1100).await;
                let expected = if side == "buy" { bid } else { ask };
                let placed = port.placements().last().unwrap().0;
                if placed != safe_cex_chaser::adjust(expected, 0.1) {
                    misses.push(format!("{side} touch {bid}/{ask}: placed {placed}"));
                }
            })
            .await;
        }
    }
    assert!(misses.is_empty(), "{}", misses.join("\n"));
}

#[tokio::test(start_paused = true)]
async fn a_twap_slice_chaser_is_amended_only_through_its_twap() {
    local(async {
        let port = FakePort::new("bybit");
        port.accept_placements();
        let cx = AlgoCx::new(port.clone(), Scope::new());
        let factory = ChaserFactory::new(cx.clone());
        let mut options: safe_cex_chaser::ChaserOptions = serde_json::from_str(BUY_ONE).unwrap();
        options.twap_id = Some("twap-1".into());
        let id = factory.book().start(options).unwrap();
        settle(1100).await;
        let error = factory
            .handle(
                "chaser:amend",
                &serde_json::json!({"id":id,"update":{"limitPrice":101.0}}).to_string(),
                &cx,
            )
            .unwrap_err();
        assert!(error.contains("not amendable"), "{error}");
        port.set_ticker(102.0, 102.5);
        settle(1100).await;
        assert_eq!(port.placements(), vec![(100.0, 1.0), (102.0, 1.0)]);
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn amend_refuses_immutable_chaser_fields_and_ended_jobs() {
    local(async {
        let port = FakePort::new("bybit");
        port.accept_placements();
        let (factory, cx) = start(&port, BUY_ONE);
        settle(1100).await;
        let id = factory.book().active_chasers()[0].id.clone();
        for update in [
            serde_json::json!({"size":2}),
            serde_json::json!({"side":"sell"}),
            serde_json::json!({"symbol":"ETHUSDT"}),
        ] {
            let error = factory
                .handle(
                    "chaser:amend",
                    &serde_json::json!({"id":id,"update":update}).to_string(),
                    &cx,
                )
                .unwrap_err();
            assert!(error.contains("unsupported amend field"), "{error}");
        }
        factory.book().remove(&id);
        let error = factory
            .handle(
                "chaser:amend",
                &serde_json::json!({"id":id,"update":{"maxAttempts":20}}).to_string(),
                &cx,
            )
            .unwrap_err();
        assert!(error.contains("not amendable"), "{error}");
        let error = factory
            .handle(
                "chaser:amend",
                r#"{"id":"missing","update":{"maxAttempts":20}}"#,
                &cx,
            )
            .unwrap_err();
        assert!(error.contains("not amendable"), "{error}");
        assert_eq!(port.placements(), vec![(100.0, 1.0)]);
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn amend_keeps_a_placement_on_the_wire_unchanged_and_rejects_unknown_jobs() {
    local(async {
        let port = FakePort::new("bybit");
        port.accept_placements();
        port.place_answer_ms.set(5000);
        let (factory, cx) = start(&port, BUY_ONE);
        settle(1).await;
        let id = factory.book().active_chasers()[0].id.clone();
        assert_eq!(port.placements(), vec![(100.0, 1.0)]);
        factory
            .handle(
                "chaser:amend",
                &serde_json::json!({"id":id,"update":{"offset":0.5,"maxAttempts":20}}).to_string(),
                &cx,
            )
            .unwrap();
        settle(5100).await;
        assert_eq!(port.placements(), vec![(100.0, 1.0)]);
        assert!(port.cancels().is_empty());
        factory.book().halt_keep_order(&id);
        assert!(
            factory
                .handle(
                    "chaser:amend",
                    &serde_json::json!({"id":id,"update":{"maxAttempts":30}}).to_string(),
                    &cx
                )
                .unwrap_err()
                .contains("not amendable")
        );
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn amend_sell_limit_rounds_outward_and_invalid_updates_are_atomic() {
    local(async {
        let port = FakePort::new("bybit");
        port.accept_placements();
        let (factory, cx) = start(
            &port,
            r#"{"symbol":"BTCUSDT","size":1,"side":"sell","maxAttempts":10}"#,
        );
        settle(1100).await;
        let id = factory.book().active_chasers()[0].id.clone();
        factory
            .handle(
                "chaser:amend",
                &serde_json::json!({"id":id,"update":{"limitPrice":100.6,"offset":0.1}})
                    .to_string(),
                &cx,
            )
            .unwrap();
        assert!(
            factory
                .handle(
                    "chaser:amend",
                    &serde_json::json!({"id":id,"update":{"maxAttempts":20,"size":2}}).to_string(),
                    &cx
                )
                .is_err()
        );
        assert_eq!(factory.book().active_chasers()[0].max_attempts, 10.0);
        port.set_ticker(99.0, 99.5);
        settle(100).await;
        assert_eq!(port.placements(), vec![(100.5, 1.0), (101.0, 1.0)]);
    })
    .await;
}

async fn settle(ms: u64) {
    tokio::time::sleep(Duration::from_millis(ms)).await;
}

async fn local(test: impl std::future::Future<Output = ()>) {
    LocalSet::new().run_until(test).await
}

#[tokio::test(start_paused = true)]
async fn a_buy_rests_post_only_at_the_bid_and_a_sell_at_the_ask() {
    local(async {
        let port = FakePort::new("bybit");
        port.accept_placements();
        let _buy = start(&port, BUY_ONE);
        let _sell = start(
            &port,
            r#"{"symbol":"BTCUSDT","size":2,"side":"sell","maxAttempts":10,"delay":0}"#,
        );
        settle(10).await;
        assert_eq!(port.placements(), vec![(100.0, 1.0), (100.5, 2.0)]);
        let Command::PlaceOrders { orders, .. } = &port.commands.borrow()[0] else {
            panic!()
        };
        assert_eq!(orders[0].kind, OrderType::Limit);
        assert_eq!(
            orders[0].time_in_force,
            Some(safe_cex_engine::model::TimeInForce::PostOnly)
        );
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_locked_quote_keeps_the_buy_below_the_ask() {
    local(async {
        let port = FakePort::new("bybit");
        port.accept_placements();
        port.store
            .borrow_mut()
            .tickers
            .insert("BTCUSDT".into(), ticker(100.5, 100.5));
        let _chase = start(&port, BUY_ONE);
        settle(10).await;
        assert_eq!(port.placements(), vec![(100.0, 1.0)]);
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn an_adverse_move_cancels_and_replaces_at_the_new_bid() {
    local(async {
        let port = FakePort::new("bybit");
        port.accept_placements();
        let (factory, _cx) = start(&port, BUY_ONE);
        settle(1100).await;
        port.set_ticker(101.0, 101.5);
        settle(100).await;
        assert_eq!(port.cancels(), vec!["o1".to_string()]);
        assert_eq!(port.placements(), vec![(100.0, 1.0), (101.0, 1.0)]);
        assert_eq!(factory.book().active_chasers()[0].attempts, 1);
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_venue_without_symbol_cancel_requotes_by_id() {
    local(async {
        let port = FakePort::new("bybit");
        port.without_symbol_cancel();
        port.accept_placements();
        let _chase = start(&port, BUY_ONE);
        settle(1100).await;
        port.set_ticker(101.0, 101.5);
        settle(100).await;
        let commands = port.commands.borrow();
        assert!(
            commands.iter().any(
                |c| matches!(c, Command::CancelOrders { ids, .. } if ids == &["o1".to_string()])
            ),
            "{commands:?}"
        );
        assert!(
            !commands
                .iter()
                .any(|c| matches!(c, Command::CancelOrdersWithSymbols { .. }))
        );
        drop(commands);
        assert_eq!(port.placements(), vec![(100.0, 1.0), (101.0, 1.0)]);
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_chase_with_no_market_data_says_so_once_and_a_ticking_one_does_not() {
    local(async {
        let port = FakePort::new("blofin");
        port.accept_placements();
        let (_factory, _cx) = start(&port, BUY_ONE);
        settle(1100).await;
        for _ in 0..3 {
            settle(20_000).await;
            port.set_ticker(100.0, 100.5);
        }
        assert!(
            warnings(&port)
                .iter()
                .all(|text| !text.contains("no market data"))
        );
        settle(100_000).await;
        let told = warnings(&port)
            .iter()
            .filter(|text| text.contains("no market data"))
            .count();
        assert_eq!(told, 1);
    })
    .await;
}

const CLOSE_ONE: &str =
    r#"{"symbol":"BTCUSDT","size":1,"side":"buy","maxAttempts":10,"delay":0,"reduceOnly":true}"#;

#[tokio::test(start_paused = true)]
async fn a_chase_that_opens_waits_for_live_updates_and_one_that_closes_goes_on() {
    local(async {
        for (payload, moves) in [(BUY_ONE, false), (CLOSE_ONE, true)] {
            let port = FakePort::new("bybit");
            port.accept_placements();
            port.store.borrow_mut().positions.push(Position {
                side: PositionSide::Short,
                ..long(5.0)
            });
            let (_factory, _cx) = start(&port, payload);
            settle(1_100).await;
            let missing = |stale| {
                port.store.borrow_mut().loaded = Some(safe_cex_engine::model::Loaded {
                    orders: true,
                    orders_stale: stale,
                    ..Default::default()
                });
            };
            missing(true);
            settle(31_000).await;
            port.set_ticker(101.0, 101.5);
            settle(2_000).await;
            assert_eq!(port.placements().len(), 1 + usize::from(moves), "{payload}");
            let paused = |port: &FakePort| {
                (warnings(port).iter())
                    .filter(|text| text.contains("is paused"))
                    .count()
            };
            assert_eq!(paused(&port), usize::from(!moves));
            missing(false);
            settle(2_000).await;
            assert_eq!(port.placements().len(), 2, "it follows the price again");
            assert_eq!(paused(&port), usize::from(!moves));
        }
    })
    .await;
}

/// The price connection is down while the lock says so; BTCUSDT was quoted at 1.
fn price_link(port: &FakePort, state: PriceState) -> Arc<Mutex<PriceState>> {
    let state = Arc::new(Mutex::new(state));
    let link = state.clone();
    let mut store = port.store.borrow_mut();
    store.price_link = PriceLink::new(move || *link.lock().unwrap());
    store.quoted_at.insert("BTCUSDT".into(), 1.0);
    state
}

fn pauses(port: &FakePort) -> usize {
    (warnings(port).iter())
        .filter(|text| text.contains("is paused"))
        .count()
}

/// TEAL-1577: only the connection that brings prices is down; the account's updates are current.
#[tokio::test(start_paused = true)]
async fn a_chase_that_opens_waits_for_a_current_price_and_one_that_closes_goes_on() {
    local(async {
        for (payload, moves) in [(BUY_ONE, false), (CLOSE_ONE, true)] {
            let port = FakePort::new("bybit");
            port.accept_placements();
            port.store.borrow_mut().positions.push(Position {
                side: PositionSide::Short,
                ..long(5.0)
            });
            let link = price_link(&port, PriceState::Up);
            let (_factory, _cx) = start(&port, payload);
            settle(1_100).await;
            assert_eq!(
                port.placements().len(),
                1,
                "a quiet price is not an old one"
            );
            *link.lock().unwrap() = PriceState::Down;
            port.set_ticker(101.0, 101.5);
            settle(5_000).await;
            assert_eq!(port.placements().len(), 1 + usize::from(moves), "{payload}");
            assert_eq!(pauses(&port), 0, "not told before 30 seconds");
            settle(28_000).await;
            assert_eq!(pauses(&port), usize::from(!moves));
            *link.lock().unwrap() = PriceState::Up;
            settle(2_000).await;
            assert_eq!(port.placements().len(), 2, "it follows the price again");
            assert_eq!(port.placements()[1], (101.0, 1.0));
            let told = warnings(&port).join("\n");
            assert_eq!(told.contains("no current price"), !moves, "{told}");
            assert_eq!(told.contains("its price is current again"), !moves);
            assert!(!told.contains("live updates"), "the account has them");
        }
    })
    .await;
}

/// The venue drops a chase's new order, and a fill of it arrives while the chase waits: the rest
/// goes out at most a second after the price is back, one tick further as after any such drop.
/// The price itself need not change.
#[tokio::test(start_paused = true)]
async fn a_new_order_dropped_during_a_wait_is_replaced_with_what_is_left() {
    local(async {
        let port = FakePort::new("bybit");
        port.accept_placements();
        let link = price_link(&port, PriceState::Up);
        let (_factory, _cx) = start(&port, BUY_ONE);
        settle(1_100).await;
        *link.lock().unwrap() = PriceState::Down;
        port.update_order("o1", |order| order.status = OrderStatus::Canceled);
        settle(5_000).await;
        port.update_order("o1", |order| (order.filled, order.remaining) = (0.4, 0.6));
        settle(5_000).await;
        assert_eq!(port.placements().len(), 1);
        *link.lock().unwrap() = PriceState::Up;
        let back = tokio::time::Instant::now();
        while port.placements().len() == 1 && back.elapsed() < Duration::from_secs(60) {
            settle(10).await;
        }
        assert_eq!(port.placements(), [(100.0, 1.0), (99.5, 0.6)]);
        let took = back.elapsed();
        assert!(took <= Duration::from_millis(1_050), "{took:?}");
        settle(2_000).await;
        assert!(port.completes().is_empty() && port.placements().len() == 2);
        port.update_order("o2", |order| {
            (order.status, order.filled, order.remaining) = (OrderStatus::Closed, 0.6, 0.0);
        });
        settle(2_000).await;
        assert_eq!(port.placements().len(), 2);
        assert_eq!(port.completes().len(), 1, "0.4 and 0.6 are all of it");
    })
    .await;
}

/// The trader, or another device, cancels the chase's order while the price is old: the chase ends
/// then, and nothing more goes out when the price is back. Also where no price moved since the
/// order was placed, so that the chase never looked at it before.
#[tokio::test(start_paused = true)]
async fn an_order_the_trader_cancels_during_a_wait_ends_the_chase() {
    for (looked_at, filled) in [(true, 0.0), (false, 0.0), (false, 0.4)] {
        local(async {
            let port = FakePort::new("bybit");
            port.accept_placements();
            let link = price_link(&port, PriceState::Up);
            let (_factory, _cx) = start(&port, BUY_ONE);
            settle(1_100).await;
            if looked_at {
                port.set_ticker(99.0, 101.0);
                settle(1_500).await;
            }
            *link.lock().unwrap() = PriceState::Down;
            settle(10_000).await;
            assert!(port.completes().is_empty());
            port.update_order("o1", |order| {
                order.status = OrderStatus::Canceled;
                (order.filled, order.remaining) = (filled, 1.0 - filled);
            });
            settle(2_000).await;
            assert_eq!(
                port.completes()[0]["stopReason"],
                "Its order was cancelled outside the chase",
                "the price is still old"
            );
            *link.lock().unwrap() = PriceState::Up;
            port.set_ticker(98.0, 99.0);
            settle(60_000).await;
            assert_eq!(port.placements().len(), 1, "{looked_at} {filled}");
        })
        .await;
    }
}

/// TEAL-1577: a new connection counts for a symbol only once it has brought that symbol's price.
#[tokio::test(start_paused = true)]
async fn a_chase_that_waited_out_a_drop_goes_on_exactly_once() {
    local(async {
        let port = FakePort::new("bybit");
        port.accept_placements();
        let link = price_link(&port, PriceState::Down);
        // It ended with its connection.
        let ended = [("BTCUSDT".to_owned(), f64::NEG_INFINITY)];
        port.store.borrow_mut().quoted_at.extend(ended);
        let (_factory, _cx) = start(&port, BUY_ONE);
        settle(10_000).await;
        assert_eq!(port.placements().len(), 0);
        *link.lock().unwrap() = PriceState::Up;
        settle(10_000).await;
        assert_eq!(
            port.placements().len(),
            0,
            "connected, but no price for it yet"
        );
        let quoted = ("BTCUSDT".to_owned(), 60.0);
        port.store.borrow_mut().quoted_at.extend([quoted]);
        settle(60_000).await;
        assert_eq!(port.placements(), [(100.0, 1.0)], "it goes on, once");
        assert_eq!(pauses(&port), 0);
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_symbol_that_never_had_a_price_is_waited_for() {
    local(async {
        let port = FakePort::new("bybit");
        port.accept_placements();
        let _link = price_link(&port, PriceState::Up);
        port.store.borrow_mut().quoted_at.clear();
        let (_factory, _cx) = start(&port, BUY_ONE);
        settle(10_000).await;
        assert_eq!(port.placements().len(), 0);
        let quoted = ("BTCUSDT".to_owned(), 60.0);
        port.store.borrow_mut().quoted_at.extend([quoted]);
        settle(1_000).await;
        assert_eq!(port.placements().len(), 1);
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_chase_keeps_its_row_until_its_completion_is_out() {
    local(async {
        let port = FakePort::new("hyperliquid");
        port.accept_placements();
        let (factory, _cx) = start(&port, BUY_ONE);
        settle(1100).await;
        *port.unanswered.borrow_mut() =
            Some(Box::new(|command| matches!(command, Command::Query { .. })));
        let id = factory.book().active_chasers()[0].id.clone();
        factory.book().remove(&id);
        // Past the page's 3 s for a row gone alone, with the fills read still out.
        settle(5_000).await;
        assert!(port.completes().is_empty());
        assert_eq!(factory.book().active_chasers().len(), 1);
        settle(20_000).await;
        assert_eq!(port.completes().len(), 1);
        assert!(factory.book().active_chasers().is_empty());
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_refused_key_ends_the_chase_on_its_first_placement() {
    local(async {
        let port = FakePort::new("hyperliquid");
        let tries = Rc::new(std::cell::Cell::new(0));
        let seen = tries.clone();
        *port.responder.borrow_mut() = Box::new(move |command| match command {
            Command::PlaceOrders { .. } => {
                seen.set(seen.get() + 1);
                Err(VenueError::new("User or API Wallet does not exist")
                    .kind(ErrorKind::AuthInvalid)
                    .outcome(Outcome::NotSent))
            }
            _ => Ok("[]".into()),
        });
        let (factory, _cx) = start(&port, BUY_ONE);
        settle(30_000).await;
        assert_eq!(tries.get(), 1);
        assert!(
            port.errors()
                .iter()
                .any(|error| error.contains("does not exist"))
        );
        assert_eq!(port.completes().len(), 1);
        assert!(
            factory
                .book()
                .active_chasers()
                .iter()
                .all(|chaser| chaser.is_stopped)
        );
    })
    .await;
}

/// Counts placements while answering each with `error`.
fn refuse_placements(port: &FakePort, error: VenueError) -> Rc<Cell<u32>> {
    let tries = Rc::new(Cell::new(0));
    let seen = tries.clone();
    *port.responder.borrow_mut() = Box::new(move |command| match command {
        Command::PlaceOrders { .. } => {
            seen.set(seen.get() + 1);
            Err(error.clone())
        }
        _ => Ok("[]".into()),
    });
    tries
}

#[tokio::test(start_paused = true)]
async fn a_placement_below_the_minimum_ends_the_chase_with_the_engines_reason() {
    // PARITY-EXCEPTION: TS ChaserOrderManager.ts:31-40 words every invalidInput refusal
    // "The venue refused the order"; the engine refused this one before sending.
    local(async {
        let port = FakePort::new("bybit");
        let reason = "Order size 0.0003 BTC is below Bybit's minimum of 0.001 BTC.";
        let tries = refuse_placements(
            &port,
            safe_cex_engine::order_minimum::refused(reason.to_owned()),
        );
        let (_factory, _cx) = start(&port, BUY_ONE);
        settle(30_000).await;
        assert_eq!(tries.get(), 1);
        assert_eq!(
            port.errors(),
            [format!(r#""Chaser for BTCUSDT stopped: {reason}""#)]
        );
        let completes = port.completes();
        assert_eq!(completes.len(), 1);
        assert_eq!(completes[0]["stopReason"], reason);
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn an_unsent_key_refusal_still_names_the_key() {
    // Only order refusals take the engine's text; a refused key keeps its own reason.
    for kind in [ErrorKind::AuthInvalid, ErrorKind::AuthPermission] {
        local(async {
            let port = FakePort::new("bybit");
            refuse_placements(
                &port,
                VenueError::new("Signature check failed")
                    .kind(kind)
                    .outcome(Outcome::NotSent),
            );
            let (_factory, _cx) = start(&port, BUY_ONE);
            settle(30_000).await;
            assert_eq!(
                port.errors(),
                [r#""Chaser for BTCUSDT stopped: the venue refused this account's key: Signature check failed""#],
                "{kind:?}"
            );
            assert_eq!(
                port.completes()[0]["stopReason"],
                "The venue refused this account's key",
                "{kind:?}"
            );
        })
        .await;
    }
}

#[tokio::test(start_paused = true)]
async fn a_reduce_only_refused_for_position_ends_the_chase_on_its_first_placement() {
    local(async {
        let port = FakePort::new("bitget");
        let tries = refuse_placements(
            &port,
            VenueError::new("Not enough position is available")
                .kind(ErrorKind::InvalidInput)
                .outcome(Outcome::Rejected),
        );
        let (factory, _cx) = start(&port, BUY_ONE);
        settle(30_000).await;
        assert_eq!(tries.get(), 1);
        assert_eq!(
            port.errors(),
            [r#""Chaser for BTCUSDT stopped: the venue refused the order: Not enough position is available""#]
        );
        assert_eq!(port.completes().len(), 1);
        assert!(
            factory
                .book()
                .active_chasers()
                .iter()
                .all(|chaser| chaser.is_stopped)
        );
    })
    .await;
}

// The engine's reduce-only refusal reads `Rejected`, yet ends the chase like the venue
// text above did (Binance -2022 and Bybit 110017 were InvalidInput before #3917).
#[tokio::test(start_paused = true)]
async fn the_engine_reduce_only_refusal_ends_the_chase_on_its_first_placement() {
    local(async {
        let port = FakePort::new("binance");
        let tries = refuse_placements(
            &port,
            VenueError::reduce_only_refused("ReduceOnly Order is rejected.").venue_code("-2022"),
        );
        let (factory, _cx) = start(&port, BUY_ONE);
        settle(30_000).await;
        assert_eq!(tries.get(), 1);
        assert_eq!(port.completes().len(), 1);
        assert!(
            factory
                .book()
                .active_chasers()
                .iter()
                .all(|chaser| chaser.is_stopped)
        );
    })
    .await;
}

// Bybit's batch path wraps the same reason; the chase still settles on its first placement.
#[tokio::test(start_paused = true)]
async fn a_wrapped_engine_reduce_only_refusal_ends_the_chase_on_its_first_placement() {
    local(async {
        let port = FakePort::new("bybit");
        let mut error =
            VenueError::reduce_only_refused("Reduce-only rule not satisfied").venue_code("110017");
        error.message = format!(
            "Failed to place batch orders: {}",
            safe_cex_engine::error::REDUCE_ONLY_REFUSED
        );
        let tries = refuse_placements(&port, error);
        let _chase = start(&port, BUY_ONE);
        settle(30_000).await;
        assert_eq!(tries.get(), 1);
        assert_eq!(port.completes().len(), 1);
    })
    .await;
}

/// A TWAP asks for this, so that it starts no further chase.
#[tokio::test(start_paused = true)]
async fn a_chase_tells_that_the_account_setup_refused_it() {
    for setup in [true, false] {
        local(async {
            let port = FakePort::new("hyperliquid");
            let refusal = VenueError::new("refused")
                .kind(ErrorKind::InvalidInput)
                .outcome(Outcome::NotSent);
            let refusal = if setup {
                refusal.cause_code(safe_cex_engine::ErrorCause::AccountSetup)
            } else {
                refusal
            };
            let tries = refuse_placements(&port, refusal);
            let (factory, _cx) = start(&port, BUY_ONE);
            let id = factory.book().active_chasers()[0].id.clone();
            settle(30_000).await;
            assert_eq!(tries.get(), 1);
            let progress = factory.book().progress(&id).unwrap();
            assert!(progress.ended);
            assert_eq!(progress.account_refused, setup);
        })
        .await;
    }
}

#[tokio::test(start_paused = true)]
async fn an_unaffordable_or_unsupported_order_is_placed_once() {
    for kind in [ErrorKind::InsufficientBalance, ErrorKind::Unsupported] {
        local(async {
            let port = FakePort::new("bitget");
            let tries = refuse_placements(
                &port,
                VenueError::new("refused")
                    .kind(kind)
                    .outcome(Outcome::Rejected),
            );
            let _chase = start(&port, BUY_ONE);
            settle(30_000).await;
            assert_eq!(tries.get(), 1, "{kind:?}");
            assert_eq!(port.errors().len(), 1, "{kind:?}: {:?}", port.errors());
        })
        .await;
    }
}

/// Binance GTX_ORDER_REJECT, as its code table classifies it: a post-only cross
/// is the routine re-price, so it retries to Binance's 20-try bound.
#[tokio::test(start_paused = true)]
async fn a_binance_post_only_cross_retries_to_its_bound() {
    local(async {
        let port = FakePort::new("binance");
        let tries = refuse_placements(
            &port,
            VenueError::new("Due to the order could not be executed as maker, the Post Only order will be rejected.")
                .kind(ErrorKind::Rejected)
                .outcome(Outcome::Rejected)
                .venue_code("-5022"),
        );
        let _chase = start(&port, BUY_ONE);
        settle(30_000).await;
        assert_eq!(tries.get(), 19);
        assert_eq!(port.errors().len(), 1, "{:?}", port.errors());
        assert!(port.errors()[0].contains("after 20 tries"), "{:?}", port.errors());
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_full_phemex_trading_table_stops_placement_without_retry() {
    local(async {
        let port = FakePort::new("phemex");
        let message = "Too many requests are in progress for Phemex trading. Your request was not sent. Try again shortly.";
        let tries = refuse_placements(
            &port,
            VenueError::new(message)
                .kind(ErrorKind::RateLimited)
                .outcome(Outcome::NotSent)
                .cause_code(ErrorCause::PhemexTradingCapacity),
        );
        let _chase = start(&port, BUY_ONE);
        settle(30_000).await;
        assert_eq!(tries.get(), 1);
        assert_eq!(port.completes().len(), 1);
        assert!(port.errors().is_empty());
        assert_eq!(
            warnings(&port),
            [format!(r#""Chaser for BTCUSDT stopped: {message}""#)]
        );
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn an_order_our_own_proxy_refused_is_not_placed_again() {
    local(async {
        let port = FakePort::new("okx");
        let tries = refuse_placements(
            &port,
            VenueError::proxy_authorization().outcome(Outcome::NotSent),
        );
        let _chase = start(&port, BUY_ONE);
        settle(30_000).await;
        assert_eq!(tries.get(), 1);
        assert_eq!(port.completes().len(), 1);
        assert_eq!(port.errors().len(), 1, "{:?}", port.errors());
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_delayed_capacity_refusal_preserves_the_users_stop() {
    local(async {
        let port = FakePort::new("phemex");
        port.place_answer_ms.set(2_000);
        let tries = refuse_placements(
            &port,
            VenueError::new("Phemex trading is busy")
                .kind(ErrorKind::RateLimited)
                .outcome(Outcome::NotSent)
                .cause_code(ErrorCause::PhemexTradingCapacity),
        );
        let (factory, cx) = start(&port, BUY_ONE);
        settle(500).await;
        let id = stop(&factory, &cx);
        settle(2_000).await;
        assert_eq!(tries.get(), 1);
        assert!(warnings(&port).is_empty());
        assert_eq!(port.completes()[0]["stopReason"], "User cancelled");
        let progress = factory.book().progress(&id).unwrap();
        assert!(progress.ended);
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_passing_placement_failure_is_still_retried() {
    for kind in [
        ErrorKind::RateLimited,
        ErrorKind::Timeout,
        ErrorKind::Network,
        ErrorKind::Rejected,
    ] {
        local(async {
            let port = FakePort::new("bitget");
            let tries = refuse_placements(
                &port,
                VenueError::new("try again")
                    .kind(kind)
                    .outcome(Outcome::NotSent),
            );
            let _chase = start(&port, BUY_ONE);
            settle(30_000).await;
            assert_eq!(tries.get(), 9, "{kind:?}");
            assert_eq!(
                port.errors(),
                [r#""Chaser failed to place orders after 10 tries: try again""#],
                "{kind:?}"
            );
        })
        .await;
    }
}

#[tokio::test(start_paused = true)]
async fn a_refused_requote_cancel_stops_the_chase_visibly_and_places_nothing_more() {
    local(async {
        let port = FakePort::new("bybit");
        port.accept_placements();
        let (factory, _cx) = start(&port, BUY_ONE);
        settle(1100).await;
        port.refuse_cancels();
        port.set_ticker(101.0, 101.5);
        settle(200).await;
        assert_eq!(
            port.placements().len(),
            1,
            "no replacement over a live order"
        );
        assert!(!port.errors().is_empty());
        let completes = port.completes();
        assert_eq!(completes.len(), 1);
        assert_eq!(completes[0]["stopReason"], "Failed to cancel orders");
        assert!(
            factory
                .book()
                .active_chasers()
                .iter()
                .all(|chaser| chaser.is_stopped)
        );
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_refused_cancel_on_stop_says_the_order_may_still_be_open() {
    local(async {
        let port = FakePort::new("bybit");
        port.accept_placements();
        let (factory, cx) = start(&port, BUY_ONE);
        settle(1100).await;
        port.refuse_cancels();
        let id = factory.book().active_chasers()[0].id.clone();
        factory
            .handle(
                "chaser:terminate",
                &serde_json::to_string(&id).unwrap(),
                &cx,
            )
            .unwrap();
        settle(10).await;
        assert!(
            port.errors().iter().any(|e| e.contains("o1")
                && e.contains("couldn’t confirm cancellation")
                && e.to_ascii_lowercase().contains("open orders")
                && e.contains("Cancel it from your open orders.")),
            "{:?}",
            port.errors()
        );
    })
    .await;
}

fn cancels_seen(port: &FakePort) -> usize {
    port.commands
        .borrow()
        .iter()
        .filter(|command| {
            matches!(
                command,
                Command::CancelOrders { .. } | Command::CancelOrdersWithSymbols { .. }
            )
        })
        .count()
}

fn warnings(port: &FakePort) -> Vec<String> {
    port.emitted
        .borrow()
        .iter()
        .filter(|(op, _)| op == "warning")
        .map(|(_, data)| data.clone())
        .collect()
}

fn completions(port: &FakePort) -> usize {
    port.emitted
        .borrow()
        .iter()
        .filter(|(op, _)| op == "chaser:complete")
        .count()
}

/// Cancels fail with `error` until `open` says the link is back.
fn cancels_fail_until(port: &FakePort, error: VenueError) -> Rc<Cell<bool>> {
    let open = Rc::new(Cell::new(false));
    let flag = open.clone();
    let mut inner = std::mem::replace(
        &mut *port.responder.borrow_mut(),
        Box::new(|_| Ok("[]".into())),
    );
    *port.responder.borrow_mut() = Box::new(move |command| match command {
        Command::CancelOrders { .. } | Command::CancelOrdersWithSymbols { .. } if !flag.get() => {
            Err(error.clone())
        }
        other => inner(other),
    });
    open
}

fn stop(factory: &ChaserFactory, cx: &AlgoCx) -> String {
    let id = factory.book().active_chasers()[0].id.clone();
    factory
        .handle("chaser:terminate", &serde_json::to_string(&id).unwrap(), cx)
        .unwrap();
    id
}

fn transport_down() -> VenueError {
    VenueError::new("HTTP transport request failed").kind(ErrorKind::Network)
}

#[tokio::test(start_paused = true)]
async fn a_stop_keeps_cancelling_through_an_outage_past_60_s_and_the_row_stays_until_then() {
    local(async {
        let port = FakePort::new("bybit");
        accept_with_fills(&port, Ok("[]"));
        let (factory, cx) = start(&port, BUY_ONE);
        settle(1100).await;
        let online = cancels_fail_until(&port, transport_down());
        stop(&factory, &cx);
        settle(90_000).await;
        let rows = factory.book().active_chasers();
        assert_eq!(rows.len(), 1, "the row stays while its order may be live");
        assert!(rows[0].is_stopped);
        assert!(
            rows[0].stop_reason.contains("retrying")
                && rows[0]
                    .stop_reason
                    .to_ascii_lowercase()
                    .contains("open orders")
                && rows[0]
                    .stop_reason
                    .contains("Cancel it from your open orders."),
            "{}",
            rows[0].stop_reason
        );
        assert!(cancels_seen(&port) > 5);
        assert!(port.errors().is_empty(), "{:?}", port.errors());
        assert_eq!(completions(&port), 0);
        assert_eq!(
            warnings(&port).len(),
            1,
            "one retrying state: {:?}",
            warnings(&port)
        );
        assert!(
            warnings(&port)[0]
                .to_ascii_lowercase()
                .contains("open orders")
                && warnings(&port)[0].contains("Cancel it from your open orders."),
            "{:?}",
            warnings(&port)
        );
        online.set(true);
        settle(10_000).await;
        assert!(factory.book().active_chasers().is_empty());
        assert_eq!(completions(&port), 1);
        assert!(
            warnings(&port)
                .last()
                .unwrap()
                .contains("is cancelled; nothing filled")
        );
        let done = cancels_seen(&port);
        settle(60_000).await;
        assert_eq!(cancels_seen(&port), done);
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn an_unavailable_signing_provider_is_retried_too() {
    local(async {
        let port = FakePort::new("bybit");
        port.accept_placements();
        let (factory, cx) = start(&port, BUY_ONE);
        settle(1100).await;
        let online = cancels_fail_until(
            &port,
            VenueError::new("Signing provider is unavailable")
                .kind(ErrorKind::Internal)
                .outcome(Outcome::NotSent),
        );
        stop(&factory, &cx);
        settle(30_000).await;
        assert_eq!(factory.book().active_chasers().len(), 1);
        assert!(port.errors().is_empty(), "{:?}", port.errors());
        online.set(true);
        settle(10_000).await;
        assert!(factory.book().active_chasers().is_empty());
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn traffic_returning_retries_within_about_a_second() {
    local(async {
        let port = FakePort::new("bybit");
        port.accept_placements();
        let (factory, cx) = start(&port, BUY_ONE);
        settle(1100).await;
        let online = cancels_fail_until(&port, transport_down());
        stop(&factory, &cx);
        settle(60_000).await;
        online.set(true);
        port.set_ticker(100.0, 100.5);
        settle(1_100).await;
        assert!(factory.book().active_chasers().is_empty());
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn an_order_that_fills_during_the_retries_ends_them_and_says_filled() {
    local(async {
        let port = FakePort::new("bybit");
        port.accept_placements();
        let (factory, cx) = start(&port, BUY_ONE);
        settle(1100).await;
        cancels_fail_until(&port, transport_down());
        stop(&factory, &cx);
        settle(5_000).await;
        port.update_order("o1", |order| {
            order.filled = 1.0;
            order.status = OrderStatus::Closed;
        });
        settle(11_000).await;
        assert!(factory.book().active_chasers().is_empty());
        assert!(
            warnings(&port).last().unwrap().contains("filled"),
            "{:?}",
            warnings(&port)
        );
        assert_eq!(completions(&port), 1);
        assert!(port.errors().is_empty(), "{:?}", port.errors());
    })
    .await;
}

/// The venue filled the order during the outage; the store has not caught up,
/// and the venue answers the cancel as done (Bybit 110001).
#[tokio::test(start_paused = true)]
async fn a_retried_stop_whose_order_filled_offline_says_filled_once() {
    local(async {
        let port = FakePort::new("bybit");
        accept_with_fills(&port, Ok(r#"[{"orderId":"o1","qty":1}]"#));
        let (factory, cx) = start(&port, BUY_ONE);
        settle(1100).await;
        let online = cancels_fail_until(&port, transport_down());
        stop(&factory, &cx);
        settle(30_000).await;
        online.set(true);
        settle(10_000).await;
        assert!(factory.book().active_chasers().is_empty());
        let warnings = warnings(&port);
        assert_eq!(warnings.len(), 2, "{warnings:?}");
        assert!(
            warnings[1].contains("o1") && warnings[1].contains("filled 1 before its cancel"),
            "{warnings:?}"
        );
        assert!(port.errors().is_empty(), "{:?}", port.errors());
        let [complete] = port.completes().try_into().unwrap();
        assert_eq!(complete["filled"], 1.0);
        assert_eq!(complete["outcomeTold"], true);
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_retried_stop_that_cancelled_says_so_from_the_fills() {
    for (fills, end) in [
        (Ok("[]"), "is cancelled; nothing filled"),
        (Err("fills unavailable"), "its fills could not be read"),
    ] {
        local(async {
            let port = FakePort::new("bybit");
            accept_with_fills(&port, fills);
            let (factory, cx) = start(&port, BUY_ONE);
            settle(1100).await;
            let online = cancels_fail_until(&port, transport_down());
            stop(&factory, &cx);
            settle(30_000).await;
            online.set(true);
            settle(10_000).await;
            let warnings = warnings(&port);
            assert_eq!(warnings.len(), 2, "{warnings:?}");
            assert!(warnings[1].contains(end), "{warnings:?}");
            let [complete] = port.completes().try_into().unwrap();
            assert_eq!(complete["filled"], 0.0);
            assert_eq!(complete["outcomeTold"], true);
        })
        .await;
    }
}

#[tokio::test(start_paused = true)]
async fn a_retried_stop_the_venue_refuses_because_it_filled_says_filled() {
    local(async {
        let port = FakePort::new("binance");
        accept_with_fills(&port, Ok(r#"[{"orderId":"o1","qty":1}]"#));
        let (factory, cx) = start(&port, BUY_ONE);
        settle(1100).await;
        let online = Rc::new(Cell::new(false));
        let flag = online.clone();
        let mut inner = std::mem::replace(
            &mut *port.responder.borrow_mut(),
            Box::new(|_| Ok("[]".into())),
        );
        *port.responder.borrow_mut() = Box::new(move |command| match command {
            Command::CancelOrders { .. } | Command::CancelOrdersWithSymbols { .. } => {
                Err(if flag.get() {
                    VenueError::new("Unknown order sent.")
                        .kind(ErrorKind::Rejected)
                        .outcome(Outcome::Rejected)
                } else {
                    transport_down()
                })
            }
            other => inner(other),
        });
        stop(&factory, &cx);
        settle(30_000).await;
        online.set(true);
        settle(10_000).await;
        assert!(factory.book().active_chasers().is_empty());
        assert!(port.errors().is_empty(), "{:?}", port.errors());
        let warnings = warnings(&port);
        assert!(
            warnings
                .last()
                .unwrap()
                .contains("filled 1 before its cancel"),
            "{warnings:?}"
        );
        assert_eq!(port.completes()[0]["outcomeTold"], true);
    })
    .await;
}

/// Hyperliquid proves a gone order filled from its final status and rejects the cancel
/// `ORDER_GONE` with a NotSent row (TEAL-1262): the chase reads that as the venue's answer
/// and says it filled, never that the order may still be open.
#[tokio::test(start_paused = true)]
async fn a_stop_whose_order_filled_before_the_cancel_says_filled() {
    use safe_cex_engine::write_plan::{Element, ElementOutcome, ElementOutcomes, ElementResult};
    local(async {
        let port = FakePort::new("hyperliquid");
        accept_with_fills(&port, Ok(r#"[{"orderId":"o1","qty":0.5}]"#));
        let (factory, cx) = start(&port, BUY_ONE);
        settle(1100).await;
        let mut inner = std::mem::replace(
            &mut *port.responder.borrow_mut(),
            Box::new(|_| Ok("[]".into())),
        );
        *port.responder.borrow_mut() = Box::new(move |command| match command {
            Command::CancelOrders { .. } | Command::CancelOrdersWithSymbols { .. } => {
                let mut error = VenueError::new(
                    "Your BTCUSDT order had already filled (0.5 of 0.5) before the cancel, so it was not cancelled.",
                )
                .kind(ErrorKind::Rejected)
                .outcome(Outcome::Rejected);
                error.cause_code = Some(ErrorCause::OrderGone);
                let row = ElementResult::NotSent {
                    error: Some(Box::new(error.clone())),
                };
                error.elements = Some(Box::new(ElementOutcomes(vec![ElementOutcome {
                    element: Element {
                        index: 0,
                        client_order_id: None,
                        role: None,
                    },
                    result: row,
                }])));
                Err(error)
            }
            other => inner(other),
        });
        stop(&factory, &cx);
        settle(10_000).await;
        assert!(factory.book().active_chasers().is_empty());
        assert!(port.errors().is_empty(), "{:?}", port.errors());
        let warnings = warnings(&port);
        assert!(
            warnings
                .last()
                .is_some_and(|warning| warning.contains("filled 0.5 before its cancel")),
            "{warnings:?}"
        );
    })
    .await;
}

#[test]
fn a_retrying_warning_and_the_message_that_ends_it_name_the_same_order() {
    let retry = "Chaser stopped, but BTCUSDT order 71b464ec is still open: Signing provider is unavailable. Retrying the cancel";
    assert_eq!(safe_cex_chaser::retrying_order(retry), Some("71b464ec"));
    assert_eq!(
        safe_cex_chaser::retrying_order("Chaser stopped: BTCUSDT order o1 is now cancelled"),
        None
    );
    for (message, ids) in [
        (
            "Chaser stopped: BTCUSDT order 71b464ec is now cancelled",
            vec!["71b464ec"],
        ),
        (
            "Chaser stopped: BTCUSDT order o1 filled 1 before its cancel got through",
            vec!["o1"],
        ),
        (
            "Chase couldn’t confirm cancellation of BTCUSDT order o1, o2: refused; it may still be open",
            vec!["o1", "o2"],
        ),
        (
            "Chase couldn’t confirm cancellation of BTCUSDT order o1: refused",
            vec!["o1"],
        ),
        // Rule 5 (Sam, 2026-11-20): retained old notices still retire the warning.
        (
            "Chaser could not cancel BTCUSDT order o1, o2: refused; it may still be open",
            vec!["o1", "o2"],
        ),
        (retry, vec![]),
        ("Chase on BTCUSDT stopped with nothing filled.", vec![]),
    ] {
        assert_eq!(safe_cex_chaser::settled_orders(message), ids, "{message}");
    }
}

/// Hosted, a long drop: something else cancelled the order (the dispose's own
/// try, or the venue) while the cancel was retried, and nothing filled.
#[tokio::test(start_paused = true)]
async fn an_order_found_cancelled_while_its_cancel_retries_says_cancelled_nothing_filled() {
    for found in ["row", "refusal"] {
        local(async {
            let port = FakePort::new("bybit");
            accept_with_fills(&port, Ok("[]"));
            let (factory, cx) = start(&port, BUY_ONE);
            settle(1100).await;
            let online = cancels_fail_until(&port, transport_down());
            stop(&factory, &cx);
            settle(30_000).await;
            if found == "row" {
                port.update_order("o1", |order| order.status = OrderStatus::Canceled);
            } else {
                let mut inner = std::mem::replace(
                    &mut *port.responder.borrow_mut(),
                    Box::new(|_| Ok("[]".into())),
                );
                *port.responder.borrow_mut() = Box::new(move |command| {
                    if is_cancel(command) {
                        Err(VenueError::new("Order does not exist")
                            .kind(ErrorKind::Rejected)
                            .outcome(Outcome::Rejected))
                    } else {
                        inner(command)
                    }
                });
                online.set(true);
                // The reconnect's reconcile shows it gone, and the venue refuses its cancel.
                port.store
                    .borrow_mut()
                    .orders
                    .iter_mut()
                    .for_each(|order| order.status = OrderStatus::Canceled);
            }
            settle(15_000).await;
            let warnings = warnings(&port);
            assert_eq!(warnings.len(), 2, "{found}: {warnings:?}");
            assert_eq!(
                warnings[1], "\"Chaser stopped: BTCUSDT order o1 is cancelled; nothing filled\"",
                "{found}"
            );
            assert!(port.errors().is_empty(), "{found}: {:?}", port.errors());
            let [complete] = port.completes().try_into().unwrap();
            assert_eq!(
                complete["stopReason"], "User cancelled; order o1 is cancelled, nothing filled",
                "{found}"
            );
        })
        .await;
    }
}

#[tokio::test(start_paused = true)]
async fn the_retries_end_at_their_bound_with_a_final_message() {
    local(async {
        let port = FakePort::new("bybit");
        port.accept_placements();
        let (factory, cx) = start(&port, BUY_ONE);
        settle(1100).await;
        cancels_fail_until(&port, transport_down());
        stop(&factory, &cx);
        settle(590_000).await;
        assert!(port.errors().is_empty());
        settle(30_000).await;
        assert!(factory.book().active_chasers().is_empty());
        assert!(
            port.errors()
                .iter()
                .any(|e| e.contains("couldn’t confirm cancellation"))
        );
        assert_eq!(completions(&port), 1);
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_definite_refusal_after_retries_stays_final() {
    local(async {
        let port = FakePort::new("bybit");
        port.accept_placements();
        let (factory, cx) = start(&port, BUY_ONE);
        settle(1100).await;
        let online = cancels_fail_until(&port, transport_down());
        stop(&factory, &cx);
        settle(5_000).await;
        online.set(true);
        port.refuse_cancels();
        settle(11_000).await;
        let seen = cancels_seen(&port);
        settle(60_000).await;
        assert_eq!(cancels_seen(&port), seen);
        assert!(factory.book().active_chasers().is_empty());
        assert!(
            port.errors()
                .iter()
                .any(|e| e.contains("couldn’t confirm cancellation"))
        );
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_requote_cancel_lost_to_an_outage_stops_the_chase_and_keeps_cancelling() {
    local(async {
        let port = FakePort::new("bybit");
        port.accept_placements();
        let (factory, _cx) = start(&port, BUY_ONE);
        settle(1100).await;
        let online = cancels_fail_until(&port, transport_down());
        port.set_ticker(101.0, 101.5);
        settle(30_000).await;
        let rows = factory.book().active_chasers();
        assert_eq!(rows.len(), 1);
        assert!(rows[0].is_stopped);
        let placements = port
            .commands
            .borrow()
            .iter()
            .filter(|command| matches!(command, Command::PlaceOrders { .. }))
            .count();
        assert_eq!(placements, 1, "nothing more is placed");
        online.set(true);
        settle(10_000).await;
        assert!(factory.book().active_chasers().is_empty());
    })
    .await;
}

/// COSIGNED: the browser that signs went offline, so the requote's cancel could not
/// be sent. The chase says so, in its reason and its warning, and the cancel that
/// gets through once the browser is back ends it.
#[tokio::test(start_paused = true)]
async fn a_requote_with_its_signer_gone_says_the_signer_is_offline() {
    local(async {
        let port = FakePort::new("bybit");
        accept_with_fills(&port, Ok("[]"));
        let (factory, _cx) = start(&port, BUY_ONE);
        settle(1100).await;
        let back = cancels_fail_until(
            &port,
            VenueError::new("Signing provider is unavailable")
                .kind(ErrorKind::Internal)
                .outcome(Outcome::NotSent),
        );
        port.set_ticker(101.0, 101.5);
        settle(5_000).await;
        let rows = factory.book().active_chasers();
        assert!(
            rows[0]
                .stop_reason
                .starts_with(safe_cex_chaser::SIGNER_OFFLINE_STOP_REASON),
            "{}",
            rows[0].stop_reason
        );
        assert!(
            warnings(&port)[0].contains("the browser that signs for this account is offline"),
            "{:?}",
            warnings(&port)
        );
        back.set(true);
        settle(15_000).await;
        let [complete] = port.completes().try_into().unwrap();
        assert_eq!(
            complete["stopReason"],
            format!(
                "{}; order o1 is cancelled, nothing filled",
                safe_cex_chaser::SIGNER_OFFLINE_STOP_REASON
            )
        );
        assert_eq!(port.placements().len(), 1);
    })
    .await;
}

/// The hosted sign fails only after its 15 s: the chaser must wait to hear that.
#[tokio::test(start_paused = true)]
async fn a_requote_cancel_waiting_out_the_sign_timeout_names_the_offline_signer() {
    local(async {
        let port = FakePort::new("bybit");
        accept_with_fills(&port, Ok("[]"));
        let (factory, _cx) = start(&port, BUY_ONE);
        settle(1100).await;
        let back = cancels_fail_until(
            &port,
            VenueError::new("Signing provider is unavailable")
                .kind(ErrorKind::Internal)
                .outcome(Outcome::NotSent),
        );
        port.cancel_answer_ms.set(15_000);
        port.set_ticker(101.0, 101.5);
        // The requote's own cancel, then the stop's first attempt.
        settle(35_000).await;
        let rows = factory.book().active_chasers();
        assert!(
            rows[0]
                .stop_reason
                .starts_with(safe_cex_chaser::SIGNER_OFFLINE_STOP_REASON),
            "{}",
            rows[0].stop_reason
        );
        assert!(
            warnings(&port)[0].contains("the browser that signs for this account is offline"),
            "{:?}",
            warnings(&port)
        );
        // One holder: no cancel goes through and nothing ends until it returns.
        assert_eq!(rows.len(), 1);
        assert_eq!(completions(&port), 0);
        port.cancel_answer_ms.set(0);
        back.set(true);
        settle(30_000).await;
        assert_eq!(completions(&port), 1);
        assert!(
            warnings(&port)
                .last()
                .unwrap()
                .contains("is cancelled; nothing filled"),
            "{:?}",
            warnings(&port)
        );
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_stop_during_the_first_placement_cancels_what_lands_before_completing() {
    local(async {
        let port = FakePort::new("bybit");
        port.accept_placements();
        port.place_answer_ms.set(2_000);
        let (factory, cx) = start(&port, BUY_ONE);
        settle(500).await;
        stop(&factory, &cx);
        settle(100).await;
        assert_eq!(completions(&port), 0, "its order is still on the wire");
        settle(2_000).await;
        assert_eq!(port.cancels(), vec!["o1".to_string()]);
        assert_eq!(completions(&port), 1);
        assert!(factory.book().active_chasers().is_empty());
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_stop_during_a_requote_placement_cancels_what_lands() {
    local(async {
        let port = FakePort::new("bybit");
        port.accept_placements();
        let (factory, cx) = start(&port, BUY_ONE);
        settle(1100).await;
        port.place_answer_ms.set(2_000);
        port.set_ticker(101.0, 101.5);
        settle(500).await;
        assert_eq!(port.cancels(), vec!["o1".to_string()]);
        stop(&factory, &cx);
        settle(2_000).await;
        assert_eq!(port.cancels(), vec!["o1".to_string(), "o2".to_string()]);
        assert_eq!(completions(&port), 1);
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn nuke_and_dispose_wait_for_a_placement_on_the_wire_and_cancel_it() {
    local(async {
        for nuke in [true, false] {
            let port = FakePort::new("bybit");
            port.accept_placements();
            port.place_answer_ms.set(2_000);
            let (factory, _cx) = start(&port, BUY_ONE);
            settle(500).await;
            if nuke {
                factory.book().stop_for_nuke("nuked").await;
            } else {
                factory.book().shutdown("disposed").await;
            }
            assert_eq!(port.placements().len(), 1);
            assert!(
                port.cancels().contains(&"o1".to_string()),
                "landed and cancelled before the sweep went on"
            );
            assert_eq!(completions(&port), 1);
        }
    })
    .await;
}

/// A TWAP whose own outcome is unknown halts its chases without a write (#3355), but a nuke
/// or disposal must still settle an order one of them has on its way (TEAL-1066).
#[tokio::test(start_paused = true)]
async fn a_halted_chases_order_on_its_way_is_cancelled_by_a_nuke_or_disposal() {
    local(async {
        for (halt_first, nuke) in [(true, true), (true, false), (false, true), (false, false)] {
            let port = FakePort::new("bybit");
            port.accept_placements();
            port.place_answer_ms.set(2_000);
            let (factory, _cx) = start(&port, BUY_ONE);
            settle(500).await;
            let book = factory.book();
            let id = book.active_chasers()[0].id.clone();
            let settling = async {
                if nuke {
                    book.stop_for_nuke("nuked").await;
                } else {
                    book.shutdown("disposed").await;
                }
            };
            if halt_first {
                book.halt_keep_order(&id);
                settle(500).await;
                settling.await;
            } else {
                tokio::join!(settling, async {
                    settle(500).await;
                    book.halt_keep_order(&id);
                });
            }
            assert_eq!(port.placements().len(), 1);
            assert_eq!(port.cancels(), ["o1"], "halt first: {halt_first}");
            assert_eq!(completions(&port), 1);
            assert!(book.active_chasers().is_empty());
        }
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_nuke_names_an_order_whose_cancel_was_already_unknown_and_never_resends_it() {
    local(async {
        let port = FakePort::new("bybit");
        port.accept_placements();
        let cx = AlgoCx::new(port.clone(), Scope::new());
        let factory = ChaserFactory::new(cx.clone());
        let book = factory.book();
        let options = serde_json::json!({"symbol":"BTCUSDT","size":1,"side":"buy",
            "maxAttempts":10,"twapId":"t1"});
        let mut options: safe_cex_chaser::ChaserOptions = serde_json::from_value(options).unwrap();
        options.twap_id = Some("t1".into());
        book.start_with_id("slice".into(), options).unwrap();
        settle(1100).await;
        cancels_fail_until(&port, VenueError::new("lost").outcome(Outcome::Unknown));
        // The stopped slice is still reading its final fills when the nuke arrives.
        port.query_answer_ms.set(3_000);
        book.remove("slice");
        settle(100).await;
        assert_eq!(port.cancels(), ["o1"]);
        let cleanup = Rc::new(safe_cex_algos::cleanup::NukeCleanup::new(port.clone()));
        book.stop_for_hosted_nuke("nuked", &cleanup).await;
        assert_eq!(port.cancels(), ["o1"], "an unknown cancel is never resent");
        let left = cleanup.left_open();
        assert_eq!(left.len(), 1, "{left:?}");
        assert_eq!(left[0].id.as_deref(), Some("o1"));
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_halted_chase_names_the_order_that_lands_afterwards_and_leaves_it() {
    local(async {
        let port = FakePort::new("bybit");
        port.accept_placements();
        port.place_answer_ms.set(2_000);
        let (factory, _cx) = start(&port, BUY_ONE);
        settle(500).await;
        let id = factory.book().active_chasers()[0].id.clone();
        factory.book().halt_keep_order(&id);
        settle(5_000).await;
        assert!(port.cancels().is_empty());
        let named: Vec<_> = port
            .emitted
            .borrow()
            .iter()
            .filter(|(op, text)| op == "error" && text.contains("o1"))
            .map(|(_, text)| text.clone())
            .collect();
        assert_eq!(named.len(), 1, "{named:?}");
        assert!(named[0].contains("may still be open"), "{named:?}");
        assert_eq!(completions(&port), 1);
        assert!(factory.book().active_chasers().is_empty());
    })
    .await;
}

/// A chase halted while its order was on its way, that order having since landed. With
/// `finished` the chase has left the book too; otherwise it still reads its final fills.
async fn halted_then_landed(
    port: &Rc<FakePort>,
    finished: bool,
) -> Rc<safe_cex_chaser::ChaserBook> {
    port.accept_placements();
    port.place_answer_ms.set(2_000);
    let (factory, _cx) = start(port, BUY_ONE);
    settle(500).await;
    let book = factory.book();
    if !finished {
        port.query_answer_ms.set(60_000);
    }
    book.halt_keep_order(&book.active_chasers()[0].id);
    settle(5_000).await;
    assert!(port.cancels().is_empty());
    assert_eq!(book.active_chasers().is_empty(), finished);
    book
}

#[tokio::test(start_paused = true)]
async fn an_order_that_landed_after_its_chase_was_halted_is_cancelled_by_a_later_nuke() {
    local(async {
        for (finished, hosted) in [(true, true), (true, false), (false, true), (false, false)] {
            let port = FakePort::new("bybit");
            let book = halted_then_landed(&port, finished).await;
            port.query_answer_ms.set(0);
            let cleanup = Rc::new(safe_cex_algos::cleanup::NukeCleanup::new(port.clone()));
            for _ in 0..2 {
                if hosted {
                    book.stop_for_hosted_nuke("nuked", &cleanup).await;
                } else {
                    book.stop_for_nuke("nuked").await;
                }
            }
            assert_eq!(
                port.cancels(),
                ["o1"],
                "finished {finished}, hosted {hosted}"
            );
            assert!(cleanup.left_open().is_empty(), "{:?}", cleanup.left_open());
        }
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_landed_order_whose_nuke_cancel_is_unknown_is_named_and_not_resent() {
    local(async {
        let port = FakePort::new("bybit");
        let book = halted_then_landed(&port, true).await;
        cancels_fail_until(&port, VenueError::new("lost").outcome(Outcome::Unknown));
        let cleanup = Rc::new(safe_cex_algos::cleanup::NukeCleanup::new(port.clone()));
        for _ in 0..2 {
            book.stop_for_hosted_nuke("nuked", &cleanup).await;
        }
        assert_eq!(port.cancels(), ["o1"]);
        let left = cleanup.left_open();
        assert_eq!(left.len(), 1, "{left:?}");
        assert_eq!(left[0].id.as_deref(), Some("o1"));
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_landed_order_seen_ending_is_left_alone_by_a_nuke_and_an_open_one_by_disposal() {
    local(async {
        let port = FakePort::new("bybit");
        let book = halted_then_landed(&port, true).await;
        port.update_order("o1", |row| row.status = OrderStatus::Canceled);
        settle(10).await;
        port.store.borrow_mut().orders.clear();
        let cleanup = Rc::new(safe_cex_algos::cleanup::NukeCleanup::new(port.clone()));
        book.stop_for_hosted_nuke("nuked", &cleanup).await;
        assert!(port.cancels().is_empty());
        assert!(cleanup.left_open().is_empty(), "{:?}", cleanup.left_open());

        let port = FakePort::new("bybit");
        let book = halted_then_landed(&port, true).await;
        book.shutdown("disposed").await;
        assert!(port.cancels().is_empty());
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_nuke_settles_the_replacement_of_a_chase_halted_while_placing_it() {
    local(async {
        // The replacement lands, or its placement never gets a confirmed answer.
        for lands in [true, false] {
            let port = FakePort::new("bybit");
            port.accept_placements();
            let (factory, _cx) = start(&port, BUY_ONE);
            settle(1100).await;
            port.place_answer_ms.set(2_000);
            if !lands {
                let mut inner = port.responder.replace(Box::new(|_| Ok("[]".into())));
                *port.responder.borrow_mut() = Box::new(move |command| match command {
                    Command::PlaceOrders { .. } => {
                        Err(VenueError::new("lost").outcome(Outcome::Unknown))
                    }
                    other => inner(other),
                });
            }
            port.set_ticker(101.0, 101.5);
            settle(1_000).await;
            assert_eq!(port.placements().len(), 2);
            assert_eq!(port.cancels(), ["o1"]);
            port.update_order("o1", |row| row.status = OrderStatus::Canceled);
            let book = factory.book();
            book.halt_keep_order(&book.active_chasers()[0].id);
            // Still reading its final fills when the nuke arrives.
            port.query_answer_ms.set(10_000);
            settle(3_000).await;
            assert_eq!(book.active_chasers().len(), 1);
            let cleanup = Rc::new(safe_cex_algos::cleanup::NukeCleanup::new(port.clone()));
            book.stop_for_hosted_nuke("nuked", &cleanup).await;
            let left = cleanup.left_open();
            if lands {
                assert_eq!(port.cancels(), ["o1", "o2"]);
                assert!(left.is_empty(), "{left:?}");
            } else {
                assert_eq!(port.cancels(), ["o1"]);
                assert_eq!(left.len(), 1, "{left:?}");
                assert_eq!(left[0].id, None);
            }
        }
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_slow_replacement_row_does_not_read_as_the_order_leaving_the_book() {
    local(async {
        let port = FakePort::new("bybit");
        port.accept_placements();
        let (factory, _cx) = start(&port, BUY_ONE);
        settle(1100).await;
        port.update_order("o1", |_| {});
        settle(10).await;
        port.rows_lag.set(true);
        port.set_ticker(101.0, 101.5);
        settle(1200).await;
        assert_eq!(port.placements().len(), 2);
        for _ in 0..3 {
            port.publish(Change {
                orders: true,
                ..Change::default()
            });
            settle(10).await;
        }
        assert!(!factory.book().active_chasers()[0].is_stopped);
        assert_eq!(completions(&port), 0);
    })
    .await;
}

/// As these venues answer: a read with no symbol is empty, and a filled order's
/// cancel reads as done with its row Canceled (-2011).
fn binance_filled_unseen(port: &Rc<FakePort>, fills: Result<&'static str, &'static str>) {
    port.accept_placements();
    let accept = RefCell::new(std::mem::replace(
        &mut *port.responder.borrow_mut(),
        Box::new(|_| Ok("null".into())),
    ));
    *port.responder.borrow_mut() = Box::new(move |command| match command {
        Command::Query {
            query: safe_cex_engine::engine::Query::Fills { symbol, .. },
            ..
        } => match symbol {
            Some(_) => fills.map(Into::into).map_err(VenueError::new),
            None => Ok("[]".into()),
        },
        other => (accept.borrow_mut())(other),
    });
}

#[tokio::test(start_paused = true)]
async fn a_binance_order_filled_unseen_is_not_placed_again() {
    local(async {
        for venue in ["binance", "asterdex"] {
            let port = FakePort::new(venue);
            binance_filled_unseen(&port, Ok(r#"[{"orderId":"o1","qty":1}]"#));
            let (factory, _cx) = start(&port, BUY_ONE);
            settle(1100).await;
            port.set_ticker(101.0, 101.5);
            settle(200).await;
            assert_eq!(port.placements().len(), 1, "{venue}");
            assert!(factory.book().active_chasers().is_empty(), "{venue}");
            assert_eq!(port.completes()[0]["filled"], 1.0, "{venue}");
        }
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_binance_requote_whose_fills_cannot_be_read_places_nothing() {
    local(async {
        let port = FakePort::new("binance");
        binance_filled_unseen(&port, Err("read failed"));
        let _chase = start(&port, BUY_ONE);
        settle(1100).await;
        port.set_ticker(101.0, 101.5);
        settle(200).await;
        assert_eq!(port.placements().len(), 1);
        assert!(
            port.errors()
                .iter()
                .any(|e| e.contains("could not be read"))
        );
    })
    .await;
}

/// A requote whose cancel found the order gone (TEAL-1262), filled or never proven, reads
/// the venue's fills: a filled order ends the chase, an unfilled one is replaced, and an
/// unreadable one places nothing.
#[tokio::test(start_paused = true)]
async fn a_requote_whose_order_was_gone_reads_its_fills_before_replacing() {
    use safe_cex_engine::error::{GONE_ORDER_TEXT, already_filled, closed_unconfirmed};
    let filled = || already_filled("BTCUSDT", Some((1.0, 1.0)));
    let unknown = || closed_unconfirmed("BTCUSDT", GONE_ORDER_TEXT, false);
    let errors: [&dyn Fn() -> VenueError; 2] = [&filled, &unknown];
    for error in errors {
        for (fills, placed) in [
            (Ok(r#"[{"orderId":"o1","qty":1}]"#), 1),
            (Ok("[]"), 2),
            (Err("read failed"), 1),
        ] {
            let error = error();
            local(async move {
                let port = FakePort::new("okx");
                accept_with_fills(&port, fills);
                let _chase = start(&port, BUY_ONE);
                settle(1100).await;
                let mut inner = std::mem::replace(
                    &mut *port.responder.borrow_mut(),
                    Box::new(|_| Ok("[]".into())),
                );
                let refused = error.clone();
                *port.responder.borrow_mut() = Box::new(move |command| match command {
                    Command::CancelOrders { .. } | Command::CancelOrdersWithSymbols { .. } => {
                        Err(refused.clone())
                    }
                    other => inner(other),
                });
                port.set_ticker(101.0, 101.5);
                settle(3_000).await;
                assert_eq!(port.placements().len(), placed, "{error:?} {fills:?}");
                assert!(
                    !port
                        .errors()
                        .iter()
                        .any(|e| e.contains("couldn’t be cancelled")),
                    "{:?}",
                    port.errors()
                );
            })
            .await;
        }
    }
}

#[tokio::test(start_paused = true)]
async fn a_fills_read_names_the_symbol_and_starts_near_the_chase() {
    local(async {
        let port = FakePort::new("bybit");
        accept_with_fills(&port, Ok("[]"));
        let _chase = start(&port, BUY_ONE);
        settle(1100).await;
        port.cancels_find_nothing.set(true);
        port.set_ticker(101.0, 101.5);
        settle(1_500).await;
        let commands = port.commands.borrow();
        let (symbol, from_ms) = commands
            .iter()
            .find_map(|command| match command {
                Command::Query {
                    query:
                        safe_cex_engine::engine::Query::Fills {
                            symbol, from_ms, ..
                        },
                    ..
                } => Some((symbol.clone(), *from_ms)),
                _ => None,
            })
            .expect("a fills read");
        assert_eq!(symbol.as_deref(), Some("BTCUSDT"));
        assert!(from_ms.is_some_and(|from| from > 0.0), "{from_ms:?}");
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_row_trailing_its_cancel_answer_does_not_end_the_chase_on_an_unreadable_venue() {
    local(async {
        let port = FakePort::new("polymarket");
        accept_with_fills(&port, Err("Polymarket historical fills are unsupported"));
        let (factory, _cx) = start(&port, BUY_ONE);
        settle(1100).await;
        port.cancels_find_nothing.set(true);
        port.set_ticker(101.0, 101.5);
        settle(300).await;
        port.update_order("o1", |row| row.status = OrderStatus::Canceled);
        port.cancels_find_nothing.set(false);
        settle(500).await;
        assert_eq!(port.placements().len(), 2, "{:?}", port.errors());
        assert!(!factory.book().active_chasers()[0].is_stopped);
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn lot_venues_compare_fills_in_lots() {
    local(async {
        for venue in ["kucoin", "mexc", "blofin", "okx", "bitrue"] {
            let port = FakePort::new(venue);
            port.store
                .borrow_mut()
                .markets
                .get_mut("BTCUSDT")
                .unwrap()
                .contract_size = Some(0.001);
            // 0.0004 BTC of a 1 lot order: not filled, and not the whole of it.
            accept_with_fills(&port, Ok(r#"[{"orderId":"o1","qty":0.0004}]"#));
            let _chase = start(&port, BUY_ONE);
            settle(1100).await;
            port.cancels_find_nothing.set(true);
            port.set_ticker(101.0, 101.5);
            settle(1_500).await;
            let placements = port.placements();
            assert_eq!(placements.len(), 2, "{:?}", port.errors());
            assert!((placements[1].1 - 0.6).abs() < 1e-9, "{placements:?}");
        }
    })
    .await;
}

/// BloFin and Bitget close a filled row by status alone: its `filled` stays 0.
#[tokio::test(start_paused = true)]
async fn a_row_closed_by_status_alone_counts_as_filled() {
    local(async {
        let port = FakePort::new("blofin");
        port.accept_placements();
        let (factory, _cx) = start(&port, BUY_ONE);
        settle(1100).await;
        port.update_order("o1", |row| row.status = OrderStatus::Closed);
        settle(100).await;
        assert!(factory.book().active_chasers().is_empty());
        assert_eq!(port.completes()[0]["filled"], 1.0);
        assert_eq!(port.completes()[0]["stopReason"], "Completed");
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_stop_racing_a_status_only_close_still_reports_the_fill() {
    local(async {
        let port = FakePort::new("bitget");
        port.accept_placements();
        let (factory, cx) = start(&port, BUY_ONE);
        settle(1100).await;
        stop(&factory, &cx);
        port.update_order("o1", |row| row.status = OrderStatus::Closed);
        settle(100).await;
        assert_eq!(port.completes()[0]["filled"], 1.0);
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn failing_to_place_says_what_the_venue_answered() {
    local(async {
        let port = FakePort::new("blofin");
        *port.responder.borrow_mut() =
            Box::new(|_| Err(VenueError::new("post only would cross").outcome(Outcome::Rejected)));
        let _chase = start(&port, BUY_ONE);
        settle(5_000).await;
        assert!(
            port.errors()
                .iter()
                .any(|e| e.contains("after 10 tries: post only would cross")),
            "{:?}",
            port.errors()
        );
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_cancel_answered_not_exist_does_not_say_may_still_be_open() {
    local(async {
        let port = FakePort::new("bitunix");
        port.accept_placements();
        let (factory, cx) = start(&port, BUY_ONE);
        settle(1100).await;
        let _closed = cancels_fail_until(
            &port,
            VenueError::new("Order not exist").outcome(Outcome::Rejected),
        );
        stop(&factory, &cx);
        settle(100).await;
        assert!(port.errors().is_empty(), "{:?}", port.errors());
        assert_eq!(completions(&port), 1);
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_fill_during_the_final_cancel_is_reported_from_the_venue() {
    local(async {
        let port = FakePort::new("bybit");
        accept_with_fills(
            &port,
            Ok(r#"[{"orderId":"o1","qty":0.4},{"orderId":"other","qty":9}]"#),
        );
        let (factory, cx) = start(&port, BUY_ONE);
        settle(1100).await;
        stop(&factory, &cx);
        settle(100).await;
        assert_eq!(port.completes()[0]["filled"], 0.4);
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_vanished_row_reports_its_fill_without_a_client_id() {
    local(async {
        let port = FakePort::new("bybit");
        accept_with_fills(&port, Ok(r#"[{"orderId":"o1","qty":1}]"#));
        let _chase = start(
            &port,
            r#"{"symbol":"BTCUSDT","size":1,"side":"buy","maxAttempts":10,"delay":0}"#,
        );
        settle(1100).await;
        port.update_order("o1", |_| {});
        settle(10).await;
        port.remove_orders();
        settle(10).await;
        port.remove_orders();
        settle(100).await;
        let [complete] = port.completes().try_into().unwrap();
        assert_eq!(complete["filled"], 1.0);
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn an_unreadable_final_fill_falls_back_to_the_position() {
    local(async {
        let port = FakePort::new("bybit");
        accept_with_fills(&port, Err("read failed"));
        let (factory, cx) = start(&port, BUY_ONE);
        settle(1100).await;
        port.store.borrow_mut().positions.push(long(0.3));
        stop(&factory, &cx);
        settle(100).await;
        assert_eq!(port.completes()[0]["filled"], 0.3);
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_late_fill_on_a_replaced_order_comes_off_the_remainder() {
    local(async {
        let port = FakePort::new("bybit");
        accept_with_fills(&port, Ok("[]"));
        let _chase = start(&port, BUY_ONE);
        settle(1100).await;
        port.set_ticker(101.0, 101.5);
        settle(1200).await;
        port.update_order("o1", |row| row.filled = 0.4);
        settle(60_000).await;
        port.set_ticker(102.0, 102.5);
        settle(1200).await;
        let placements = port.placements();
        assert_eq!(placements.len(), 3);
        assert!((placements[2].1 - 0.6).abs() < 1e-9, "{placements:?}");
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_partial_refusal_of_a_split_order_cancels_the_parts_that_landed() {
    local(async {
        let port = FakePort::new("bybit");
        *port.responder.borrow_mut() = Box::new(|command| match command {
            Command::PlaceOrders { .. } => {
                let mut error = VenueError::new("part refused").outcome(Outcome::Rejected);
                error.partial = Some(Box::new(safe_cex_engine::error::Partial {
                    order_ids: vec!["part1".into()],
                    total: Some(2),
                    failed_index: Some(1),
                }));
                Err(error)
            }
            _ => Ok("null".into()),
        });
        let (factory, cx) = start(&port, BUY_ONE);
        settle(100).await;
        assert_eq!(port.placements().len(), 1, "not placed again");
        stop(&factory, &cx);
        settle(100).await;
        assert_eq!(port.cancels(), vec!["part1".to_string()]);
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn an_order_cancelled_from_outside_stops_the_chase_and_says_so() {
    local(async {
        let port = FakePort::new("bybit");
        port.accept_placements();
        let (factory, _cx) = start(&port, BUY_ONE);
        settle(1100).await;
        port.set_ticker(100.0, 100.5);
        settle(100).await;
        port.update_order("o1", |row| row.status = OrderStatus::Canceled);
        settle(100).await;
        assert_eq!(port.placements().len(), 1, "{:?}", port.placements());
        assert!(factory.book().active_chasers().is_empty());
        assert!(
            warnings(&port)
                .iter()
                .any(|w| w.contains("cancelled outside the chase")),
            "{:?}",
            warnings(&port)
        );
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn hyperliquid_counts_a_row_fill_and_its_fill_event_once() {
    local(async {
        let port = FakePort::new("hyperliquid");
        accept_with_fills(&port, Ok("[]"));
        let (factory, _cx) = start(&port, BUY_ONE);
        settle(1100).await;
        port.update_order("o1", |row| row.filled = 0.4);
        settle(10).await;
        port.publish(Change {
            fills: vec![safe_cex_engine::engine::Fill {
                id: None,
                order_id: "o1".into(),
                symbol: "BTCUSDT".into(),
                side: OrderSide::Buy,
                price: 100.0,
                amount: 0.4,
            }],
            ..Change::default()
        });
        settle(10).await;
        assert_eq!(
            factory
                .book()
                .progress(&factory.book().active_chasers()[0].id)
                .unwrap()
                .remaining_size,
            0.6
        );
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_stop_with_no_store_row_cancels_by_symbol_on_a_by_id_venue() {
    local(async {
        let port = FakePort::new("bybit");
        port.without_symbol_cancel();
        port.accept_placements();
        let (factory, cx) = start(&port, BUY_ONE);
        settle(1100).await;
        port.store.borrow_mut().orders.clear();
        stop(&factory, &cx);
        settle(100).await;
        let commands = port.commands.borrow();
        assert!(
            commands.iter().any(|c| matches!(
                c,
                Command::CancelOrdersWithSymbols { orders, .. }
                    if orders[0].id == "o1" && orders[0].symbol == "BTCUSDT"
            )),
            "{commands:?}"
        );
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_phemex_capacity_refused_requote_cancel_is_not_retried_by_cleanup() {
    local(async {
        let port = FakePort::new("phemex");
        port.accept_placements();
        let (factory, _cx) = start(&port, BUY_ONE);
        let id = factory.book().active_chasers()[0].id.clone();
        settle(1100).await;
        let can_cancel = cancels_fail_until(
            &port,
            VenueError::new("Phemex trading is busy")
                .kind(ErrorKind::RateLimited)
                .outcome(Outcome::NotSent)
                .cause_code(ErrorCause::PhemexTradingCapacity),
        );
        port.set_ticker(101.0, 101.5);
        settle(2000).await;
        can_cancel.set(true);
        settle(30_000).await;

        assert_eq!(port.cancels(), ["o1"]);
        assert_eq!(port.placements().len(), 1);
        assert_eq!(completions(&port), 1);
        let progress = factory.book().progress(&id).unwrap();
        assert!(progress.ended && progress.order_may_be_open);
        assert!(
            warnings(&port)
                .iter()
                .any(|warning| warning.contains("Cancel it from your open orders"))
        );
        assert!(port.errors().is_empty());
    })
    .await;
}

/// The stop reason stays true when a later attempt's cancel goes through.
#[tokio::test(start_paused = true)]
async fn a_requote_cancel_that_later_succeeds_says_an_attempt_failed() {
    local(async {
        let port = FakePort::new("bybit");
        accept_with_fills(&port, Ok("[]"));
        let (_factory, _cx) = start(&port, BUY_ONE);
        settle(1100).await;
        let back = cancels_fail_until(&port, transport_down());
        port.set_ticker(101.0, 101.5);
        settle(5_000).await;
        back.set(true);
        settle(15_000).await;
        let [complete] = port.completes().try_into().unwrap();
        assert_eq!(
            complete["stopReason"],
            "Stopped: a cancel attempt failed: HTTP transport request failed; order o1 is cancelled, nothing filled"
        );
    })
    .await;
}

/// No STOP: a requote's cancel lost to the outage stops the chase, and the
/// order fills offline before the venue answers the cancel as done.
#[tokio::test(start_paused = true)]
async fn a_requote_cancel_retried_through_an_outage_ends_with_one_final_from_the_fills() {
    local(async {
        let port = FakePort::new("bybit");
        accept_with_fills(&port, Ok(r#"[{"orderId":"o1","qty":1}]"#));
        let (factory, _cx) = start(&port, BUY_ONE);
        settle(1100).await;
        let online = cancels_fail_until(&port, transport_down());
        port.set_ticker(101.0, 101.5);
        settle(30_000).await;
        assert_eq!(warnings(&port).len(), 1, "{:?}", warnings(&port));
        online.set(true);
        settle(10_000).await;
        assert!(factory.book().active_chasers().is_empty());
        let warnings = warnings(&port);
        assert_eq!(warnings.len(), 2, "{warnings:?}");
        assert!(
            warnings[1].contains("o1") && warnings[1].contains("filled 1 before its cancel"),
            "{warnings:?}"
        );
        assert!(port.errors().is_empty(), "{:?}", port.errors());
        let [complete] = port.completes().try_into().unwrap();
        assert_eq!(complete["filled"], 1.0);
        assert_eq!(complete["outcomeTold"], true);
    })
    .await;
}

fn is_cancel(command: &Command) -> bool {
    matches!(
        command,
        Command::CancelOrders { .. } | Command::CancelOrdersWithSymbols { .. }
    )
}

/// The live LOCAL run: the cancel sent as the link came back went into a dead
/// connection and never answered; the order had filled during the drop.
#[tokio::test(start_paused = true)]
async fn a_cancel_lost_in_a_dead_link_is_tried_again_and_ends_with_the_fill() {
    local(async {
        let port = FakePort::new("bybit");
        accept_with_fills(&port, Ok(r#"[{"orderId":"o1","qty":1}]"#));
        let (factory, _cx) = start(&port, BUY_ONE);
        settle(1100).await;
        let online = cancels_fail_until(&port, transport_down());
        port.set_ticker(101.0, 101.5);
        settle(30_000).await;
        // The first cancel after the link returns goes into the dead connection.
        let first = Rc::new(Cell::new(true));
        let link = first.clone();
        *port.unanswered.borrow_mut() = Some(Box::new(move |command| {
            is_cancel(command) && link.replace(false)
        }));
        online.set(true);
        settle(40_000).await;
        assert!(!first.get(), "a cancel went into the dead link");
        assert!(factory.book().active_chasers().is_empty());
        let warnings = warnings(&port);
        assert_eq!(warnings.len(), 2, "{warnings:?}");
        assert!(
            warnings[1].contains("filled 1 before its cancel"),
            "{warnings:?}"
        );
        assert_eq!(completions(&port), 1);
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_fills_read_that_never_answers_still_ends_with_one_final() {
    local(async {
        let port = FakePort::new("bybit");
        port.accept_placements();
        let (factory, cx) = start(&port, BUY_ONE);
        settle(1100).await;
        let online = cancels_fail_until(&port, transport_down());
        *port.unanswered.borrow_mut() = Some(Box::new(|command| {
            matches!(
                command,
                Command::Query {
                    query: safe_cex_engine::engine::Query::Fills { .. },
                    ..
                }
            )
        }));
        stop(&factory, &cx);
        settle(30_000).await;
        online.set(true);
        settle(40_000).await;
        assert!(factory.book().active_chasers().is_empty());
        let warnings = warnings(&port);
        assert_eq!(warnings.len(), 2, "{warnings:?}");
        assert!(
            warnings[1].contains("its fills could not be read"),
            "{warnings:?}"
        );
        assert_eq!(completions(&port), 1);
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn shutdown_during_the_retries_ends_them_with_one_try_and_a_final_message() {
    local(async {
        let port = FakePort::new("bybit");
        port.accept_placements();
        let (factory, cx) = start(&port, BUY_ONE);
        settle(1100).await;
        cancels_fail_until(&port, transport_down());
        stop(&factory, &cx);
        settle(5_000).await;
        factory.book().shutdown("account disposed").await;
        assert!(factory.book().active_chasers().is_empty());
        assert!(
            port.errors()
                .iter()
                .any(|e| e.contains("couldn’t confirm cancellation"))
        );
        assert_eq!(completions(&port), 1);
        let seen = cancels_seen(&port);
        settle(60_000).await;
        assert!(cancels_seen(&port) <= seen + 1);
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn an_order_filled_before_the_drop_is_neither_cancelled_nor_reported_open() {
    local(async {
        let port = FakePort::new("bybit");
        port.accept_placements();
        let (_factory, _cx) = start(&port, BUY_ONE);
        settle(1100).await;
        port.refuse_cancels();
        port.update_order("o1", |order| order.status = OrderStatus::Closed);
        settle(10).await;
        assert!(port.cancels().is_empty(), "{:?}", port.cancels());
        assert!(port.errors().is_empty(), "{:?}", port.errors());
        assert_eq!(port.completes().len(), 1);
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn an_order_that_fills_while_its_cancel_waits_is_not_reported_open() {
    local(async {
        let port = FakePort::new("bybit");
        port.accept_placements();
        let (_factory, _cx) = start(&port, BUY_ONE);
        settle(1100).await;
        // As in a drop: the sign times out, and the fill lands on the venue meanwhile.
        let weak = Rc::downgrade(&port);
        *port.responder.borrow_mut() = Box::new(move |command| match command {
            Command::CancelOrders { .. } | Command::CancelOrdersWithSymbols { .. } => {
                weak.upgrade().unwrap().update_order("o1", |order| {
                    order.status = OrderStatus::Closed;
                });
                Err(VenueError::new("cancel refused").outcome(Outcome::NotSent))
            }
            _ => Ok("null".into()),
        });
        port.set_ticker(101.0, 101.5);
        settle(2000).await;
        assert_eq!(port.cancels(), ["o1"], "the one that raced, none after");
        assert!(port.errors().is_empty(), "{:?}", port.errors());
        assert_eq!(port.placements().len(), 1, "no replacement");
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_stop_whose_cancel_the_venue_refused_because_it_filled_says_filled() {
    local(async {
        let port = FakePort::new("bybit");
        port.accept_placements();
        let (factory, cx) = start(&port, BUY_ONE);
        settle(1100).await;
        // The venue filled it first: its refusal arrives with the fill.
        let weak = Rc::downgrade(&port);
        *port.responder.borrow_mut() = Box::new(move |command| match command {
            Command::CancelOrders { .. } | Command::CancelOrdersWithSymbols { .. } => {
                weak.upgrade().unwrap().update_order("o1", |order| {
                    order.status = OrderStatus::Closed;
                    order.filled = order.amount;
                    order.remaining = 0.0;
                });
                Err(VenueError::new("order not exists or too late to cancel"))
            }
            _ => Ok("null".into()),
        });
        stop(&factory, &cx);
        settle(100).await;
        assert!(
            warnings(&port).iter().any(|w| w.contains("o1")
                && w.contains("filled")
                && w.contains("before its cancel")),
            "{:?}",
            warnings(&port)
        );
        assert!(port.errors().is_empty(), "{:?}", port.errors());
        assert_eq!(completions(&port), 1);
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn phemex_stop_waits_for_shutdown_cancel_before_reporting_completion() {
    local(async {
        let port = FakePort::new("phemex");
        port.accept_placements();
        let (factory, _cx) = start(&port, BUY_ONE);
        let id = factory.book().active_chasers()[0].id.clone();
        settle(1100).await;
        let _ = cancels_fail_until(
            &port,
            VenueError::new("Phemex trading is busy")
                .kind(ErrorKind::RateLimited)
                .outcome(Outcome::NotSent)
                .cause_code(ErrorCause::PhemexTradingCapacity),
        );
        port.cancel_answer_ms.set(5_000);
        let book = factory.book();
        let shutdown = tokio::task::spawn_local(async move {
            book.shutdown("Account stopped").await;
        });
        settle(100).await;
        assert_eq!(port.cancels(), ["o1"]);
        factory.book().remove(&id);
        settle(100).await;
        assert_eq!(completions(&port), 0);
        settle(6_000).await;
        shutdown.await.unwrap();
        assert_eq!(port.cancels(), ["o1"]);
        assert_eq!(completions(&port), 1);
        let progress = factory.book().progress(&id).unwrap();
        assert!(progress.ended && progress.order_may_be_open);
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn phemex_shutdown_waits_for_stop_completion() {
    local(async {
        let port = FakePort::new("phemex");
        port.accept_placements();
        let (factory, cx) = start(&port, BUY_ONE);
        settle(1100).await;
        port.query_answer_ms.set(5_000);
        stop(&factory, &cx);
        settle(100).await;
        assert_eq!(port.cancels(), ["o1"]);
        assert!(port.completes().is_empty());
        let book = factory.book();
        let shutdown =
            tokio::task::spawn_local(async move { book.shutdown("Account stopped").await });
        settle(100).await;
        assert!(!shutdown.is_finished());
        settle(6_000).await;
        shutdown.await.unwrap();
        assert_eq!(completions(&port), 1);
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn an_order_still_open_when_its_cancel_is_refused_is_reported() {
    local(async {
        let port = FakePort::new("bybit");
        port.accept_placements();
        let (_factory, _cx) = start(&port, BUY_ONE);
        settle(1100).await;
        port.refuse_cancels();
        port.set_ticker(101.0, 101.5);
        settle(2000).await;
        let errors = port.errors();
        assert!(
            errors
                .iter()
                .any(|e| e.contains("orders couldn’t be cancelled")),
            "{errors:?}"
        );
        assert!(
            errors.iter().any(|e| e.contains("o1")
                && e.contains("couldn’t confirm cancellation")
                && e.to_ascii_lowercase().contains("open orders")
                && e.contains("Cancel it from your open orders.")),
            "{errors:?}"
        );
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_favorable_move_leaves_the_order_resting() {
    local(async {
        let port = FakePort::new("bybit");
        port.accept_placements();
        let _chase = start(&port, BUY_ONE);
        settle(1100).await;
        port.set_ticker(99.0, 99.5);
        settle(200).await;
        assert!(port.cancels().is_empty());
        assert_eq!(port.placements().len(), 1);
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_full_fill_completes_once_and_never_replaces() {
    local(async {
        let port = FakePort::new("bybit");
        port.accept_placements();
        let (factory, _cx) = start(&port, BUY_ONE);
        settle(1100).await;
        port.update_order("o1", |order| {
            order.filled = 1.0;
            order.status = OrderStatus::Closed;
        });
        settle(100).await;
        // As in TS, cleanup cancels the last current id; on a filled order the
        // venue refuses it harmlessly.
        assert_eq!(port.placements().len(), 1);
        let completes = port.completes();
        assert_eq!(completes.len(), 1);
        assert_eq!(completes[0]["filled"], 1.0);
        assert_eq!(completes[0]["clientId"], "c1");
        assert!(factory.book().active_chasers().is_empty());
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_partial_fill_holds_steady_then_replaces_only_the_remainder() {
    local(async {
        let port = FakePort::new("bybit");
        port.accept_placements();
        let _chase = start(&port, BUY_ONE);
        settle(1100).await;
        port.update_order("o1", |order| order.filled = 0.4);
        settle(10).await;
        port.set_ticker(101.0, 101.5);
        settle(200).await;
        assert!(
            port.cancels().is_empty(),
            "held steady inside the partial-fill window"
        );
        settle(1000).await;
        port.set_ticker(101.5, 102.0);
        settle(100).await;
        assert_eq!(port.cancels(), vec!["o1".to_string()]);
        let placements = port.placements();
        assert_eq!(placements.last().unwrap().0, 101.5);
        assert!((placements.last().unwrap().1 - 0.6).abs() < 1e-9);
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn user_stop_cancels_the_resting_order_and_reports_it() {
    local(async {
        let port = FakePort::new("bybit");
        port.accept_placements();
        let (factory, cx) = start(&port, BUY_ONE);
        settle(1100).await;
        let id = factory.book().active_chasers()[0].id.clone();
        factory
            .handle(
                "chaser:terminate",
                &serde_json::to_string(&id).unwrap(),
                &cx,
            )
            .unwrap();
        settle(10).await;
        assert_eq!(port.cancels(), vec!["o1".to_string()]);
        let completes = port.completes();
        assert_eq!(completes.len(), 1);
        assert_eq!(completes[0]["stopReason"], "User cancelled");
        assert_eq!(completes[0]["filled"], 0.0);
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn keep_order_stops_without_cancelling() {
    local(async {
        let port = FakePort::new("bybit");
        port.accept_placements();
        let (factory, _cx) = start(&port, BUY_ONE);
        settle(1100).await;
        let book = factory.book();
        let id = book.active_chasers()[0].id.clone();
        book.remove_keep_order(&id);
        settle(10).await;
        port.set_ticker(105.0, 105.5);
        settle(100).await;
        assert!(port.cancels().is_empty());
        assert_eq!(port.placements().len(), 1);
        assert_eq!(
            port.completes()[0]["stopReason"],
            safe_cex_chaser::KEPT_ORDER_STOP_REASON
        );
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn keep_order_retains_legacy_cancellation_of_late_placement() {
    // TS c78bed93d ChaserOrderManager.ts:307-322 cancels late IDs even after removeKeepOrder.
    local(async {
        let port = FakePort::new("bybit");
        port.accept_placements();
        port.place_answer_ms.set(2_000);
        let (factory, _) = start(&port, BUY_ONE);
        settle(10).await;
        let book = factory.book();
        let id = book.active_chasers()[0].id.clone();
        book.remove_keep_order(&id);
        settle(2_500).await;
        assert_eq!(port.placements().len(), 1);
        assert_eq!(port.cancels(), ["o1"]);
        assert_eq!(port.completes().len(), 1);
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn phemex_shutdown_joins_keep_with_a_late_placement() {
    local(async {
        let port = FakePort::new("phemex");
        port.accept_placements();
        port.place_answer_ms.set(2_000);
        let (factory, cx) = start(&port, BUY_ONE);
        settle(10).await;
        let book = factory.book();
        let id = book.active_chasers()[0].id.clone();
        book.remove_keep_order(&id);
        settle(100).await;
        assert!(port.completes().is_empty());
        book.shutdown("Account stopped").await;
        cx.scope.dispose();
        assert_eq!(port.placements().len(), 1);
        assert_eq!(port.cancels(), ["o1"]);
        assert_eq!(port.completes().len(), 1);
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_vanished_order_needs_two_order_frames_to_stop_the_chase() {
    local(async {
        let port = FakePort::new("bybit");
        port.accept_placements();
        let _chase = start(&port, BUY_ONE);
        settle(1100).await;
        port.update_order("o1", |_| {});
        settle(10).await;
        port.remove_orders();
        settle(10).await;
        assert!(
            port.completes().is_empty(),
            "one missing frame is not enough"
        );
        port.remove_orders();
        settle(10).await;
        assert_eq!(
            port.completes()[0]["stopReason"],
            "Tracked orders disappeared from store"
        );
        assert_eq!(
            port.cancels(),
            vec!["o1".to_string()],
            "the last known id is cancelled"
        );
        assert_eq!(port.messages("warning").len(), 1);
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_post_only_refusal_steps_one_tick_further_and_retries() {
    local(async {
        let port = FakePort::new("bybit");
        let calls = Rc::new(Cell::new(0));
        let counter = calls.clone();
        *port.responder.borrow_mut() = Box::new(move |command| {
            if matches!(command, Command::PlaceOrders { .. }) {
                counter.set(counter.get() + 1);
                if counter.get() == 1 {
                    return Ok("[]".into());
                }
                return Ok(r#"["o9"]"#.into());
            }
            Ok("null".into())
        });
        let _chase = start(&port, BUY_ONE);
        settle(300).await;
        assert_eq!(port.placements(), vec![(100.0, 1.0), (99.5, 1.0)]);
    })
    .await;
}

/// Lighter: the placement answers with the client id; the row soon has the venue's.
#[tokio::test(start_paused = true)]
async fn a_chase_follows_its_order_to_the_venue_id_a_snapshot_shows() {
    local(async {
        let port = FakePort::new("lighter");
        port.accept_placements();
        let (factory, _cx) = start(&port, BUY_ONE);
        settle(1100).await;
        let mut native = order("n1", 100.0, 1.0, 0.0, OrderStatus::Open);
        native.client_order_id = Some("o1".into());
        for _ in 0..2 {
            {
                let mut store = port.store.borrow_mut();
                store.orders = vec![native.clone()];
                store.update_ids.orders += 1;
            }
            port.publish(Change {
                orders: true,
                ..Change::default()
            });
            settle(10).await;
        }
        settle(2_000).await;
        assert!(port.completes().is_empty(), "{:?}", port.completes());
        assert!(port.cancels().is_empty());
        let id = factory.book().active_chasers()[0].id.clone();
        factory.book().remove(&id);
        settle(100).await;
        assert_eq!(port.cancels(), vec!["n1".to_string()]);
    })
    .await;
}

/// Lighter: a landed order's row, under the venue's own id.
fn show_venue_row(port: &Rc<FakePort>, status: Option<OrderStatus>) {
    {
        let mut store = port.store.borrow_mut();
        store.orders = Vec::from_iter(status.map(|status| {
            let mut row = order("n1", 100.0, 1.0, 0.0, status);
            row.client_order_id = Some("o1".into());
            row
        }));
        store.update_ids.orders += 1;
    }
    port.publish(Change {
        orders: true,
        ..Change::default()
    });
}

#[tokio::test(start_paused = true)]
async fn a_landed_order_that_ends_under_its_venue_id_is_forgotten() {
    local(async {
        for finished in [true, false] {
            let port = FakePort::new("lighter");
            port.rows_lag.set(true);
            let book = halted_then_landed(&port, finished).await;
            show_venue_row(&port, Some(OrderStatus::Open));
            settle(10).await;
            show_venue_row(&port, Some(OrderStatus::Closed));
            settle(10).await;
            port.query_answer_ms.set(0);
            let watchers = port.subscribers.borrow().len();
            show_venue_row(&port, None);
            settle(10).await;
            if finished {
                let left = port.subscribers.borrow().len();
                assert!(left < watchers, "its order watch ends with the order");
            }
            cancels_fail_until(&port, VenueError::new("lost").outcome(Outcome::Unknown));
            let cleanup = Rc::new(safe_cex_algos::cleanup::NukeCleanup::new(port.clone()));
            book.stop_for_hosted_nuke("nuked", &cleanup).await;
            assert!(port.cancels().is_empty(), "finished {finished}");
            assert!(cleanup.left_open().is_empty(), "{:?}", cleanup.left_open());
        }
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_landed_order_is_cancelled_once_under_its_venue_id() {
    local(async {
        for finished in [true, false] {
            let port = FakePort::new("lighter");
            port.rows_lag.set(true);
            let book = halted_then_landed(&port, finished).await;
            show_venue_row(&port, Some(OrderStatus::Open));
            settle(10).await;
            port.query_answer_ms.set(0);
            let cleanup = Rc::new(safe_cex_algos::cleanup::NukeCleanup::new(port.clone()));
            for _ in 0..2 {
                book.stop_for_hosted_nuke("nuked", &cleanup).await;
            }
            assert_eq!(port.cancels(), ["n1"], "finished {finished}");
            assert!(cleanup.left_open().is_empty(), "{:?}", cleanup.left_open());
        }
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn an_order_that_ended_before_its_placement_answered_is_not_called_open() {
    local(async {
        let port = FakePort::new("lighter");
        port.accept_placements();
        port.rows_lag.set(true);
        port.place_answer_ms.set(2_000);
        let (factory, _cx) = start(&port, BUY_ONE);
        settle(500).await;
        let book = factory.book();
        book.halt_keep_order(&book.active_chasers()[0].id);
        show_venue_row(&port, Some(OrderStatus::Closed));
        settle(5_000).await;
        assert!(port.errors().is_empty(), "{:?}", port.errors());
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_nuke_names_no_replaced_order_once_its_halted_chase_has_finished() {
    local(async {
        let port = FakePort::new("bybit");
        port.accept_placements();
        let (factory, _cx) = start(&port, BUY_ONE);
        settle(1100).await;
        port.place_answer_ms.set(2_000);
        port.set_ticker(101.0, 101.5);
        settle(1_000).await;
        // The replaced order's cancel was accepted, and its row left without showing an end.
        port.store.borrow_mut().orders.retain(|row| row.id != "o1");
        let book = factory.book();
        book.halt_keep_order(&book.active_chasers()[0].id);
        settle(5_000).await;
        assert!(book.active_chasers().is_empty());
        let cleanup = Rc::new(safe_cex_algos::cleanup::NukeCleanup::new(port.clone()));
        book.stop_for_hosted_nuke("nuked", &cleanup).await;
        assert_eq!(port.cancels(), ["o1", "o2"]);
        assert!(cleanup.left_open().is_empty(), "{:?}", cleanup.left_open());
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn an_order_kept_by_the_user_is_never_cancelled_by_a_later_nuke() {
    local(async {
        let port = FakePort::new("bybit");
        port.accept_placements();
        let (factory, _cx) = start(&port, BUY_ONE);
        settle(1100).await;
        let book = factory.book();
        book.remove_keep_order(&book.active_chasers()[0].id);
        settle(1_000).await;
        let cleanup = Rc::new(safe_cex_algos::cleanup::NukeCleanup::new(port.clone()));
        book.stop_for_hosted_nuke("nuked", &cleanup).await;
        assert!(port.cancels().is_empty());
        assert!(cleanup.left_open().is_empty(), "{:?}", cleanup.left_open());
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn an_unknown_placement_outcome_stops_without_placing_again() {
    local(async {
        let port = FakePort::new("bybit");
        *port.responder.borrow_mut() = Box::new(|command| {
            if matches!(command, Command::PlaceOrders { .. }) {
                return Err(VenueError {
                    outcome: Some(Outcome::Unknown),
                    ..VenueError::new("timed out")
                });
            }
            Ok("null".into())
        });
        let _chase = start(&port, BUY_ONE);
        settle(2000).await;
        assert_eq!(port.placements().len(), 1);
        assert_eq!(
            port.completes()[0]["stopReason"],
            UNCONFIRMED_ORDER_STOP_REASON
        );
        assert!(
            port.messages("error")[0]
                .to_ascii_lowercase()
                .replace("check your open orders", "check open orders")
                .contains("check open orders")
        );
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn the_length_condition_stops_and_cancels() {
    local(async {
        let port = FakePort::new("bybit");
        port.accept_placements();
        let _chase = start(
            &port,
            r#"{"symbol":"BTCUSDT","size":1,"side":"buy","maxAttempts":10,"delay":0,"terminate":{"type":"percent","value":1,"anchorPrice":100}}"#,
        );
        settle(1100).await;
        port.set_ticker(101.5, 102.0);
        settle(100).await;
        assert_eq!(port.completes()[0]["stopReason"], "Terminated by length condition");
        assert_eq!(port.cancels(), vec!["o1".to_string()]);
        assert_eq!(port.placements().len(), 1);
    })
    .await;
}

fn long(contracts: f64) -> Position {
    Position {
        id: "p".into(),
        symbol: "BTCUSDT".into(),
        side: PositionSide::Long,
        entry_price: 100.0,
        notional: 100.0 * contracts,
        leverage: 1.0,
        margin_type: None,
        position_mode: None,
        unrealized_pnl: 0.0,
        realized_pnl: None,
        contracts,
        liquidation_price: 0.0,
        margin_size: None,
        last_update: None,
    }
}

/// The LOCAL drop: o1 filled at the venue while the socket was down, so no fill
/// event came. The reconnect's REST reconcile shows the position but the order
/// row stays as it was, and Bybit answers a cancel of the filled order as done.
fn filled_during_the_drop(port: &Rc<FakePort>) {
    port.cancels_find_nothing.set(true);
    port.store.borrow_mut().positions.push(long(1.0));
    port.publish(Change {
        positions: true,
        ..Change::default()
    });
}

#[tokio::test(start_paused = true)]
async fn a_chase_whose_order_filled_during_a_drop_never_places_again() {
    local(async {
        let port = FakePort::new("bybit");
        accept_with_fills(&port, Ok(r#"[{"orderId":"o1","qty":1}]"#));
        let _chase = start(&port, BUY_ONE);
        settle(1100).await;
        filled_during_the_drop(&port);
        settle(1000).await;
        // The market moves away: a requote would cancel o1 and place again.
        port.set_ticker(101.0, 101.5);
        settle(5_000).await;
        assert_eq!(
            port.placements().len(),
            1,
            "a second order would double the position"
        );
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_requote_whose_cancelled_order_cannot_be_confirmed_places_nothing() {
    local(async {
        let port = FakePort::new("bybit");
        accept_with_fills(&port, Err("fills unavailable"));
        let (factory, _cx) = start(&port, BUY_ONE);
        settle(1100).await;
        // The venue answers the cancel as done, and the row does not say why.
        port.cancels_find_nothing.set(true);
        port.set_ticker(101.0, 101.5);
        settle(5_000).await;
        assert_eq!(
            port.placements().len(),
            1,
            "no order while the last is unconfirmed"
        );
        assert!(factory.book().active_chasers().is_empty());
        assert!(
            port.errors()
                .iter()
                .any(|e| e.contains("stopped before replacing order o1")
                    && e.contains("Check Positions")),
            "{:?}",
            port.errors()
        );
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_chase_whose_order_filled_during_a_drop_ends_with_the_fill() {
    local(async {
        let port = FakePort::new("bybit");
        accept_with_fills(&port, Ok(r#"[{"orderId":"o1","qty":1}]"#));
        let (factory, _cx) = start(&port, BUY_ONE);
        settle(1100).await;
        filled_during_the_drop(&port);
        settle(15_000).await;
        assert!(
            factory.book().active_chasers().is_empty(),
            "the chase is over"
        );
        assert_eq!(port.placements().len(), 1);
        let [complete] = port.completes().try_into().unwrap();
        assert_eq!(complete["filled"], 1.0);
        assert!(
            warnings(&port)
                .iter()
                .any(|w| w.contains("o1") && w.contains("filled 1")),
            "{:?}",
            warnings(&port)
        );
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_reduce_only_chase_ends_when_its_position_is_gone() {
    local(async {
        let port = FakePort::new("bybit");
        port.accept_placements();
        port.store.borrow_mut().positions.push(Position {
            id: "p".into(),
            symbol: "BTCUSDT".into(),
            side: PositionSide::Short,
            entry_price: 100.0,
            notional: 100.0,
            leverage: 1.0,
            margin_type: None,
            position_mode: None,
            unrealized_pnl: 0.0,
            realized_pnl: None,
            contracts: 1.0,
            liquidation_price: 0.0,
            margin_size: None,
            last_update: None,
        });
        let _chase = start(&port, r#"{"symbol":"BTCUSDT","size":1,"side":"buy","maxAttempts":10,"delay":0,"reduceOnly":true}"#);
        settle(1100).await;
        port.store.borrow_mut().positions.clear();
        port.update_order("o1", |_| {});
        settle(100).await;
        assert_eq!(port.completes()[0]["stopReason"], "Completed");
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn unknown_notional_does_not_hide_a_confirmed_flat_reduce_position() {
    local(async {
        let port = FakePort::new("kraken");
        port.accept_placements();
        port.store.borrow_mut().positions.push(Position {
            id: "p".into(), symbol: "BTCUSDT".into(), side: PositionSide::Short,
            entry_price: 100.0, notional: f64::NAN, leverage: 1.0,
            margin_type: None, position_mode: None, unrealized_pnl: 0.0,
            realized_pnl: None, contracts: 1.0, liquidation_price: f64::NAN,
            margin_size: None, last_update: None,
        });
        let (factory, _cx) = start(&port, r#"{"symbol":"BTCUSDT","size":1,"side":"buy","maxAttempts":10,"delay":0,"reduceOnly":true}"#);
        settle(1100).await;
        assert!(!factory.book().active_chasers().is_empty());
        port.store.borrow_mut().positions[0].contracts = 0.0;
        port.update_order("o1", |_| {});
        settle(100).await;
        assert_eq!(port.completes().len(), 1);
        assert_eq!(port.completes()[0]["stopReason"], "Completed");
    }).await;
}

#[tokio::test(start_paused = true)]
async fn fill_events_complete_a_hyperliquid_chase() {
    local(async {
        let port = FakePort::new("hyperliquid");
        port.accept_placements();
        let _chase = start(&port, BUY_ONE);
        settle(1100).await;
        let fill = Fill {
            id: None,
            order_id: "o1".into(),
            symbol: "BTCUSDT".into(),
            side: OrderSide::Buy,
            price: 100.0,
            amount: 1.0,
        };
        port.publish(Change {
            fills: vec![fill],
            ..Change::default()
        });
        settle(10).await;
        assert_eq!(
            port.completes()[0]["stopReason"],
            "Fully filled via fill events"
        );
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn hyperliquid_stops_before_replacing_when_fill_reconciliation_fails() {
    local(async {
        let port = FakePort::new("hyperliquid");
        port.accept_placements();
        let _chase = start(&port, BUY_ONE);
        settle(1100).await;
        let accept = std::mem::replace(
            &mut *port.responder.borrow_mut(),
            Box::new(|_| Ok("null".into())),
        );
        let accept = RefCell::new(accept);
        *port.responder.borrow_mut() = Box::new(move |command| match command {
            Command::Query { .. } => Err(VenueError::new("history unavailable")),
            other => (accept.borrow_mut())(other),
        });
        port.set_ticker(101.0, 101.5);
        settle(100).await;
        assert_eq!(
            port.placements().len(),
            1,
            "no replacement after a failed reconciliation"
        );
        assert_eq!(
            port.completes()[0]["stopReason"],
            "Failed to reconcile fills after cancellation"
        );
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn terminate_all_stops_every_chase_with_a_warning() {
    local(async {
        let port = FakePort::new("bybit");
        port.accept_placements();
        let (factory, cx) = start(&port, BUY_ONE);
        factory.handle("chaser:start", BUY_ONE, &cx).unwrap();
        settle(1100).await;
        factory.handle("chaser:terminateAll", "null", &cx).unwrap();
        settle(10).await;
        assert_eq!(port.cancels().len(), 2);
        assert_eq!(port.completes().len(), 2);
        assert_eq!(port.messages("warning").len(), 2);
        assert!(factory.book().active_chasers().is_empty());
    })
    .await;
}

fn reply_to_placements(port: &Rc<FakePort>, result: &'static str) {
    *port.responder.borrow_mut() = Box::new(move |command| {
        if matches!(command, Command::PlaceOrders { .. }) {
            return Ok(result.into());
        }
        Ok("null".into())
    });
}

#[tokio::test(start_paused = true)]
async fn an_unreadable_accepted_placement_stops_without_placing_again() {
    for result in [r#"{"orderIds":["x"]}"#, "null"] {
        local(async {
            let port = FakePort::new("bybit");
            reply_to_placements(&port, result);
            let _chase = start(&port, BUY_ONE);
            settle(2000).await;
            assert_eq!(port.placements().len(), 1, "{result}");
            assert_eq!(
                port.completes()[0]["stopReason"],
                UNCONFIRMED_ORDER_STOP_REASON,
                "{result}"
            );
            assert!(
                port.messages("error")[0]
                    .to_ascii_lowercase()
                    .replace("check your open orders", "check open orders")
                    .contains("check open orders")
            );
        })
        .await;
    }
}

#[tokio::test(start_paused = true)]
async fn shutdown_then_dispose_leaves_no_live_order() {
    local(async {
        let port = FakePort::new("bybit");
        port.accept_placements();
        let (factory, cx) = start(&port, BUY_ONE);
        factory.handle("chaser:start", BUY_ONE, &cx).unwrap();
        settle(1100).await;
        factory.book().shutdown("Account disposed").await;
        cx.scope.dispose();
        let mut cancelled = port.cancels();
        cancelled.sort();
        assert_eq!(cancelled, vec!["o1".to_string(), "o2".to_string()]);
        assert_eq!(port.completes().len(), 2);
        assert!(factory.book().active_chasers().is_empty());
    })
    .await;
}

/// A and B deliberately reuse the venue, symbol, client id and native order id.
/// Their immutable AccountPorts are the owner boundary, not those display ids.
#[tokio::test(start_paused = true)]
async fn two_owner_switch_during_placement_keeps_retiring_cancels_on_a() {
    local(async {
        let a = FakePort::new("bybit");
        a.accept_placements();
        a.place_answer_ms.set(2_000);
        let (a_factory, a_cx) = start(&a, BUY_ONE);
        settle(100).await;
        assert_eq!(a.placements().len(), 1);
        assert!(a.completes().is_empty(), "A's placement has not answered");
        let retiring = a_factory.book().clone();
        let retirement = tokio::task::spawn_local(async move {
            retiring.shutdown("owner A logged out").await;
        });
        settle(100).await;
        assert!(!retirement.is_finished());

        let b = FakePort::new("bybit");
        b.accept_placements();
        let (b_factory, b_cx) = start(&b, BUY_ONE);
        settle(1_100).await;
        assert_eq!(b.placements(), vec![(100.0, 1.0)]);
        let b_id = b_factory.book().active_chasers()[0].id.clone();
        let b_events = b.emitted.borrow().clone();
        settle(2_000).await;
        retirement.await.unwrap();
        a_cx.scope.dispose();

        assert_eq!(a.placements().len(), 1, "A must never replace after logout");
        assert_eq!(a.cancels(), vec!["o1".to_string()]);
        assert_eq!(a.completes().len(), 1);
        assert!(a_factory.book().active_chasers().is_empty());
        assert!(b.cancels().is_empty(), "even B's o1 must stay untouched");
        assert_eq!(
            *b.emitted.borrow(),
            b_events,
            "no A completion or notice on B"
        );
        assert_eq!(b_factory.book().active_chasers().len(), 1);
        assert_eq!(b_factory.book().active_chasers()[0].id, b_id);
        assert!(b.errors().is_empty());

        // The replacement account can still reprice its own order.
        b.set_ticker(101.0, 101.5);
        settle(1_200).await;
        assert_eq!(b.placements(), vec![(100.0, 1.0), (101.0, 1.0)]);
        assert_eq!(b.cancels(), vec!["o1".to_string()]);
        assert_eq!(a.placements().len(), 1);
        assert_eq!(a.cancels(), vec!["o1".to_string()]);
        b_factory.book().shutdown("test complete").await;
        b_cx.scope.dispose();
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn two_owner_switch_during_final_fills_keeps_a_result_off_b() {
    local(async {
        let a = FakePort::new("hyperliquid");
        accept_with_fills(&a, Ok(r#"[{"orderId":"o1","qty":0.4}]"#));
        let (a_factory, a_cx) = start(&a, BUY_ONE);
        settle(1_100).await;
        a.query_answer_ms.set(2_000);
        let retiring = a_factory.book().clone();
        let retirement = tokio::task::spawn_local(async move {
            retiring.shutdown("owner A logged out").await;
        });
        settle(100).await;
        assert!(
            a.commands
                .borrow()
                .iter()
                .any(|command| matches!(command, Command::Query { .. }))
        );
        assert!(a.completes().is_empty(), "final fills are still in flight");
        assert!(!retirement.is_finished());

        let b = FakePort::new("hyperliquid");
        accept_with_fills(&b, Ok("[]"));
        let (b_factory, b_cx) = start(&b, BUY_ONE);
        settle(1_100).await;
        let b_events = b.emitted.borrow().clone();
        let b_id = b_factory.book().active_chasers()[0].id.clone();
        settle(3_000).await;
        retirement.await.unwrap();
        a_cx.scope.dispose();

        assert_eq!(a.completes().len(), 1);
        assert_eq!(a.completes()[0]["filled"], 0.4);
        assert_eq!(a.cancels(), vec!["o1".to_string()]);
        assert!(a_factory.book().active_chasers().is_empty());
        assert_eq!(b.placements(), vec![(100.0, 1.0)]);
        assert!(b.cancels().is_empty());
        assert_eq!(
            *b.emitted.borrow(),
            b_events,
            "A's fill/end stays on A's port"
        );
        assert_eq!(b_factory.book().active_chasers().len(), 1);
        assert_eq!(b_factory.book().active_chasers()[0].id, b_id);
        assert!(b.errors().is_empty());

        b_factory.book().shutdown("B's own stop").await;
        assert_eq!(b.completes().len(), 1);
        assert_eq!(b.completes()[0]["filled"], 0.0);
        assert_eq!(a.completes().len(), 1);
        b_cx.scope.dispose();
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn starts_beyond_the_account_cap_are_refused() {
    local(async {
        let port = FakePort::new("bybit");
        port.accept_placements();
        let (factory, cx) = start(&port, BUY_ONE);
        for _ in 1..MAX_CHASES_PER_ACCOUNT {
            factory.handle("chaser:start", BUY_ONE, &cx).unwrap();
        }
        let refused = factory.handle("chaser:start", BUY_ONE, &cx).unwrap_err();
        assert!(refused.contains("already active"), "{refused}");
        assert_eq!(
            factory.book().active_chasers().len(),
            MAX_CHASES_PER_ACCOUNT
        );
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_non_finite_price_stops_and_cleans_up_instead_of_panicking() {
    local(async {
        let port = FakePort::new("bybit");
        port.accept_placements();
        port.store
            .borrow_mut()
            .tickers
            .insert("BTCUSDT".into(), ticker(f64::NAN, f64::NAN));
        let (factory, _cx) = start(&port, BUY_ONE);
        settle(100).await;
        assert!(port.placements().is_empty());
        assert_eq!(port.completes()[0]["stopReason"], "No usable quote");
        assert!(factory.book().active_chasers().is_empty());
    })
    .await;
}

/// Placements are lost (unknown outcome); lookups answer with `lookup`.
fn lose_placements(port: &Rc<FakePort>, lookup: &'static str) {
    *port.responder.borrow_mut() = Box::new(move |command| match command {
        Command::PlaceOrders { .. } => Err(VenueError {
            outcome: Some(Outcome::Unknown),
            ..VenueError::new("timed out")
        }),
        Command::Query {
            query: safe_cex_engine::engine::Query::OrderByClientId { .. },
            ..
        } => Ok(lookup.into()),
        _ => Ok("null".into()),
    });
}

fn client_ids(port: &FakePort) -> Vec<Option<String>> {
    port.commands
        .borrow()
        .iter()
        .filter_map(|command| match command {
            Command::PlaceOrders { orders, .. } => Some(orders[0].client_order_id.clone()),
            _ => None,
        })
        .collect()
}

fn lookups(port: &FakePort) -> usize {
    port.commands
        .borrow()
        .iter()
        .filter(|command| {
            matches!(
                command,
                Command::Query {
                    query: safe_cex_engine::engine::Query::OrderByClientId { .. },
                    ..
                }
            )
        })
        .count()
}

#[tokio::test(start_paused = true)]
async fn a_lost_placement_found_open_is_adopted() {
    local(async {
        let port = FakePort::new("hyperliquid");
        lose_placements(
            &port,
            r#"{"found":true,"order":{"id":"o7","status":"open","filled":0}}"#,
        );
        let (factory, _cx) = start(&port, BUY_ONE);
        settle(1500).await;
        assert_eq!(port.placements().len(), 1);
        let id = client_ids(&port)[0].clone().unwrap();
        assert!(id.starts_with("0x") && id.len() == 34, "{id}");
        assert_eq!(
            factory.book().active_chasers()[0].current_order_ids,
            vec!["o7".to_string()]
        );
        assert!(port.completes().is_empty());
        let chase_id = factory.book().active_chasers()[0].id.clone();
        assert!(
            !factory
                .book()
                .progress(&chase_id)
                .unwrap()
                .order_may_be_open
        );
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_lost_placement_never_found_stops_after_the_lookups() {
    local(async {
        let port = FakePort::new("hyperliquid");
        lose_placements(&port, r#"{"found":false,"definitive":false}"#);
        let (factory, _) = start(&port, BUY_ONE);
        settle(10).await;
        let id = factory.book().active_chasers()[0].id.clone();
        let progress = factory.book().progress(&id).unwrap();
        assert!(progress.order_may_be_open);
        assert!(!progress.ended);
        settle(20_000).await;
        assert_eq!(port.placements().len(), 1);
        assert_eq!(lookups(&port), 4);
        assert_eq!(
            port.completes()[0]["stopReason"],
            UNCONFIRMED_ORDER_STOP_REASON
        );
        let progress = factory.book().progress(&id).unwrap();
        assert!(progress.order_may_be_open && progress.ended);
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_lost_placement_found_filled_counts_and_places_only_the_rest() {
    local(async {
        let port = FakePort::new("hyperliquid");
        let placed = Rc::new(Cell::new(0));
        let count = placed.clone();
        *port.responder.borrow_mut() = Box::new(move |command| match command {
            Command::PlaceOrders { .. } => {
                count.set(count.get() + 1);
                if count.get() == 1 {
                    return Err(VenueError {
                        outcome: Some(Outcome::Unknown),
                        ..VenueError::new("timed out")
                    });
                }
                Ok(r#"["o2"]"#.into())
            }
            Command::Query {
                query: safe_cex_engine::engine::Query::OrderByClientId { .. },
                ..
            } => Ok(
                r#"{"found":true,"order":{"id":"o1","status":"canceled","filled":0.25}}"#.into(),
            ),
            _ => Ok("null".into()),
        });
        let _chase = start(&port, BUY_ONE);
        settle(2000).await;
        let placements = port.placements();
        assert_eq!(placements.len(), 2);
        assert!((placements[1].1 - 0.75).abs() < 1e-9, "{placements:?}");
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_venue_without_client_id_lookup_places_without_one() {
    local(async {
        let port = FakePort::new("bybit");
        port.accept_placements();
        let _chase = start(&port, BUY_ONE);
        settle(10).await;
        assert_eq!(client_ids(&port), vec![None]);
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_hyperliquid_fill_event_lowers_the_remainder_before_replacement() {
    local(async {
        let port = FakePort::new("hyperliquid");
        port.accept_placements();
        let accept = std::mem::replace(
            &mut *port.responder.borrow_mut(),
            Box::new(|_| Ok("null".into())),
        );
        let accept = RefCell::new(accept);
        // REST knows nothing yet: it never lowers what the fill event counted.
        *port.responder.borrow_mut() = Box::new(move |command| match command {
            Command::Query { .. } => Ok("[]".into()),
            other => (accept.borrow_mut())(other),
        });
        let _chase = start(&port, BUY_ONE);
        settle(1100).await;
        let fill = Fill {
            id: None,
            order_id: "o1".into(),
            symbol: "BTCUSDT".into(),
            side: OrderSide::Buy,
            price: 100.0,
            amount: 0.4,
        };
        port.publish(Change {
            fills: vec![fill],
            ..Change::default()
        });
        settle(1100).await;
        port.set_ticker(101.0, 101.5);
        settle(100).await;
        assert_eq!(port.cancels(), vec!["o1".to_string()]);
        let placements = port.placements();
        assert_eq!(placements.len(), 2);
        assert_eq!(placements[1].0, 101.0);
        assert!((placements[1].1 - 0.6).abs() < 1e-9, "{placements:?}");
    })
    .await;
}

/// Placements land; fill lookups by order id answer with `fills`.
/// Fills reads answer `failures` times with `kind`, then with no fills.
fn fills_fail(port: &Rc<FakePort>, kind: ErrorKind, failures: u32) -> Rc<Cell<u32>> {
    port.accept_placements();
    let accept = RefCell::new(std::mem::replace(
        &mut *port.responder.borrow_mut(),
        Box::new(|_| Ok("null".into())),
    ));
    let reads = Rc::new(Cell::new(0));
    let seen = reads.clone();
    *port.responder.borrow_mut() = Box::new(move |command| match command {
        Command::Query {
            query: safe_cex_engine::engine::Query::Fills { .. },
            ..
        } => {
            seen.set(seen.get() + 1);
            if seen.get() <= failures {
                Err(VenueError::new("too many requests").kind(kind))
            } else {
                Ok("[]".into())
            }
        }
        other => (accept.borrow_mut())(other),
    });
    reads
}

#[tokio::test(start_paused = true)]
async fn a_rate_limited_fills_read_after_a_cancel_is_tried_again_and_the_chase_goes_on() {
    local(async {
        // Fills tracked, and a cancel answer that hides fills: the two paths that read.
        for venue in ["hyperliquid", "binance"] {
            let port = FakePort::new(venue);
            let reads = fills_fail(&port, ErrorKind::RateLimited, 2);
            let (_factory, _cx) = start(&port, BUY_ONE);
            settle(1100).await;
            port.set_ticker(101.0, 101.5);
            settle(10_000).await;
            assert!(reads.get() >= 3, "{venue}");
            assert_eq!(port.placements().len(), 2, "{venue} replaces its order");
            assert!(port.completes().is_empty(), "{venue}");
        }
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_fills_read_failing_past_its_bound_stops_and_says_why() {
    local(async {
        let port = FakePort::new("hyperliquid");
        let reads = fills_fail(&port, ErrorKind::Timeout, u32::MAX);
        let (_factory, _cx) = start(&port, BUY_ONE);
        settle(1100).await;
        port.set_ticker(101.0, 101.5);
        settle(10_000).await;
        assert!(port.completes().is_empty(), "still inside the bound");
        // The stop's own final read has the same bound before the completion.
        settle(30_000).await;
        assert!(reads.get() > 1);
        assert_eq!(port.placements().len(), 1);
        assert_eq!(
            port.completes()[0]["stopReason"],
            "Failed to reconcile fills after cancellation"
        );
        assert!(
            port.errors()
                .iter()
                .any(|text| text.contains("too many requests"))
        );
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_refused_fills_read_stops_at_once() {
    local(async {
        let port = FakePort::new("hyperliquid");
        let reads = fills_fail(&port, ErrorKind::Rejected, u32::MAX);
        // The cancel succeeded with the row still open, as the stream lags.
        port.cancels_find_nothing.set(true);
        let (_factory, _cx) = start(&port, BUY_ONE);
        settle(1100).await;
        port.set_ticker(101.0, 101.5);
        settle(100).await;
        // The requote's read and the completion's final read, one try each.
        assert_eq!(reads.get(), 2);
        assert_eq!(port.placements().len(), 1);
        assert_eq!(port.completes().len(), 1);
        assert_eq!(cancels_seen(&port), 1, "its cancel already succeeded");
    })
    .await;
}

fn accept_with_fills(port: &Rc<FakePort>, fills: Result<&'static str, &'static str>) {
    port.accept_placements();
    let accept = std::mem::replace(
        &mut *port.responder.borrow_mut(),
        Box::new(|_| Ok("null".into())),
    );
    let accept = RefCell::new(accept);
    *port.responder.borrow_mut() = Box::new(move |command| match command {
        Command::Query {
            query: safe_cex_engine::engine::Query::Fills { .. },
            ..
        } => fills.map(Into::into).map_err(VenueError::new),
        other => (accept.borrow_mut())(other),
    });
}

#[tokio::test(start_paused = true)]
async fn a_rejoin_reconciles_lost_fills_before_replacing() {
    local(async {
        let port = FakePort::new("bybit");
        accept_with_fills(&port, Ok(r#"[{"orderId":"o1","qty":0.4}]"#));
        let _chase = start(&port, BUY_ONE);
        settle(1100).await;
        port.publish(Change {
            resync: true,
            orders: true,
            positions: true,
            ..Change::default()
        });
        settle(10).await;
        port.set_ticker(101.0, 101.5);
        settle(100).await;
        let placements = port.placements();
        assert_eq!(placements.len(), 2);
        assert!((placements[1].1 - 0.6).abs() < 1e-9, "{placements:?}");
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn without_a_rejoin_a_row_venue_does_not_ask_rest() {
    local(async {
        let port = FakePort::new("bybit");
        accept_with_fills(&port, Ok(r#"[{"orderId":"o1","qty":0.4}]"#));
        let _chase = start(&port, BUY_ONE);
        settle(1100).await;
        port.set_ticker(101.0, 101.5);
        settle(100).await;
        assert_eq!(port.placements()[1].1, 1.0);
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_rejoin_on_a_venue_without_fill_lookup_falls_back_to_rows() {
    local(async {
        let port = FakePort::new("bybit");
        accept_with_fills(&port, Err("fills by order id are unsupported"));
        let _chase = start(&port, BUY_ONE);
        settle(1100).await;
        port.publish(Change {
            resync: true,
            orders: true,
            ..Change::default()
        });
        settle(10).await;
        port.set_ticker(101.0, 101.5);
        settle(100).await;
        assert_eq!(port.placements().len(), 2, "the chase keeps running");
        assert!(port.completes().is_empty());
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_part_seen_closed_then_dropped_does_not_overfill_the_requote() {
    local(async {
        let port = FakePort::new("bybit");
        port.without_symbol_cancel();
        accept_with_fills(&port, Ok("[]"));
        let weak = Rc::downgrade(&port);
        let mut inner = std::mem::replace(
            &mut *port.responder.borrow_mut(),
            Box::new(|_| Ok("[]".into())),
        );
        let placed = Cell::new(false);
        *port.responder.borrow_mut() = Box::new(move |command| match command {
            Command::PlaceOrders { orders, .. } if !placed.replace(true) => {
                let port = weak.upgrade().unwrap();
                let price = orders[0].price.unwrap();
                let mut store = port.store.borrow_mut();
                store
                    .orders
                    .push(order("o1", price, 0.5, 0.0, OrderStatus::Open));
                store
                    .orders
                    .push(order("o2", price, 0.5, 0.5, OrderStatus::Closed));
                Ok(r#"["o1","o2"]"#.into())
            }
            other => inner(other),
        });
        let (_factory, _cx) = start(&port, BUY_ONE);
        settle(1100).await;
        {
            let mut store = port.store.borrow_mut();
            store.orders.retain(|order| order.id != "o2");
            store.update_ids.orders += 1;
        }
        port.publish(Change {
            orders: true,
            ..Change::default()
        });
        settle(1_100).await;
        port.set_ticker(101.0, 101.5);
        settle(2_000).await;
        let total: f64 = port.placements()[1..]
            .iter()
            .map(|(_, amount)| amount)
            .sum();
        assert!(
            (total - 0.5).abs() < 1e-9,
            "replacement {:?}",
            port.placements()
        );
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_retried_refusal_of_a_partly_filled_order_stays_possibly_open() {
    local(async {
        let port = FakePort::new("bybit");
        accept_with_fills(&port, Ok(r#"[{"orderId":"o1","qty":0.2}]"#));
        let (factory, cx) = start(&port, BUY_ONE);
        settle(1100).await;
        port.update_order("o1", |order| {
            order.filled = 0.2;
            order.remaining = 0.8;
        });
        settle(10).await;
        let online = Rc::new(Cell::new(false));
        let flag = online.clone();
        let mut inner = std::mem::replace(
            &mut *port.responder.borrow_mut(),
            Box::new(|_| Ok("[]".into())),
        );
        *port.responder.borrow_mut() = Box::new(move |command| match command {
            Command::CancelOrders { .. } | Command::CancelOrdersWithSymbols { .. } => {
                Err(if flag.get() {
                    VenueError::new("API key has no permission to cancel")
                        .kind(ErrorKind::AuthPermission)
                        .outcome(Outcome::Rejected)
                } else {
                    transport_down()
                })
            }
            other => inner(other),
        });
        let id = stop(&factory, &cx);
        settle(5_000).await;
        online.set(true);
        settle(30_000).await;
        let progress = factory.book().progress(&id).unwrap();
        assert!(progress.ended);
        assert!(progress.order_may_be_open, "0.8 of o1 still rests");
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_retried_refusal_of_an_order_filled_at_its_rounded_size_says_filled() {
    local(async {
        let port = FakePort::new("binance");
        // The venue rests 0.333 of a 0.3333333 slice at its 0.001 step, and it all fills.
        accept_with_fills(&port, Ok(r#"[{"orderId":"o1","qty":0.333}]"#));
        let (factory, cx) = start(
            &port,
            r#"{"symbol":"BTCUSDT","size":0.3333333,"side":"buy","maxAttempts":10,"delay":0,"clientId":"c1"}"#,
        );
        settle(1100).await;
        let online = Rc::new(Cell::new(false));
        let flag = online.clone();
        let mut inner = std::mem::replace(
            &mut *port.responder.borrow_mut(),
            Box::new(|_| Ok("[]".into())),
        );
        *port.responder.borrow_mut() = Box::new(move |command| match command {
            Command::CancelOrders { .. } | Command::CancelOrdersWithSymbols { .. } => {
                Err(if flag.get() {
                    VenueError::new("Unknown order sent.")
                        .kind(ErrorKind::Rejected)
                        .outcome(Outcome::Rejected)
                } else {
                    transport_down()
                })
            }
            other => inner(other),
        });
        let id = stop(&factory, &cx);
        settle(30_000).await;
        online.set(true);
        settle(10_000).await;
        assert!(port.errors().is_empty(), "{:?}", port.errors());
        let progress = factory.book().progress(&id).unwrap();
        assert!(!progress.order_may_be_open, "o1 filled whole");
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_requote_part_seen_closed_then_dropped_does_not_overfill_the_next_requote() {
    local(async {
        let port = FakePort::new("bybit");
        port.without_symbol_cancel();
        accept_with_fills(&port, Ok("[]"));
        let weak = Rc::downgrade(&port);
        let mut inner = std::mem::replace(
            &mut *port.responder.borrow_mut(),
            Box::new(|_| Ok("[]".into())),
        );
        let placements = Cell::new(0);
        *port.responder.borrow_mut() = Box::new(move |command| match command {
            Command::PlaceOrders { orders, .. }
                if placements.replace(placements.get() + 1) == 1 =>
            {
                let port = weak.upgrade().unwrap();
                let price = orders[0].price.unwrap();
                let mut store = port.store.borrow_mut();
                store
                    .orders
                    .push(order("p1", price, 0.5, 0.0, OrderStatus::Open));
                store
                    .orders
                    .push(order("p2", price, 0.5, 0.5, OrderStatus::Closed));
                Ok(r#"["p1","p2"]"#.into())
            }
            other => inner(other),
        });
        let (_factory, _cx) = start(&port, BUY_ONE);
        settle(1100).await;
        port.set_ticker(101.0, 101.5);
        settle(10).await;
        {
            let mut store = port.store.borrow_mut();
            store.orders.retain(|order| order.id != "p2");
            store.update_ids.orders += 1;
        }
        port.publish(Change {
            orders: true,
            ..Change::default()
        });
        settle(1_100).await;
        port.set_ticker(102.0, 102.5);
        settle(2_000).await;
        let placed = port.placements();
        assert!(placed.len() >= 3, "{placed:?}");
        let total: f64 = placed[2..].iter().map(|(_, amount)| amount).sum();
        assert!((total - 0.5).abs() < 1e-9, "replacement {placed:?}");
    })
    .await;
}

// ---- Review B @327bcd19: placement-unit step ----
async fn retried_refusal_sized(
    venue: &'static str,
    payload: &'static str,
    fills: &'static str,
    contract_size: f64,
    amount_step: f64,
) -> (Progress, Vec<String>, Vec<String>) {
    let port = FakePort::new(venue);
    {
        let mut store = port.store.borrow_mut();
        let market = store.markets.get_mut("BTCUSDT").unwrap();
        market.contract_size = Some(contract_size);
        market.precision.amount = amount_step;
    }
    accept_with_fills(&port, Ok(fills));
    let (factory, cx) = start(&port, payload);
    settle(1100).await;
    let online = Rc::new(Cell::new(false));
    let flag = online.clone();
    let mut inner = std::mem::replace(
        &mut *port.responder.borrow_mut(),
        Box::new(|_| Ok("[]".into())),
    );
    *port.responder.borrow_mut() = Box::new(move |command| match command {
        Command::CancelOrders { .. } | Command::CancelOrdersWithSymbols { .. } => {
            Err(if flag.get() {
                VenueError::new("API key has no permission to cancel")
                    .kind(ErrorKind::AuthPermission)
                    .outcome(Outcome::Rejected)
            } else {
                transport_down()
            })
        }
        other => inner(other),
    });
    let id = stop(&factory, &cx);
    settle(5_000).await;
    {
        let mut store = port.store.borrow_mut();
        store.orders.retain(|order| order.id != "o1");
        store.update_ids.orders += 1;
    }
    online.set(true);
    settle(30_000).await;
    (
        factory.book().progress(&id).unwrap(),
        warnings(&port),
        port.errors(),
    )
}

// MEXC places contracts (vol_unit 1) but its precision.amount is in base:
// contract_size * vol_unit = 100. 100 of 120 contracts filled; 20 still rest.
#[tokio::test(start_paused = true)]
async fn review_b_mexc_partial_fill_is_not_read_full_by_a_base_unit_step() {
    local(async {
        let (progress, warnings, errors) = retried_refusal_sized(
            "mexc",
            r#"{"symbol":"BTCUSDT","size":120,"side":"buy","maxAttempts":10,"delay":0,"clientId":"c1"}"#,
            r#"[{"orderId":"o1","qty":10000}]"#,
            100.0,
            100.0,
        )
        .await;
        assert!(progress.ended);
        assert!(progress.order_may_be_open, "20 contracts may rest: {warnings:?} {errors:?}");
    })
    .await;
}

// Same market: all 150 contracts filled, but 150 rounds to 200 by the base step.
#[tokio::test(start_paused = true)]
async fn review_b_mexc_whole_fill_is_not_reported_open_by_a_base_unit_step() {
    local(async {
        let (progress, warnings, errors) = retried_refusal_sized(
            "mexc",
            r#"{"symbol":"BTCUSDT","size":150,"side":"buy","maxAttempts":10,"delay":0,"clientId":"c1"}"#,
            r#"[{"orderId":"o1","qty":15000}]"#,
            100.0,
            100.0,
        )
        .await;
        assert!(progress.ended);
        assert!(!progress.order_may_be_open, "150 contracts filled whole: {warnings:?} {errors:?}");
    })
    .await;
}

// OKX rounds its contracts by lotSz as is: 0.33 rests as 0.3, and 0.003 base is all of it.
#[tokio::test(start_paused = true)]
async fn an_okx_fill_of_its_lot_rounded_size_says_settled() {
    local(async {
        let (progress, warnings, errors) = retried_refusal_sized(
            "okx",
            r#"{"symbol":"BTCUSDT","size":0.33,"side":"buy","maxAttempts":10,"delay":0,"clientId":"c1"}"#,
            r#"[{"orderId":"o1","qty":0.003}]"#,
            0.01,
            0.1,
        )
        .await;
        assert!(progress.ended);
        assert!(!progress.order_may_be_open, "{warnings:?} {errors:?}");
    })
    .await;
}

// A MEXC vol_unit of 10 contracts: 154 rests as 150, and all 150 filled.
#[tokio::test(start_paused = true)]
async fn a_mexc_fill_of_its_vol_unit_rounded_size_says_settled() {
    local(async {
        let (progress, warnings, errors) = retried_refusal_sized(
            "mexc",
            r#"{"symbol":"BTCUSDT","size":154,"side":"buy","maxAttempts":10,"delay":0,"clientId":"c1"}"#,
            r#"[{"orderId":"o1","qty":15000}]"#,
            100.0,
            1000.0,
        )
        .await;
        assert!(progress.ended);
        assert!(!progress.order_may_be_open, "{warnings:?} {errors:?}");
    })
    .await;
}

// A step above the placement rounds it to nothing: fills never settle it.
#[tokio::test(start_paused = true)]
async fn a_step_above_the_placement_stays_possibly_open() {
    local(async {
        let (progress, warnings, errors) = retried_refusal_sized(
            "bybit",
            r#"{"symbol":"BTCUSDT","size":0.3,"side":"buy","maxAttempts":10,"delay":0,"clientId":"c1"}"#,
            r#"[{"orderId":"o1","qty":0.3}]"#,
            1.0,
            1.0,
        )
        .await;
        assert!(progress.ended);
        assert!(progress.order_may_be_open, "{warnings:?} {errors:?}");
    })
    .await;
}

// Review A @6039a96d (5): the OKX lot case refused at once, not retried: its row
// gone, emit_complete must settle 0.3 of 0.33 as filled, as the retried path does.
#[tokio::test(start_paused = true)]
async fn review_a_an_okx_fill_of_its_lot_rounded_size_refused_at_once_says_settled() {
    local(async {
        let port = FakePort::new("okx");
        {
            let mut store = port.store.borrow_mut();
            let market = store.markets.get_mut("BTCUSDT").unwrap();
            market.contract_size = Some(0.01);
            market.precision.amount = 0.1;
        }
        accept_with_fills(&port, Ok(r#"[{"orderId":"o1","qty":0.003}]"#));
        let (factory, cx) = start(
            &port,
            r#"{"symbol":"BTCUSDT","size":0.33,"side":"buy","maxAttempts":10,"delay":0,"clientId":"c1"}"#,
        );
        settle(1100).await;
        let mut inner = std::mem::replace(
            &mut *port.responder.borrow_mut(),
            Box::new(|_| Ok("[]".into())),
        );
        *port.responder.borrow_mut() = Box::new(move |command| match command {
            Command::CancelOrders { .. } | Command::CancelOrdersWithSymbols { .. } => Err(
                VenueError::new("API key has no permission to cancel")
                    .kind(ErrorKind::AuthPermission)
                    .outcome(Outcome::Rejected),
            ),
            other => inner(other),
        });
        {
            let mut store = port.store.borrow_mut();
            store.orders.retain(|order| order.id != "o1");
            store.update_ids.orders += 1;
        }
        let id = stop(&factory, &cx);
        settle(30_000).await;
        let progress = factory.book().progress(&id).unwrap();
        assert!(progress.ended);
        assert!(
            !progress.order_may_be_open,
            "{:?} {:?}",
            warnings(&port),
            port.errors()
        );
    })
    .await;
}

#[cfg(feature = "options")]
#[tokio::test(start_paused = true)]
async fn an_option_symbol_is_refused_at_start_and_a_perp_still_chases() {
    local(async {
        let port = FakePort::new("bybit");
        port.accept_placements();
        port.store
            .borrow_mut()
            .option_symbols
            .insert("BTCUSDT".into());
        let cx = AlgoCx::new(port.clone(), Scope::new());
        let factory = ChaserFactory::new(cx.clone());
        let refused = factory.handle("chaser:start", BUY_ONE, &cx).unwrap_err();
        assert_eq!(
            refused,
            "Chase isn’t available for options: BTCUSDT is an option market. Place a limit order instead."
        );
        assert_eq!(refused, safe_cex_algos::option_refusal("Chase", "BTCUSDT"));
        // TWAP slices start through start_with_id: refused the same way.
        let options = serde_json::from_str(BUY_ONE).unwrap();
        let slice = factory.book().start_with_id("twap-1".into(), options);
        assert_eq!(slice.unwrap_err(), refused);
        settle(100).await;
        assert!(port.placements().is_empty());
        assert!(factory.book().active_chasers().is_empty());

        port.store.borrow_mut().option_symbols.clear();
        factory.handle("chaser:start", BUY_ONE, &cx).unwrap();
        settle(100).await;
        assert_eq!(port.placements().len(), 1, "a perp chase is unchanged");
    })
    .await;
}
