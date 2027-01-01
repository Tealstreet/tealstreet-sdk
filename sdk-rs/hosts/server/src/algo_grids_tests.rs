//! Grids on the account's own algo host, over a simulated venue. Nothing reaches a network.
use super::*;
use crate::algos::{AlgoInput, Holding, Running, StopNotice, run_with_identity};
use safe_cex_engine::book::Book;
use safe_cex_engine::engine::Query;
use safe_cex_engine::model::{
    Balance, Limits, MinMax, Order, OrderSide, OrderStatus, OrderType, Position, PositionSide,
    Precision, Ticker,
};
use safe_cex_engine::{Cx, HttpRequest, Response, SocketId, TimerId, Venue, VenueError};
use safe_cex_native::{Events, Host as NativeHost, HostEvent, ServerConfig, Transport};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc;
use tokio::task::LocalSet;

const SYMBOL: &str = "BTC";

#[derive(Clone)]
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
    fn request(&self, _: HttpRequest, _: Events) {
        panic!("the test venue never requests HTTP")
    }
}

/// What a test changes about the venue, and what the venue was sent.
#[derive(Default)]
struct Script {
    sent: Mutex<Vec<String>>,
    /// Leverage reads fail.
    no_leverage: AtomicBool,
    /// The account trades at its highest leverage.
    most_leverage: AtomicBool,
    /// Cancels are never answered.
    deaf: AtomicBool,
}

impl Script {
    fn count(&self, what: &str) -> usize {
        let sent = self.sent.lock().unwrap();
        sent.iter().filter(|sent| *sent == what).count()
    }
}

struct GridVenue {
    book: Book,
    script: Arc<Script>,
    next: u64,
    /// The stop price the last level carried.
    stop: f64,
    /// Cancelled orders, which the venue can still look up.
    gone: Vec<Order>,
}

fn market() -> Market {
    Market {
        id: SYMBOL.into(),
        symbol: SYMBOL.into(),
        pretty_symbol: None,
        base: SYMBOL.into(),
        quote: "USDC".into(),
        active: true,
        precision: Precision {
            amount: 0.001,
            price: 0.1,
        },
        limits: Limits {
            amount: MinMax {
                min: 0.001,
                max: 1e9,
            },
            leverage: MinMax { min: 1., max: 50. },
            price: None,
        },
        contract_size: None,
        is_expiring: None,
        is_inverse: None,
        is_spot: None,
        is_perpetual: None,
        is_read_only: None,
        isolated_only: None,
        reduce_only_market: true,
        taker_fee: Some(0.00045),
        maker_fee: Some(0.00015),
    }
}

fn ticker(mark: f64) -> Ticker {
    Ticker {
        id: SYMBOL.into(),
        symbol: SYMBOL.into(),
        bid: mark - 0.1,
        ask: mark + 0.1,
        last: mark,
        mark,
        index: mark,
        mid_price: None,
        percentage: 0.,
        open_interest: 0.,
        funding_rate: 0.,
        funding_time: 0.,
        volume: 0.,
        quote_volume: 0.,
    }
}

