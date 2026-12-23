//! TEAL-1034: a typed nuke past its limit still cleans up its chases and TWAPs, and nothing
//! else. A real algo host and account, with a venue whose answers can be late or refused.
use super::*;
use crate::order_actions::{ActionDeadline, NukeReceipt};
use safe_cex_engine::book::Book;
use safe_cex_engine::model::{
    InstrumentClassification, Limits, Market, MinMax, Order, OrderSide, Position, PositionSide,
    Precision, Ticker,
};
use safe_cex_engine::{Cx, HttpRequest, Response, SocketId, TimerId, Venue};
use safe_cex_native::{Events, Host, HostEvent, ServerConfig, Transport};
use serde_json::json;
use std::sync::Mutex;

/// How long the nuke has left when it starts.
const LIMIT_MS: u64 = 1_000;
/// A placement still unanswered when the nuke's time is up.
const LATE_MS: f64 = 2_500.;

#[derive(Clone, Default)]
struct Quiet;
impl Transport for Quiet {
    fn connect(
        &self,
        socket: SocketId,
        _: String,
        events: Events,
    ) -> mpsc::UnboundedSender<String> {
        let _ = events.send(HostEvent::WsOpened(socket));
        mpsc::unbounded_channel().0
    }
    fn request(&self, _: HttpRequest, _: Events) {}
}

type Answer = (f64, Result<(), Outcome>);

/// The scripted answers, by order ID; an order's ID is `order-<its size>`.
#[derive(Default)]
struct Script {
    place_ms: HashMap<String, f64>,
    /// Successive answers to an order's cancels; the last one repeats.
    cancels: HashMap<String, Vec<Answer>>,
    /// The long position the account holds, and whether it closes before the late orders land.
    position: bool,
    position_closes: bool,
    log: Vec<(Instant, String)>,
}

struct SlowVenue {
    book: Book,
    script: Arc<Mutex<Script>>,
    waiting: HashMap<TimerId, (CommandId, Command, Result<(), Outcome>)>,
}

fn order(id: &str, kind: OrderType, amount: f64, reduce_only: bool) -> Order {
    Order {
        id: id.into(),
        parent_id: None,
        status: OrderStatus::Open,
        symbol: "BTCUSDT".into(),
        kind,
        side: OrderSide::Sell,
        price: 60_000.,
        amount,
        filled: 0.,
        remaining: amount,
        reduce_only,
        close: None,
        client_order_id: None,
        time_in_force: None,
        last_update: 0.,
        trigger_type: None,
        take_profit: None,
        stop_loss: None,
        extra: None,
    }
}

fn cancelled_ids(command: &Command) -> Vec<String> {
    match command {
        Command::CancelOrders { ids, .. } => ids.clone(),
        Command::CancelOrdersWithSymbols { orders, .. } => {
            orders.iter().map(|order| order.id.clone()).collect()
        }
        _ => Vec::new(),
    }
}

impl SlowVenue {
    fn settle(&mut self, cx: &mut Cx<'_, ()>, command: Command, answer: Result<(), Outcome>) {
        let id = command.completion_id().unwrap();
        if let Err(outcome) = answer {
            cx.fail(id, VenueError::new("synthetic refusal").outcome(outcome));
            return;
        }
        if let Command::PlaceOrders { orders, .. } = &command {
            if self.script.lock().unwrap().position_closes {
                cx.store.set_positions(Vec::new());
                cx.store.reconcile_positions(true);
            }
            let mut ids = Vec::new();
            for opts in orders {
                let id = format!("order-{}", opts.amount);
                let reduce_only = opts.reduce_only == Some(true);
                cx.store
                    .upsert_order(order(&id, OrderType::Limit, opts.amount, reduce_only));
                ids.push(id);
            }
            cx.done(id, json!(ids).to_string());
            return;
        }
        for cancelled in cancelled_ids(&command) {
            cx.store
                .update_order(&cancelled, |row| row.status = OrderStatus::Canceled);
        }
        cx.done(id, "null".into());
    }
}