impl Venue for GridVenue {
    type Pending = ();
    fn order_minimum(
        &self,
        market: &safe_cex_engine::model::Market,
        _: OrderType,
    ) -> safe_cex_engine::order_minimum::OrderMinimum {
        safe_cex_engine::order_minimum::OrderMinimum {
            value: 10.0,
            ..safe_cex_engine::order_minimum::OrderMinimum::of_market(market)
        }
    }
    fn answers_cancel_with_symbols(&self) -> bool {
        true
    }
    fn capabilities(&self) -> safe_cex_engine::Capabilities {
        safe_cex_engine::Capabilities::BASE
    }
    fn added_fee_rate(&self) -> f64 {
        0.0001
    }
    fn start(&mut self, cx: &mut Cx<'_, ()>) {
        cx.store.set_markets(vec![market()]);
        cx.store.set_tickers(vec![ticker(1_000.)]);
        cx.store.set_balance(Balance {
            used: 0.,
            free: 100_000.,
            total: 100_000.,
            upnl: 0.,
        });
        cx.store.set_orders(Vec::new());
        cx.store.set_positions(Vec::new());
        cx.store.reconcile_positions(true);
        // As Hyperliquid seeds it: a guess, not the account's own.
        cx.store
            .update_setting(SYMBOL, |setting| setting.leverage = 20.);
        cx.connect("test");
    }
    fn on_open(&mut self, _: &mut Cx<'_, ()>, _: SocketId) {}
    fn on_message(&mut self, _: &mut Cx<'_, ()>, _: SocketId, _: &str) {}
    fn on_close(&mut self, _: &mut Cx<'_, ()>, _: SocketId, _: u16) {}
    fn on_response(&mut self, _: &mut Cx<'_, ()>, _: (), _: Response<'_>) {}
    fn on_request_failed(&mut self, _: &mut Cx<'_, ()>, _: (), _: &str) {}
    fn on_timer(&mut self, _: &mut Cx<'_, ()>, _: TimerId) {}
    fn on_command(&mut self, cx: &mut Cx<'_, ()>, command: Command) {
        let Some(id) = command.completion_id() else {
            return;
        };
        let name = match &command {
            Command::PlaceOrders { .. } => "place",
            Command::CancelOrdersWithSymbols { .. } | Command::CancelSymbolOrders { .. } => {
                "cancel"
            }
            Command::FetchLeverage { .. } => "leverage",
            _ => "other",
        };
        self.script.sent.lock().unwrap().push(name.into());
        let answer = match command {
            Command::PlaceOrders { orders, .. } => {
                let mut ids = Vec::new();
                for order in orders {
                    self.next += 1;
                    self.stop = order.stop_loss.unwrap_or_default();
                    ids.push(self.next.to_string());
                    cx.store.upsert_order(Order {
                        id: self.next.to_string(),
                        parent_id: None,
                        status: OrderStatus::Open,
                        symbol: order.symbol,
                        kind: OrderType::Limit,
                        side: order.side,
                        price: order.price.unwrap_or_default(),
                        amount: order.amount,
                        filled: 0.,
                        remaining: order.amount,
                        reduce_only: order.reduce_only == Some(true),
                        close: None,
                        client_order_id: order.client_order_id,
                        time_in_force: None,
                        last_update: 0.,
                        trigger_type: None,
                        take_profit: None,
                        stop_loss: None,
                        extra: None,
                    });
                }
                json!(ids).to_string()
            }
            Command::CancelOrdersWithSymbols { orders, .. } => {
                if self.script.deaf.load(Ordering::Relaxed) {
                    return;
                }
                let ids: Vec<&str> = orders.iter().map(|order| order.id.as_str()).collect();
                let rows = cx.store.orders().iter();
                let cancelled = rows.filter(|row| ids.contains(&row.id.as_str()));
                self.gone.extend(cancelled.cloned());
                cx.store.remove_orders(&ids);
                "null".into()
            }
            Command::FetchLeverage { symbol, .. } => {
                if self.script.no_leverage.load(Ordering::Relaxed) {
                    cx.fail(id, VenueError::new("busy"));
                    return;
                }
                let most = self.script.most_leverage.load(Ordering::Relaxed);
                cx.store.update_setting(&symbol, |setting| {
                    setting.leverage = if most { 50. } else { 2. };
                    setting.margin_type = Some(MarginType::Isolated);
                });
                "null".into()
            }
            // As Hyperliquid answers it: the order, with the stop attached to it, whose client
            // ID starts as the order's does.
            Command::Query {
                query:
                    Query::OrderByClientId {
                        client_order_id, ..
                    },
                ..
            } => {
                let of = |order: &&Order| order.client_order_id.as_ref() == Some(&client_order_id);
                let open = cx.store.orders().iter().find(of);
                let gone = self.gone.iter().find(of);
                match open.or(gone) {
                    Some(order) => json!({
                        "found": true,
                        "order": {
                            "id": order.id,
                            "status": if open.is_some() { "open" } else { "canceled" },
                            "filled": 0,
                        },
                        "attached": [{"id": format!("s{}", order.id), "clientOrderId": format!("0x74736764{:024x}", 5),
                            "price": self.stop, "amount": order.amount}],
                    }),
                    None => json!({"found": false, "definitive": false}),
                }
                .to_string()
            }
            _ => "null".into(),
        };
        cx.done(id, answer);
    }
    fn book(&self, _: &str) -> Option<&Book> {
        Some(&self.book)
    }
    fn books(&self) -> Box<dyn Iterator<Item = (&str, &Book)> + '_> {
        Box::new(std::iter::once((SYMBOL, &self.book)))
    }
}

/// One account's algo host, and everything it sent.
struct Account {
    inbox: mpsc::UnboundedSender<AlgoInput>,
    out: Arc<Mutex<Vec<Value>>>,
    /// The `activeGrids` section as a client holds it.
    grids: Arc<Mutex<Option<Value>>>,
    running: Arc<Running>,
    script: Arc<Script>,
    owner: Arc<crate::twap_owner::Binding>,
    notes: Arc<crate::event_link::Outbox>,
    users: crate::user_drain::Users,
}

impl Account {
    async fn new() -> Self {
        Self::with_list(None).await
    }

    async fn with_list(list: Option<&Router>) -> Self {
        let script = Arc::new(Script::default());
        let engine = safe_cex_engine::test_support::seeded_engine(GridVenue {
            book: Book::default(),
            script: script.clone(),
            next: 0,
            stop: 0.,
            gone: Vec::new(),
        });
        let config = ServerConfig {
            flush_every: Duration::from_millis(1),
            ..ServerConfig::default()
        };
        let (handle, _task) =
            safe_cex_native::spawn_account(NativeHost::new(engine, Quiet), config).unwrap();
        handle.configure_store_frames("acct", "hyperliquid");
        let mut frames = handle.join(2, true).await.unwrap();
        let grids = Arc::new(Mutex::new(None));
        let held = grids.clone();
        tokio::task::spawn_local(async move {
            while let Some(item) = frames.outgoing.recv().await {
                let safe_cex_native::Outgoing::Frame(bytes) = item else {
                    continue;
                };
                for (kind, payload) in safe_cex_engine::wire::sections(&bytes) {
                    if kind == 41 {
                        let rows = safe_cex_store_frames::decode_section(payload).unwrap();
                        *held.lock().unwrap() = Some(serde_json::to_value(rows).unwrap());
                    }
                }
            }
        });
        let out: Arc<Mutex<Vec<Value>>> = Arc::default();
        let (emitted, broadcast) = (out.clone(), out.clone());
        let keep = |out: &Mutex<Vec<Value>>, text: String| {
            let frame: Value = serde_json::from_str(&text).unwrap();
            out.lock().unwrap().push(frame);
        };
        let users = crate::user_drain::Users::default();
        let running = Arc::new(Running::default());
        running.grid_starts.store(true, Ordering::Relaxed);
        running.attach(users.get("u"));
        if let Some(list) = list {
            running.attach_ended_grids(list.link());
        }
        let owner = Arc::new(crate::twap_owner::Binding::new("u"));
        let notes = crate::event_link::Outbox::new("box");
        let notify = crate::algo_notify::AlgoNotify::new(
            notes.clone(),
            crate::host_notify::Scope::new("u", "hyperliquid", "acct", "venue-account"),
            Arc::new(|| true),
            Arc::new(AtomicBool::new(true)),
        );
        let (inbox, inbox_rx) = mpsc::unbounded_channel();
        tokio::task::spawn_local(run_with_identity(
            handle,
            1,
            crate::audit::Who {
                user: "u".into(),
                account: "acct".into(),
                venue: "hyperliquid".into(),
            },
            Box::new(move |text| keep(&emitted, text)),
            Box::new(move |text| {
                if let Some(text) = text {
                    keep(&broadcast, text);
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
            running.clone(),
            owner.clone(),
            None,
            Some(notify),
            None,
            inbox_rx,
        ));
        let account = Self {
            inbox,
            out,
            grids,
            running,
            script,
            owner,
            notes,
            users,
        };
        // The feed's join snapshot loads the market before any op.
        tokio::time::sleep(Duration::from_millis(100)).await;
        account
    }

    fn op(&self, op: &str, data: Value) {
        self.send(op, data, None);
    }

    /// Sends a typed action, and returns what its receipt says.
    async fn outcome(&self, op: &str, data: Value) -> Value {
        let (out, mut sent, _) = crate::out::Out::channel(4);
        let hex = format!("{:012x}", crate::accounts::now_ms());
        let id = format!("{}-{}-7101-8101-010101010101", &hex[..8], &hex[8..]);
        let now = std::time::Instant::now();
        let deadline = crate::order_actions::ActionDeadline::new(&id, 0., now).unwrap();
        let receipt = crate::order_actions::NukeReceipt::new(
            out,
            "acct".into(),
            json!(id),
            1,
            deadline,
            None,
        );
        self.send(op, data, Some(Box::new(receipt.with_kind("algo"))));
        let text = tokio::time::timeout(Duration::from_secs(5), sent.recv()).await;
        serde_json::from_str::<Value>(&text.unwrap().unwrap()).unwrap()["d"].take()
    }

    fn send(&self, op: &str, data: Value, action: Option<Box<crate::order_actions::NukeReceipt>>) {
        let input = AlgoInput::Op {
            op: op.into(),
            data: data.to_string(),
            origin: "socket:1".into(),
            twap_owner: self.owner.snapshot(),
            action,
            signing: None,
        };
        self.inbox.send(input).unwrap();
    }

    /// The data of the first `op` sent, once there is one.
    async fn heard(&self, op: &str) -> Value {
        until(op, || {
            let out = self.out.lock().unwrap();
            let frame = out.iter().find(|frame| frame["d"]["op"] == op)?;
            Some(frame["d"]["data"].clone())
        })
        .await
    }

    /// The one grid's row, once it is `status`.
    async fn row(&self, status: &str) -> Value {
        until(status, || {
            let row = self.grids.lock().unwrap().as_ref()?[0].clone();
            (row["status"] == status).then_some(row)
        })
        .await
    }

    /// Nothing counts as running any more. The host recounts after a grid ends or pauses, so an
    /// answer or a row can come first; until then a drain only waits a little longer.
    async fn idle(&self) {
        until("no running work", || (!self.running.any()).then_some(())).await;
    }

    async fn plan(&self) -> Value {
        let mut ask = range();
        ask["requestId"] = "r".into();
        self.op("grid:plan", ask);
        let answer = self.heard("grid:plan").await;
        assert_eq!(answer["requestId"], "r");
        answer
    }

    /// A long grid of two levels under the price, resting.
    async fn started(&self) -> Value {
        let plan = self.plan().await["plan"].clone();
        self.op("grid:start", start(plan));
        until("two levels", || {
            (self.script.count("place") == 2).then_some(())
        })
        .await;
        self.row("running").await
    }

    fn pushes(&self) -> Vec<Value> {
        let queued = self.notes.queued();
        let rows = queued
            .iter()
            .map(|note| serde_json::to_value(note).unwrap());
        rows.collect()
    }

    fn text(&self) -> String {
        json!(*self.out.lock().unwrap()).to_string()
    }

    fn dispose(&self) {
        self.inbox
            .send(AlgoInput::Dispose {
                reason: "server restart".into(),
                stopped: None,
                server_stopped: None,
                signer_failed: false,
            })
            .unwrap();
    }

    async fn ended(&self) {
        until("the end", || self.inbox.is_closed().then_some(())).await;
        // The last frame crosses its own channel.
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Polls `check`, on real time as the engine's thread runs on it.
async fn until<T>(what: &str, mut check: impl FnMut() -> Option<T>) -> T {
    for _ in 0..1_200 {
        if let Some(found) = check() {
            return found;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("never saw {what}")
}

fn range() -> Value {
    json!({
        "symbol": SYMBOL, "side": "long", "lower": 800, "upper": 980, "levels": 2,
        "spacing": "arithmetic", "size": 1, "maxLoss": 200,
    })
}

fn start(plan: Value) -> Value {
    let mut start = range();
    start["id"] = "g".into();
    start["plan"] = plan;
    start
}

async fn run(test: impl Future<Output = ()>) {
    LocalSet::new().run_until(test).await;
}

#[tokio::test]
async fn a_plan_reads_the_leverage_and_starts_a_grid_every_client_sees() {
    run(async {
        let account = Account::new().await;
        assert!(account.grids.lock().unwrap().is_none());
        let row = account.started().await;
        assert_eq!(account.script.count("leverage"), 1);
        assert_eq!(row["id"], "g");
        assert!(!row["saved"].is_null(), "a client restores from this");
        assert!(account.running.any());
        let (jobs, _) = account.running.jobs();
        assert_eq!((jobs[0].kind, jobs[0].parked), ("grid", false));
        assert!(account.pushes().is_empty());
    })
    .await;
}

#[tokio::test]
async fn a_start_is_refused_until_the_venue_has_said_the_leverage() {
    run(async {
        let account = Account::new().await;
        account.op("grid:start", start(Value::Null));
        let refused = account.heard("error").await.to_string();
        assert!(refused.contains("leverage"), "{refused}");
        account.script.no_leverage.store(true, Ordering::Relaxed);
        let error = account.plan().await["error"].to_string();
        assert!(error.contains("busy"), "{error}");
        assert_eq!(account.script.count("place"), 0);
    })
    .await;
}

#[tokio::test]
async fn an_opening_chase_on_the_market_refuses_a_start() {
    run(async {
        let account = Account::new().await;
        let plan = account.plan().await["plan"].clone();
        account.op(
            "chaser:start",
            json!({"symbol": SYMBOL, "side": "buy", "size": 1, "maxAttempts": 1000,
                   "reduceOnly": false, "delay": 500, "origin": "web"}),
        );
        until("the chase", || {
            (account.running.counts().0 == 1).then_some(())
        })
        .await;
        account.op("grid:start", start(plan));
        let refused = account.heard("error").await.to_string();
        assert!(refused.contains("Stop the chase on BTC first"), "{refused}");
        assert!(
            account
                .running
                .jobs()
                .0
                .iter()
                .all(|job| job.kind != "grid")
        );
    })
    .await;
}

#[tokio::test]
async fn a_twap_on_the_market_refuses_a_start() {
    run(async {
        let account = Account::new().await;
        let plan = account.plan().await["plan"].clone();
        account.op(
            "twap:start",
            json!({"accountName": "acct", "activeMarket": {"symbol": SYMBOL}, "size": 1,
                   "duration": 60, "ordersCount": 2, "side": "buy", "chaserDelay": 500,
                   "reduceOnly": false, "randomnessPercentage": 0, "useLimitOrders": true,
                   "useChaserOrders": false}),
        );
        until("the TWAP", || {
            let jobs = account.running.jobs().0;
            jobs.iter().any(|job| job.kind == "twap").then_some(())
        })
        .await;
        account.op("grid:start", start(plan));
        let refused = account.heard("error").await.to_string();
        assert!(refused.contains("Stop the TWAP on BTC first"), "{refused}");
        let jobs = account.running.jobs().0;
        assert!(jobs.iter().all(|job| job.kind != "grid"));
    })
    .await;
}

/// Once grids are open, an op still waits only for the account as it signed when it was sent
/// (lead, 2026-12-29). A stop always counts.
#[tokio::test]
async fn a_grid_op_that_waited_through_a_change_of_signer_is_refused() {
    run(async {
        let row = as_a_browser_sends(Account::new().await.started().await);
        let account = Account::new().await;
        account.running.set_signing_generation(Arc::new(|| Some(4)));
        let send = |op: &str, data: Value, signing| {
            let input = AlgoInput::Op {
                op: op.into(),
                data: data.to_string(),
                origin: "socket:1".into(),
                twap_owner: account.owner.snapshot(),
                signing: Some(signing),
                action: None,
            };
            account.inbox.send(input).unwrap();
        };
        for (op, data) in [
            ("grid:state", json!([row])),
            ("grid:start", start(Value::Null)),
            ("grid:plan", range()),
            ("grid:resume", json!({"id": "g"})),
        ] {
            account.out.lock().unwrap().clear();
            send(op, data, 2);
            let refused = account.heard("error").await.to_string();
            assert!(refused.contains("Send it again"), "{op}: {refused}");
        }
        assert!(account.running.jobs().0.is_empty());
        assert_eq!(account.script.count("leverage"), 0);

        send("grid:state", json!([row]), 4);
        account.row("paused").await;
        send("grid:stop", json!({"id": "g"}), 2);
        // It still looks for its old orders, which this venue never had.
        account.row("stopping").await;
        assert_eq!(account.script.count("place"), 0);
    })
    .await;
}

/// JavaScript has one number type, and writes a whole one without a point.
fn as_a_browser_sends(value: Value) -> Value {
    match value {
        Value::Number(number) => match number.as_f64() {
            Some(whole) if whole.fract() == 0. => json!(whole as i64),
            _ => Value::Number(number),
        },
        Value::Array(items) => items.into_iter().map(as_a_browser_sends).collect(),
        Value::Object(fields) => {
            let fields = fields.into_iter();
            Value::Object(
                fields
                    .map(|(key, value)| (key, as_a_browser_sends(value)))
                    .collect(),
            )
        }
        value => value,
    }
}

/// This server never planned the grid, so it has to read the leverage by itself.
#[tokio::test]
async fn a_restored_grid_is_held_to_the_account_at_once() {
    run(async {
        let row = as_a_browser_sends(Account::new().await.started().await);
        for most in [false, true] {
            let account = Account::new().await;
            account.script.most_leverage.store(most, Ordering::Relaxed);
            account.op("grid:state", json!([row]));
            until("the leverage", || {
                (account.script.count("leverage") == 1).then_some(())
            })
            .await;
            let reason = if most {
                "restoreRefused"
            } else {
                "serverRestart"
            };
            until(reason, || {
                let row = account.grids.lock().unwrap().as_ref()?[0].clone();
                (row["reason"] == reason).then_some(())
            })
            .await;
            assert_eq!(account.text().contains("no longer allows"), most);
            assert_eq!(account.script.count("place"), 0);
            if most {
                account.op("grid:resume", json!({"id": "g"}));
                let refused = account.heard("error").await.to_string();
                assert!(refused.contains("no longer allows"), "{refused}");
            }
        }
    })
    .await;
}

/// Plain messages never reach a grid. An op sent just before the account goes from Cosigned to
/// Delegated must not wait in the queue and act after it (lead, 2026-12-29).
#[tokio::test]
async fn a_grid_op_sent_before_a_switch_to_delegated_does_nothing_after_it() {
    use crate::accounts::testing;
    run(async {
        let row = as_a_browser_sends(Account::new().await.started().await);
        let script = Arc::new(Script::default());
        let venue = GridVenue {
            book: Book::default(),
            script: script.clone(),
            next: 0,
            stop: 0.,
            gone: Vec::new(),
        };
        let link = safe_cex_remote_signer::SignerLink::new(0, Arc::new(|_| false));
        let running = Arc::new(Running::default());
        running.grid_starts.store(true, Ordering::Relaxed);
        let delegated = Arc::new(AtomicBool::new(false));
        let ours = delegated.clone();
        running.set_resident_signer(
            Arc::new(|| None),
            Arc::new(move || {
                let guard = || Some(Box::new(()) as safe_cex_engine::AuthorityGuard);
                let authority: safe_cex_engine::CommandAuthority = Arc::new(guard);
                ours.load(Ordering::Relaxed).then_some(authority)
            }),
        );
        let names = ("u", "acct", "hyperliquid");
        let (account, inbox) = testing::account_on(
            venue,
            names,
            Some(link.clone()),
            "fingerprint".into(),
            running.clone(),
        );
        let registry = crate::accounts::tests::registry();
        testing::register(&registry, &account);
        let (out, mut sent, _) = crate::out::Out::channel(256);
        let identity = crate::session::Identity {
            user: Some("u".into()),
            chat_handle: None,
            token: None,
            resume_from: None,
            resumable: false,
            builder_fee_exempt: false,
            blofin_broker_id: None,
        };
        let mut session =
            crate::session::Session::new(registry, Arc::default(), identity, out.clone());
        crate::accounts::tests::hold_live(&account, session.socket, out.outbox());
        let mode = account.actual_signing_mode();
        session
            .join(
                account.clone(),
                out.with_instance_id(None),
                mode,
                Default::default(),
            )
            .await;

        for (op, data) in [
            ("grid:state", json!([row])),
            ("grid:resume", json!({"id": "g"})),
            ("grid:start", start(Value::Null)),
            ("grid:plan", range()),
            ("grid:update", json!({"id": "g", "reanchor": true})),
            ("grid:pause", json!({"id": "g"})),
        ] {
            while sent.try_recv().is_ok() {}
            let frame = json!({"t": "msg", "d": {"op": op, "accountName": "acct", "data": data}});
            session.handle(&frame.to_string()).await.ok();
            let mut answers = String::new();
            while let Ok(text) = sent.try_recv() {
                answers += &text;
            }
            assert!(
                answers.contains("Grids need Delegated mode"),
                "{op}: {answers}"
            );
        }

        // Nothing has read the queue yet, as when the account is busy.
        delegated.store(true, Ordering::Relaxed);
        let account = testing::run_algos(account, link, inbox);
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert!(running.jobs().0.is_empty());
        assert_eq!(script.count("place"), 0);

        // The same copy past the door is taken up, so it was the door that held it.
        let op = AlgoInput::Op {
            op: "grid:state".into(),
            data: json!([row]).to_string(),
            origin: "socket:1".into(),
            twap_owner: account.twap_owner.snapshot(),
            signing: None,
            action: None,
        };
        account.algos.as_ref().unwrap().send(op).unwrap();
        until("the grid", || {
            running
                .jobs()
                .0
                .iter()
                .any(|job| job.kind == "grid")
                .then_some(())
        })
        .await;
    })
    .await;
}

#[test]
fn the_operator_switch_refuses_a_start_before_anything_else() {
    let refusal = |starts, chase, twap| start_refusal(starts, chase, twap, SYMBOL);
    assert_eq!(refusal(true, false, false), None);
    let off = refusal(false, false, false).unwrap();
    assert!(off.contains("switched off"), "{off}");
    assert_eq!(refusal(false, true, true), Some(off));
    assert_eq!(
        refusal(true, true, true).unwrap(),
        "Stop the TWAP on BTC first"
    );
}

#[test]
fn the_operator_switch_refuses_a_restore_and_never_a_stop() {
    for op in safe_cex_algo_grid::factory::GRID_OPS {
        assert_eq!(op_refusal(op, true, true), None, "{op}");
        assert_eq!(
            op_refusal(op, true, false).is_some(),
            *op == "grid:state",
            "{op}"
        );
        for starts in [false, true] {
            let refused = op_refusal(op, false, starts);
            assert_eq!(refused.is_none(), *op == "grid:stop", "{op}");
        }
    }
}

/// What keeps traders out until step 7, on the account's own path.
#[tokio::test]
async fn with_the_switch_off_only_a_stop_gets_through() {
    run(async {
        let account = Account::new().await;
        let switch = |on| account.running.grid_starts.store(on, Ordering::Relaxed);
        switch(false);
        let first = start(account.plan().await["plan"].clone());
        let refused = account.outcome("grid:start", first).await;
        assert!(refused.to_string().contains("switched off"), "{refused}");
        assert_eq!(account.script.count("place"), 0);
        switch(true);
        account.started().await;
        account.op("grid:pause", json!({"id": "g"}));
        let paused = account.row("paused").await;
        switch(false);
        let placed = account.script.count("place");
        for (op, data) in [
            ("grid:resume", json!({"id": "g"})),
            ("grid:state", json!([paused])),
        ] {
            let refused = account.outcome(op, data).await;
            // Nothing happened, so it is not left as unknown.
            assert_eq!(refused["outcome"], "refused", "{op}: {refused}");
            assert_eq!(refused["error"]["outcome"], "notSent", "{op}: {refused}");
            assert!(refused.to_string().contains("switched off"), "{refused}");
        }
        assert_eq!(account.row("paused").await["id"], "g");
        assert_eq!(account.script.count("place"), placed);
        // With the switch on, a restore that took up nothing it can prove stays unknown.
        switch(true);
        let mut broken = paused.clone();
        (broken["id"], broken["saved"]) = (json!("other"), Value::Null);
        let refused = account.outcome("grid:state", json!([broken])).await;
        assert_eq!(refused["error"]["outcome"], "unknown", "{refused}");
        switch(false);
        account.op("grid:stop", json!({"id": "g"}));
        account.heard("grid:complete").await;
    })
    .await;
}

#[tokio::test]
async fn a_disposal_cancels_the_levels_and_leaves_a_paused_grid_to_restore() {
    run(async {
        let account = Account::new().await;
        account.started().await;
        account
            .running
            .mark_disposal(crate::accounts::Disposal::NoClient48h);
        account.dispose();
        account.ended().await;
        assert_eq!(account.script.count("cancel"), 1, "one for both levels");
        let row = account.row("paused").await;
        assert_eq!(row["reason"], "noClient48h");
        let text = account.text();
        assert!(
            text.contains("Grid on BTC paused: server restart. Its position and stops stay."),
            "{text}"
        );
        assert!(!text.contains("may still be open"), "{text}");
        let pushes = account.pushes();
        assert_eq!(pushes.len(), 1, "{pushes:?}");
        assert!(!account.running.any());
    })
    .await;
}

#[tokio::test]
async fn levels_a_disposal_could_not_cancel_are_reported() {
    run(async {
        let account = Account::new().await;
        account.started().await;
        account.script.deaf.store(true, Ordering::Relaxed);
        account.dispose();
        account.ended().await;
        assert_eq!(account.row("paused").await["reason"], "serverRestart");
        let text = account.text();
        assert!(text.contains("may still be open"), "{text}");
    })
    .await;
}

#[tokio::test]
async fn a_fence_sends_nothing_and_shows_the_grid_paused() {
    run(async {
        let account = Account::new().await;
        account.started().await;
        account
            .inbox
            .send(AlgoInput::RouterFence {
                stopped: Box::new(|_| {}) as StopNotice,
            })
            .unwrap();
        assert_eq!(account.row("paused").await["reason"], "ownerMoved");
        assert_eq!(account.script.count("cancel"), 0);
        account.idle().await;
    })
    .await;
}

#[tokio::test]
async fn a_user_drain_pauses_the_grid_and_does_not_wait_for_it() {
    run(async {
        let account = Account::new().await;
        account.started().await;
        account.users.box_draining(true);
        assert_eq!(account.row("paused").await["reason"], "serverRestart");
        account.idle().await;
        assert_eq!(account.script.count("cancel"), 1, "one for both levels");
        // The paused grid is still listed, for an owner that would release an idle user.
        assert!(account.running.jobs().0[0].parked);
        assert_eq!(account.pushes().len(), 1);
        // Once the drain is lifted only the user may resume it.
        account.users.box_draining(false);
        tokio::time::sleep(Duration::from_millis(600)).await;
        assert_eq!(account.row("paused").await["reason"], "serverRestart");
        account.op("grid:resume", json!({"id": "g"}));
        account.row("running").await;
        // And a later drain pauses it again.
        account.users.box_draining(true);
        account.row("paused").await;
        assert_eq!(account.pushes().len(), 2);
    })
    .await;
}

#[tokio::test]
async fn an_account_back_on_its_browsers_signature_runs_no_grid() {
    run(async {
        let account = Account::new().await;
        let signs = Arc::new(AtomicBool::new(true));
        let ours = signs.clone();
        account.running.set_resident_signer(
            Arc::new(|| None),
            Arc::new(move || {
                let guard = || Some(Box::new(()) as safe_cex_engine::AuthorityGuard);
                let authority: safe_cex_engine::CommandAuthority = Arc::new(guard);
                ours.load(Ordering::Relaxed).then_some(authority)
            }),
        );
        account.started().await;
        signs.store(false, Ordering::Relaxed);
        account.row("paused").await;
        account.op("grid:resume", json!({"id": "g"}));
        let refused = account.heard("error").await.to_string();
        assert!(refused.contains("Delegated mode"), "{refused}");
        // The user can still end it.
        account.op("grid:stop", json!({"id": "g"}));
        account.heard("grid:complete").await;
    })
    .await;
}

#[tokio::test]
async fn a_nuke_ends_the_grid_and_names_it() {
    run(async {
        let account = Account::new().await;
        account.started().await;
        account
            .inbox
            .send(AlgoInput::Nuke {
                mode: "algos",
                request_id: "n".into(),
                action: None,
            })
            .unwrap();
        let done = account.heard("callMethod:done").await;
        assert_eq!(done["success"], true, "{done}");
        assert_eq!(done["result"]["stoppedGrids"], json!(["g"]), "{done}");
        assert_eq!(account.script.count("cancel"), 1, "one for both levels");
        account.idle().await;
    })
    .await;
}

fn position(symbol: &str, notional: f64, margin_type: MarginType) -> Position {
    Position {
        id: symbol.into(),
        symbol: symbol.into(),
        side: PositionSide::Long,
        entry_price: 1.,
        notional,
        leverage: 4.,
        margin_type: Some(margin_type),
        position_mode: None,
        unrealized_pnl: 0.,
        realized_pnl: None,
        contracts: 1.,
        liquidation_price: 0.,
        margin_size: None,
        last_update: None,
    }
}

#[test]
fn a_cross_grid_counts_only_the_equity_nothing_else_ties_up() {
    let mut store = AlgoStore {
        balance: Some(Balance {
            used: 0.,
            free: 0.,
            total: 1_000.,
            upnl: -100.,
        }),
        markets: HashMap::from([("ETH".to_owned(), market())]),
        positions: vec![
            position(SYMBOL, 5_000., MarginType::Cross),
            position("ETH", 2_000., MarginType::Cross),
            position("SOL", 400., MarginType::Isolated),
        ],
        ..AlgoStore::default()
    };
    // Less the open loss, ETH's maintenance at 1/(2 x 50) and SOL's own margin at 4x.
    assert_eq!(cross_equity(&store, SYMBOL), Ok(780.));
    // Open profit is not counted: it can go before the stop is reached.
    store.balance.as_mut().unwrap().upnl = 500.;
    assert_eq!(cross_equity(&store, SYMBOL), Ok(880.));
    store.balance = None;
    assert!(cross_equity(&store, SYMBOL).is_err());
}

#[test]
fn an_owed_level_carries_the_side_it_opens_with() {
    assert_eq!(opening_side(GridSide::Long), OrderSide::Buy);
    assert_eq!(opening_side(GridSide::Short), OrderSide::Sell);
}

/// The router's side of the list, as far as one account sees it.
#[derive(Clone, Default)]
struct Router {
    up: Arc<AtomicBool>,
    epoch: Arc<AtomicU64>,
    /// In the epochs before this one the user has another owner.
    over: Arc<AtomicU64>,
    refused: Arc<AtomicUsize>,
    lists: Arc<AtomicUsize>,
    rows: Arc<Mutex<Vec<Value>>>,
}

impl Router {
    fn link(&self) -> crate::ended_grids::Link {
        let (router, epoch) = (self.clone(), self.epoch.clone());
        crate::ended_grids::Link {
            transport: Arc::new(move |body| {
                let answer = router.answer(&serde_json::from_slice(&body).unwrap());
                let status = |answer: &Value| if answer["error"].is_null() { 200 } else { 409 };
                Box::pin(async move {
                    answer.map(|answer| (status(&answer), answer.to_string().into_bytes()))
                })
            }),
            user: "u".into(),
            account: "a".into(),
            box_id: "box".into(),
            epoch: Box::new(move || Some(epoch.load(Ordering::SeqCst))),
        }
    }

    fn answer(&self, body: &Value) -> Result<Value, ()> {
        if !self.up.load(Ordering::SeqCst) {
            return Err(());
        }
        if body["ownerEpoch"].as_u64().unwrap() < self.over.load(Ordering::SeqCst) {
            self.refused.fetch_add(1, Ordering::SeqCst);
            return Ok(json!({"error": "superseded"}));
        }
        let Some(ended) = body["ended"].as_array() else {
            self.lists.fetch_add(1, Ordering::SeqCst);
            let grids = self.rows.lock().unwrap().clone();
            return Ok(json!({"v": 1, "grids": grids, "next": null, "refuseSavedUntil": 0}));
        };
        self.rows.lock().unwrap().extend(ended.iter().cloned());
        Ok(json!({"v": 1, "stored": ended.len()}))
    }

    async fn asked(&self, times: usize) {
        until("the list read", || {
            (self.lists.load(Ordering::SeqCst) == times).then_some(())
        })
        .await;
        // The answer is used right after.
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test]
async fn no_grid_starts_before_the_routers_list_and_its_end_is_reported() {
    run(async {
        let router = Router::default();
        let account = Account::with_list(Some(&router)).await;
        let plan = account.plan().await["plan"].clone();
        account.op("grid:start", start(plan.clone()));
        until("the refusal", || {
            account
                .text()
                .contains("still checking which")
                .then_some(())
        })
        .await;
        assert_eq!(account.script.count("place"), 0);
        router.up.store(true, Ordering::SeqCst);
        router.asked(1).await;
        account.op("grid:start", start(plan));
        account.row("running").await;
        // Unreported, its end is still shown, but it holds up no server update.
        router.up.store(false, Ordering::SeqCst);
        account.op("grid:stop", json!({"id": "g"}));
        let row = account.row("stopped").await;
        assert!(
            !row["saved"].is_null(),
            "a device needs its copy until then"
        );
        account.idle().await;
        assert!(!account.text().contains("grid:complete"));
        router.up.store(true, Ordering::SeqCst);
        account.heard("grid:complete").await;
        let rows = router.rows.lock().unwrap().clone();
        assert_eq!((rows.len(), &rows[0]["id"]), (1, &json!("g")));
        assert_eq!(rows[0]["account"], "a");
        assert!(account.pushes().is_empty(), "the trader stopped it");
    })
    .await;
}

/// The router may release an idle user before it has a grid's end, and place them here again.
#[tokio::test]
async fn an_end_the_router_missed_arrives_once_when_the_user_is_back() {
    run(async {
        let router = Router::default();
        router.epoch.store(1, Ordering::SeqCst);
        router.up.store(true, Ordering::SeqCst);
        let account = Account::with_list(Some(&router)).await;
        router.asked(1).await;
        let plan = account.plan().await["plan"].clone();
        account.op("grid:start", start(plan));
        account.row("running").await;
        // Released before the report gets there.
        router.over.store(2, Ordering::SeqCst);
        account.op("grid:stop", json!({"id": "g"}));
        account.row("stopped").await;
        until("the refusal", || {
            (router.refused.load(Ordering::SeqCst) == 1).then_some(())
        })
        .await;
        tokio::time::sleep(Duration::from_millis(1_500)).await;
        assert_eq!(router.refused.load(Ordering::SeqCst), 1, "it stays silent");
        assert!(router.rows.lock().unwrap().is_empty());
        assert!(!account.text().contains("grid:complete"));
        router.epoch.store(2, Ordering::SeqCst);
        router.asked(2).await;
        account.heard("grid:complete").await;
        tokio::time::sleep(Duration::from_millis(1_500)).await;
        let rows = router.rows.lock().unwrap().clone();
        assert_eq!((rows.len(), &rows[0]["id"]), (1, &json!("g")));
        assert_eq!(account.text().matches("grid:complete").count(), 1);
    })
    .await;
}

/// Another server may have ended a grid in between, so what was read before says nothing any more.
#[tokio::test]
async fn a_new_owner_epoch_reads_the_list_again_before_any_start() {
    run(async {
        let router = Router::default();
        router.up.store(true, Ordering::SeqCst);
        let account = Account::with_list(Some(&router)).await;
        router.asked(1).await;
        let plan = account.plan().await["plan"].clone();
        router.up.store(false, Ordering::SeqCst);
        router
            .rows
            .lock()
            .unwrap()
            .push(json!({"id": "g", "endedAt": 1, "stops": []}));
        router.epoch.store(2, Ordering::SeqCst);
        account.op("grid:start", start(plan.clone()));
        until("the refusal", || {
            account
                .text()
                .contains("still checking which")
                .then_some(())
        })
        .await;
        router.up.store(true, Ordering::SeqCst);
        router.asked(2).await;
        account.op("grid:start", start(plan));
        until("the second refusal", || {
            account.text().contains("already").then_some(())
        })
        .await;
        assert_eq!(account.script.count("place"), 0);
    })
    .await;
}