impl Venue for SlowVenue {
    fn answers_cancel_with_symbols(&self) -> bool {
        true
    }
    fn capabilities(&self) -> safe_cex_engine::Capabilities {
        safe_cex_engine::Capabilities::BASE
    }
    type Pending = ();
    fn start(&mut self, cx: &mut Cx<'_, ()>) {
        cx.store.set_markets(vec![Market {
            id: "BTCUSDT".into(),
            symbol: "BTCUSDT".into(),
            pretty_symbol: None,
            base: "BTC".into(),
            quote: "USDT".into(),
            active: true,
            precision: Precision {
                amount: 0.001,
                price: 0.1,
            },
            limits: Limits {
                amount: MinMax {
                    min: 0.001,
                    max: 1000.,
                },
                leverage: MinMax { min: 1., max: 100. },
                price: None,
            },
            contract_size: None,
            is_expiring: None,
            is_inverse: None,
            is_spot: None,
            is_perpetual: Some(true),
            is_read_only: None,
            isolated_only: None,
            reduce_only_market: false,
            taker_fee: None,
            maker_fee: None,
        }]);
        cx.store.set_tickers(vec![Ticker {
            id: "BTCUSDT".into(),
            symbol: "BTCUSDT".into(),
            bid: 60_000.,
            ask: 60_000.1,
            last: 60_000.,
            mark: 60_000.,
            index: 60_000.,
            mid_price: None,
            percentage: 0.,
            open_interest: 0.,
            funding_rate: 0.,
            funding_time: 0.,
            volume: 0.,
            quote_volume: 0.,
        }]);
        // Without a classification a close is refused before the limit is ever asked.
        cx.store
            .set_instrument_classifications(vec![InstrumentClassification {
                market: 0,
                symbol_type: None,
                market_region: None,
                underlying_ticker: None,
            }]);
        let held = self.script.lock().unwrap().position;
        cx.store.set_orders(if held {
            vec![order("the-stop", OrderType::StopLoss, 1., true)]
        } else {
            Vec::new()
        });
        cx.store.set_positions(if held {
            vec![Position {
                id: "BTCUSDT-long".into(),
                symbol: "BTCUSDT".into(),
                side: PositionSide::Long,
                entry_price: 60_000.,
                notional: 60_000.,
                leverage: 10.,
                margin_type: None,
                position_mode: None,
                unrealized_pnl: 0.,
                realized_pnl: None,
                contracts: 1.,
                liquidation_price: 0.,
                margin_size: None,
                last_update: None,
            }]
        } else {
            Vec::new()
        });
        cx.store.reconcile_positions(true);
        cx.connect("test");
    }
    fn on_open(&mut self, _: &mut Cx<'_, ()>, _: SocketId) {}
    fn on_message(&mut self, _: &mut Cx<'_, ()>, _: SocketId, _: &str) {}
    fn on_close(&mut self, _: &mut Cx<'_, ()>, _: SocketId, _: u16) {}
    fn on_response(&mut self, _: &mut Cx<'_, ()>, _: (), _: Response<'_>) {}
    fn on_request_failed(&mut self, _: &mut Cx<'_, ()>, _: (), _: &str) {}
    fn on_timer(&mut self, cx: &mut Cx<'_, ()>, timer: TimerId) {
        if let Some((_, command, answer)) = self.waiting.remove(&timer) {
            self.settle(cx, command, answer);
        }
    }
    fn on_command(&mut self, cx: &mut Cx<'_, ()>, command: Command) {
        let Some(id) = command.completion_id() else {
            return;
        };
        let (delay, answer) = {
            let mut script = self.script.lock().unwrap();
            let (text, planned) = match &command {
                Command::PlaceOrders { orders, .. } => {
                    let id = format!("order-{}", orders[0].amount);
                    let delay = script.place_ms.get(&id).copied().unwrap_or(0.);
                    (format!("place {id}"), (delay, Ok(())))
                }
                Command::Query { .. } => ("query".into(), (0., Ok(()))),
                command => match cancelled_ids(command).first() {
                    Some(id) => {
                        let planned = script.cancels.get_mut(id).map_or((0., Ok(())), |answers| {
                            if answers.len() > 1 {
                                answers.remove(0)
                            } else {
                                answers[0]
                            }
                        });
                        (
                            format!("cancel {}", cancelled_ids(command).join(",")),
                            planned,
                        )
                    }
                    None => (format!("{command:?}"), (0., Ok(()))),
                },
            };
            script.log.push((Instant::now(), text));
            planned
        };
        if delay > 0. {
            self.waiting
                .insert(cx.set_timer(delay), (id, command, answer));
        } else {
            self.settle(cx, command, answer);
        }
    }
    fn book(&self, _: &str) -> Option<&Book> {
        Some(&self.book)
    }
    fn books(&self) -> Box<dyn Iterator<Item = (&str, &Book)> + '_> {
        Box::new(std::iter::once(("BTCUSDT", &self.book)))
    }
}

struct Ended {
    /// What the venue was sent within the nuke's limit, and after it.
    in_time: Vec<String>,
    late: Vec<String>,
    /// The nuke's own answer.
    receipt: Value,
    /// Every error and warning shown to the user.
    told: String,
}

impl Ended {
    fn sends(&self, text: &str) -> usize {
        self.in_time
            .iter()
            .chain(&self.late)
            .filter(|sent| *sent == text)
            .count()
    }
    fn message(&self) -> &str {
        self.receipt["error"]["message"].as_str().unwrap_or("")
    }
}

fn chase(size: f64, reduce_only: bool) -> (&'static str, Value) {
    (
        "chaser:start",
        json!({"symbol":"BTCUSDT","size":size,"side":"sell","maxAttempts":1000,
            "reduceOnly":reduce_only,"delay":500}),
    )
}

/// Two limit slices of half the size, the second long after the test.
fn twap(size: f64, reduce_only: bool) -> (&'static str, Value) {
    (
        "twap:start",
        json!({"accountName":"acct","activeMarket":{"symbol":"BTCUSDT"},"size":size,"duration":60,
            "ordersCount":2,"side":"sell","chaserDelay":500,"reduceOnly":reduce_only,
            "randomnessPercentage":0,"useLimitOrders":true,"useChaserOrders":false}),
    )
}

/// Starts the algos, then nukes with [`LIMIT_MS`] left, and waits for the nuke's answer.
async fn nuke(script: Script, algos: Vec<(&'static str, Value)>) -> Ended {
    nuke_mode("all", script, algos).await
}

async fn nuke_mode(mode: &'static str, script: Script, algos: Vec<(&'static str, Value)>) -> Ended {
    let script = Arc::new(Mutex::new(script));
    let engine = safe_cex_engine::test_support::seeded_engine(SlowVenue {
        book: Book::default(),
        script: script.clone(),
        waiting: HashMap::new(),
    });
    let config = ServerConfig {
        flush_every: Duration::from_millis(1),
        ..ServerConfig::default()
    };
    let (handle, _task) = safe_cex_native::spawn_account(Host::new(engine, Quiet), config).unwrap();
    let (inbox, inbox_rx) = mpsc::unbounded_channel();
    let owner = Arc::new(crate::twap_owner::Binding::new("u"));
    let told: Arc<Mutex<String>> = Arc::default();
    let heard = told.clone();
    tokio::task::spawn_local(run(
        handle,
        1,
        crate::audit::Who {
            user: "u".into(),
            account: "acct".into(),
            venue: "bybit".into(),
        },
        Box::new(|_| {}),
        Box::new(move |text| {
            if let Some(text) = text {
                let frame: Value = serde_json::from_str(&text).unwrap();
                if matches!(frame["d"]["op"].as_str(), Some("error" | "warning")) {
                    heard.lock().unwrap().push_str(&text);
                }
            }
            Holding {
                live: vec![1],
                parked: false,
                client_writes_auto_stop: true,
                maintaining_holds: 0,
            }
        }),
        None,
        crate::accounts::PlacedSymbols::default(),
        Arc::new(AtomicBool::new(true)),
        Default::default(),
        owner.clone(),
        inbox_rx,
    ));
    tokio::time::sleep(Duration::from_millis(100)).await;
    for (op, data) in algos {
        inbox
            .send(AlgoInput::Op {
                op: op.into(),
                data: data.to_string(),
                origin: "socket:1".into(),
                twap_owner: owner.snapshot(),
                action: None,
            })
            .unwrap_or_else(|_| panic!("algo host alive"));
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    let (out, mut receipts, _) = crate::out::Out::channel(64);
    let hex = format!("{:012x}", crate::accounts::now_ms());
    let id = format!("{}-{}-7101-8101-010101010101", &hex[..8], &hex[8..]);
    let started = Instant::now();
    let deadline = ActionDeadline::new(&id, 10_000. - LIMIT_MS as f64, started).unwrap();
    inbox
        .send(AlgoInput::Nuke {
            mode,
            request_id: "r-nuke".into(),
            action: Some(Box::new(NukeReceipt::new(
                out,
                "acct".into(),
                json!(id),
                1,
                deadline,
                None,
            ))),
        })
        .unwrap_or_else(|_| panic!("algo host alive"));
    let receipt = tokio::time::timeout(Duration::from_secs(40), receipts.recv())
        .await
        .expect("a nuke always ends")
        .unwrap();
    let receipt = serde_json::from_str::<Value>(&receipt).unwrap()["d"].clone();
    // Anything still sent after the answer counts too.
    tokio::time::sleep(Duration::from_millis(700)).await;
    let limit = started + Duration::from_millis(LIMIT_MS);
    let (in_time, late): (Vec<_>, Vec<_>) = script
        .lock()
        .unwrap()
        .log
        .drain(..)
        .filter(|(_, text)| text != "query")
        .partition(|(at, _)| *at < limit);
    let texts = |rows: Vec<(Instant, String)>| rows.into_iter().map(|(_, text)| text).collect();
    let told = told.lock().unwrap().clone();
    let _ = inbox.send(AlgoInput::Dispose {
        reason: "account disposed".into(),
        server_stopped: None,
        stopped: None,
        signer_failed: false,
    });
    Ended {
        in_time: texts(in_time),
        late: texts(late),
        receipt,
        told,
    }
}

/// The chase's and the TWAP's orders land once the nuke's time is up.
fn late_orders() -> Script {
    Script {
        place_ms: HashMap::from([
            ("order-0.02".to_owned(), LATE_MS),
            ("order-0.05".to_owned(), LATE_MS),
        ]),
        ..Script::default()
    }
}

#[tokio::test]
async fn orders_landing_after_the_limit_are_cancelled_and_nothing_new_is_sent() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let ended = nuke(
                Script {
                    position: true,
                    ..late_orders()
                },
                vec![chase(0.02, false), twap(0.1, false)],
            )
            .await;
            assert_eq!(ended.in_time.len(), 2, "{:?}", ended.in_time);
            // Only the two algo orders: no close, no symbol cancel, and the stop is left alone.
            let mut late = ended.late.clone();
            late.sort();
            assert_eq!(late, ["cancel order-0.02", "cancel order-0.05"]);
            assert_eq!(ended.receipt["outcome"], "unknown", "{}", ended.receipt);
            assert!(!ended.message().contains("may still be open"));
        })
        .await;
}

/// A chase and a TWAP slice resting when the nuke starts, whose cancels get `answers`.
fn resting(answers: Vec<Answer>) -> Script {
    Script {
        cancels: HashMap::from([
            ("order-0.02".to_owned(), answers.clone()),
            ("order-0.05".to_owned(), answers),
        ]),
        ..Script::default()
    }
}

#[tokio::test]
async fn slow_cancels_answered_after_the_limit_are_waited_for_and_every_chase_gets_one() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let mut script = resting(vec![(LATE_MS, Ok(()))]);
            script
                .cancels
                .insert("order-0.03".into(), vec![(LATE_MS, Ok(()))]);
            let ended = nuke(
                script,
                vec![chase(0.02, false), chase(0.03, false), twap(0.1, false)],
            )
            .await;
            for id in ["order-0.02", "order-0.03", "order-0.05"] {
                assert_eq!(ended.sends(&format!("cancel {id}")), 1, "{id}");
                assert!(!ended.told.contains(id), "{}", ended.told);
                assert!(!ended.message().contains(id), "{}", ended.receipt);
            }
            assert!(ended.late.is_empty(), "{:?}", ended.late);
        })
        .await;
}

#[tokio::test]
async fn an_unsent_cancel_is_tried_three_times_and_an_unknown_one_never_again() {
    tokio::task::LocalSet::new()
        .run_until(async {
            // Refused twice before sending, then accepted.
            let recovers = nuke(
                resting(vec![
                    (0., Err(Outcome::NotSent)),
                    (0., Err(Outcome::NotSent)),
                    (0., Ok(())),
                ]),
                vec![chase(0.02, false), twap(0.1, false)],
            );
            let never_sent = nuke(
                resting(vec![(0., Err(Outcome::NotSent))]),
                vec![chase(0.02, false), twap(0.1, false)],
            );
            let unknown = nuke(
                resting(vec![(LATE_MS, Err(Outcome::Unknown))]),
                vec![chase(0.02, false), twap(0.1, false)],
            );
            let (recovers, never_sent, unknown) = tokio::join!(recovers, never_sent, unknown);
            for id in ["order-0.02", "order-0.05"] {
                let cancel = format!("cancel {id}");
                assert_eq!(recovers.sends(&cancel), 3, "{id}");
                assert!(!recovers.message().contains(id), "{}", recovers.receipt);
                assert_eq!(never_sent.sends(&cancel), 3, "{id}");
                assert_eq!(unknown.sends(&cancel), 1, "{id}");
                for ended in [&never_sent, &unknown] {
                    assert!(ended.message().contains("may still be open"));
                    assert!(ended.message().contains(id), "{}", ended.receipt);
                    assert!(ended.told.contains(id), "{}", ended.told);
                }
            }
        })
        .await;
}

#[tokio::test]
async fn a_late_reduce_only_order_is_cancelled_only_once_its_position_is_closed() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let run = |position_closes| {
                nuke(
                    Script {
                        position: true,
                        position_closes,
                        ..late_orders()
                    },
                    vec![chase(0.02, true), twap(0.1, true)],
                )
            };
            let (open, closed) = tokio::join!(run(false), run(true));
            assert!(open.late.is_empty(), "{:?}", open.late);
            assert!(open.message().contains("may still be open"));
            for id in ["order-0.02", "order-0.05"] {
                assert!(open.message().contains(id), "{}", open.receipt);
                assert_eq!(closed.sends(&format!("cancel {id}")), 1, "{id}");
                assert!(!closed.message().contains(id), "{}", closed.receipt);
            }
            for ended in [&open, &closed] {
                assert_eq!(ended.sends("cancel the-stop"), 0);
                assert!(!ended.late.iter().any(|sent| sent.starts_with("place")));
            }
        })
        .await;
}

#[tokio::test]
async fn stopping_the_algos_is_not_confirmed_while_one_of_their_orders_may_be_open() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let left = nuke_mode(
                "algos",
                resting(vec![(0., Err(Outcome::Unknown))]),
                vec![chase(0.02, false)],
            );
            let clean = nuke_mode("algos", Script::default(), vec![chase(0.02, false)]);
            let (left, clean) = tokio::join!(left, clean);
            assert_eq!(left.receipt["outcome"], "unknown", "{}", left.receipt);
            assert!(left.message().contains("order-0.02"), "{}", left.receipt);
            assert_eq!(clean.receipt["outcome"], "applied", "{}", clean.receipt);
        })
        .await;
}

#[test]
fn only_a_cancel_that_removes_risk_may_be_late() {
    let position = |contracts| Position {
        id: "BTCUSDT-long".into(),
        symbol: "BTCUSDT".into(),
        side: PositionSide::Long,
        entry_price: 60_000.,
        notional: contracts * 60_000.,
        leverage: 10.,
        margin_type: None,
        position_mode: None,
        unrealized_pnl: 0.,
        realized_pnl: None,
        contracts,
        liquidation_price: 0.,
        margin_size: None,
        last_update: None,
    };
    let loaded = |complete| {
        Some(safe_cex_engine::model::Loaded {
            positions: true,
            positions_complete: complete,
            ..Default::default()
        })
    };
    let mut store = AlgoStore {
        orders: vec![
            order("entry", OrderType::Limit, 1., false),
            order("reducing", OrderType::Limit, 1., true),
            order("stop", OrderType::StopLoss, 1., false),
            order("target", OrderType::TakeProfit, 1., false),
            order("trailing", OrderType::TrailingStopLoss, 1., false),
        ],
        positions: vec![position(1.)],
        loaded: loaded(true),
        ..AlgoStore::default()
    };
    let cancel = |ids: &[&str]| Command::CancelOrders {
        command: 1,
        ids: ids.iter().map(|id| (*id).to_owned()).collect(),
    };
    let protective = ["reducing", "stop", "target", "trailing"];
    assert!(cancel_removes_risk(&store, &cancel(&["entry"]), None));
    // The algo knows its order can only reduce, even before the store has its row.
    assert!(!cancel_removes_risk(
        &store,
        &cancel(&["no-row"]),
        Some("BTCUSDT")
    ));
    for id in protective {
        assert!(!cancel_removes_risk(&store, &cancel(&[id]), None), "{id}");
        assert!(!cancel_removes_risk(&store, &cancel(&["entry", id]), None));
    }
    // An empty position list proves nothing until the account's positions are complete.
    store.positions.clear();
    store.loaded = loaded(false);
    assert!(!cancel_removes_risk(&store, &cancel(&["stop"]), None));
    store.loaded = loaded(true);
    for id in protective {
        assert!(cancel_removes_risk(&store, &cancel(&[id]), None), "{id}");
    }
    let symbol_wide = Command::CancelSymbolOrders {
        command: 1,
        symbol: "BTCUSDT".into(),
    };
    assert!(!cancel_removes_risk(&store, &symbol_wide, None));
}
