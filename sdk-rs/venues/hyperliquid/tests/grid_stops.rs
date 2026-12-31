//! How long a part fill of a grid is without a stop, with the grid and this engine both real: its
//! queue, its shared actions and the 334 ms between writes. Only Hyperliquid is simulated, on the
//! wire and as it was seen to behave live. Nothing here reaches a network.
//! Also how long the levels stay open once the server has to stop.
mod support;

use std::cell::{Cell, Ref, RefCell};
use std::collections::{BTreeMap, HashMap};
use std::rc::Rc;
use std::time::Duration;

use safe_cex_algo_grid::factory::{GridFactory, GridHost, plan_json};
use safe_cex_algo_grid::*;
use safe_cex_algos::{
    AccountPort, AlgoCx, AlgoFactory, AlgoStore, Change, CommandFuture, Scope, Sent, executor,
    projection,
};
use safe_cex_engine::model::CancelOrderRef;
use safe_cex_engine::{
    Action, Command, Engine, Event, HttpRequest, Notice, Response, SocketId, TimerId, VenueError,
};
use safe_cex_venue_hyperliquid::Hyperliquid;
use serde_json::{Value, json};
use support::{message, prepared_now, ready_with_perps};
use tokio::sync::{Notify, mpsc, oneshot};
use tokio::task::LocalSet;

const COINS: [&str; 3] = ["BTC", "ETH", "SOL"];
const PERPS: &str = r#"[{"universe":[{"name":"BTC","szDecimals":5,"maxLeverage":50},{"name":"ETH","szDecimals":5,"maxLeverage":50},{"name":"SOL","szDecimals":5,"maxLeverage":50}]},[{"midPx":"100","markPx":"100","oraclePx":"100","prevDayPx":"90"},{"midPx":"100","markPx":"100","oraclePx":"100","prevDayPx":"90"},{"midPx":"100","markPx":"100","oraclePx":"100","prevDayPx":"90"}]]"#;
/// How often the server passes on what changed (`FrameServer`, `flush_every`).
const FLUSH_MS: f64 = 60.;
const LEVELS: usize = 50;

/// What becomes of the answer to a cancel.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
enum Cancels {
    #[default]
    Answered,
    /// The cancel works, and its answer is lost.
    Unanswered,
    /// It never arrives, nor does an answer.
    Vanish,
    /// The trader has just asked to cancel one of the levels.
    TradersToo,
}

struct Row {
    /// Its place in [`COINS`].
    coin: usize,
    cloid: Value,
    buy: bool,
    price: String,
    trigger: Option<String>,
    size: f64,
    left: f64,
    reduces: bool,
    status: &'static str,
    /// A level's own stop, which does nothing until that level has filled completely.
    of: Option<u64>,
}

/// Hyperliquid, as far as a grid sees it.
#[derive(Default)]
struct Exchange {
    rows: BTreeMap<u64, Row>,
    position: f64,
    /// What a part fill brought the position to, and when.
    bare: Vec<(f64, f64)>,
    longest: f64,
    most_open: usize,
    frames: Vec<Value>,
    fills: Vec<Value>,
    /// How often each kind of read was asked for.
    reads: HashMap<String, usize>,
    /// The next placement never arrives, nor does an answer.
    lose: usize,
    /// No look-up and no list has an order from this ID on.
    hides: Option<u64>,
    cancels: Cancels,
    /// The orders of each cancel action that arrived.
    cancelled: Vec<Vec<u64>>,
    /// The next placement works, but its answer is lost and nothing ever shows its order.
    secret: bool,
    /// That order.
    kept: Option<u64>,
    /// The time it gives can't be right, so no stop gets an expiry.
    wrong_clock: bool,
    /// How much longer the next placement takes to arrive.
    late: Option<f64>,
    /// The body of every placement as it left, also of one that never arrived.
    placements: Vec<Value>,
    /// The client IDs that a cancel named.
    by_client_id: Vec<Value>,
    /// So many stops with an expiry are refused as too late at once, as if the clocks were apart.
    too_late: usize,
    /// How many writes came after their expiry.
    expired: usize,
    /// It refuses every placement: the account is out of requests.
    out_of_requests: bool,
}

impl Exchange {
    fn wire(&self, oid: u64) -> Value {
        let row = &self.rows[&oid];
        let children: Vec<Value> = (self.rows.iter())
            .filter(|(_, child)| child.of == Some(oid) && child.status == "waiting")
            .map(|(child, _)| self.wire(*child))
            .collect();
        json!({"coin":COINS[row.coin],"oid":oid,"cloid":row.cloid,"side":if row.buy {"B"} else {"A"},
            "limitPx":row.price,"origSz":row.size.to_string(),"sz":row.left.to_string(),
            "reduceOnly":row.reduces,"timestamp":2000,"children":children,
            "orderType":if row.trigger.is_some() {"Stop Market"} else {"Limit"},
            "tif":row.trigger.is_none().then_some("Gtc"),
            "isTrigger":row.trigger.is_some(),"isPositionTpsl":row.trigger.is_some() && row.size == 0.,
            "triggerPx":row.trigger.as_deref().unwrap_or("0.0")})
    }
    fn say(&mut self, now: f64, oid: u64) {
        let status = self.rows[&oid].status;
        let update = json!({"order":self.wire(oid),"status":status,"statusTimestamp":now});
        self.frames
            .push(json!({"channel":"orderUpdates","data":[update]}));
    }
    fn end(&mut self, now: f64, oid: u64, status: &'static str) {
        self.rows.get_mut(&oid).unwrap().status = status;
        self.say(now, oid);
        for child in self.rows.values_mut() {
            if child.of == Some(oid) && child.status == "waiting" {
                child.status = "canceled";
            }
        }
    }
    /// Stops that work close `stopped`, so every part up to there has one from now on.
    fn look(&mut self, now: f64) {
        let open = |row: &&Row| row.status == "open";
        self.most_open = self.most_open.max(self.rows.values().filter(open).count());
        let stops = self
            .rows
            .values()
            .filter(|row| open(row) && row.trigger.is_some());
        let stopped: f64 = stops
            .map(|row| if row.size == 0. { f64::MAX } else { row.size })
            .sum();
        let longest = &mut self.longest;
        self.bare.retain(|(up_to, since)| {
            let bare = *up_to > stopped + 1e-6;
            if !bare {
                *longest = longest.max(now - since);
            }
            bare
        });
    }
    fn write(&mut self, now: f64, action: &Value) -> Value {
        let (kind, statuses) = match action["type"].as_str().unwrap() {
            "order" => ("order", self.place(now, action)),
            "cancel" => ("cancel", {
                let ids = action["cancels"].as_array().unwrap().iter();
                let ids = ids.map(|cancel| cancel["o"].as_u64());
                self.cancel(now, ids.collect())
            }),
            "cancelByCloid" => ("cancel", {
                let named = action["cancels"].as_array().unwrap().iter();
                self.by_client_id
                    .extend(named.map(|cancel| cancel["cloid"].clone()));
                let ids = action["cancels"].as_array().unwrap().iter();
                let find = |cancel: &Value| {
                    let mut rows = self.rows.iter().rev();
                    rows.find(|(_, row)| row.cloid == cancel["cloid"])
                        .map(|(id, _)| *id)
                };
                let ids = ids.map(find).collect();
                self.cancel(now, ids)
            }),
            other => panic!("unexpected write {other}"),
        };
        json!({"status":"ok","response":{"type":kind,"data":{"statuses":statuses}}})
    }
    fn place(&mut self, now: f64, action: &Value) -> Vec<Value> {
        let attached = action["grouping"] == "normalTpsl";
        let mut entry = None;
        let orders = action["orders"].as_array().unwrap();
        let answers = orders.iter().map(|order| {
            let oid = 1_000 + self.rows.len() as u64;
            let size: f64 = order["s"].as_str().unwrap().parse().unwrap();
            let trigger = order["t"]["trigger"]["triggerPx"].as_str();
            let row = Row {
                coin: order["a"].as_u64().unwrap() as usize,
                cloid: order["c"].clone(),
                buy: order["b"] == true,
                price: order["p"].as_str().unwrap().into(),
                trigger: trigger.map(str::to_owned),
                size,
                left: size,
                reduces: order["r"] == true,
                status: if entry.is_some() { "waiting" } else { "open" },
                of: entry,
            };
            self.rows.insert(oid, row);
            if entry.is_some() {
                return json!("waitingForFill");
            }
            if attached {
                entry = Some(oid);
            }
            json!({"resting":{"oid":oid}})
        });
        let answers: Vec<Value> = answers.collect();
        let first = 1_000 + (self.rows.len() - orders.len()) as u64;
        for oid in first..first + orders.len() as u64 {
            if self.rows[&oid].status == "open" {
                self.say(now, oid);
            }
        }
        self.look(now);
        answers
    }
    fn cancel(&mut self, now: f64, ids: Vec<Option<u64>>) -> Vec<Value> {
        self.cancelled.push(ids.iter().flatten().copied().collect());
        let answers = ids.into_iter().map(|id| {
            let open = id.filter(|id| self.rows.get(id).is_some_and(|row| row.status == "open"));
            let Some(id) = open else {
                return json!({"error":
                    "Order was never placed, already canceled, or filled. asset=0"});
            };
            self.end(now, id, "canceled");
            json!("success")
        });
        answers.collect()
    }
    fn read(&self, now: f64, asked: &Value) -> Value {
        match asked["type"].as_str().unwrap() {
            "orderStatus" => {
                let found = self
                    .rows
                    .iter()
                    .rev()
                    .find(|(oid, row)| asked["oid"] == json!(oid) || asked["oid"] == row.cloid);
                let shown =
                    |oid: u64| self.hides.is_none_or(|from| oid < from) && self.kept != Some(oid);
                let Some((oid, row)) = found.filter(|(oid, _)| shown(**oid)) else {
                    return json!({"status":"unknownOid"});
                };
                let status = if row.status == "waiting" {
                    "open"
                } else {
                    row.status
                };
                json!({"status":"order","order":{"order":self.wire(*oid),"status":status,
                    "statusTimestamp":now}})
            }
            "frontendOpenOrders" => {
                let shown =
                    |oid: u64| self.hides.is_none_or(|from| oid < from) && self.kept != Some(oid);
                let open = self.rows.iter().filter(|(_, row)| row.status == "open");
                open.filter(|(oid, _)| shown(**oid))
                    .map(|(oid, _)| self.wire(*oid))
                    .collect()
            }
            "clearinghouseState" => self.account(now),
            "metaAndAssetCtxs" => serde_json::from_str(PERPS).unwrap(),
            "l2Book" => json!({"coin":asked["coin"],"time":now,
                "levels":[[{"px":"99.9","sz":"1"}],[{"px":"100.1","sz":"1"}]]}),
            "userFillsByTime" | "userFills" => self
                .fills
                .iter()
                .filter(|fill| fill["time"].as_f64() >= asked["startTime"].as_f64())
                .cloned()
                .collect(),
            "spotClearinghouseState" => json!({"balances":
                [{"coin":"USDC","total":"100000","hold":"0"}]}),
            other => panic!("unexpected read {other}"),
        }
    }
    fn account(&self, now: f64) -> Value {
        let position = json!({"position":{"coin":"BTC","szi":self.position.to_string(),
            "entryPx":"75","positionValue":"1","unrealizedPnl":"0","liquidationPx":null,
            "marginUsed":"1","leverage":{"type":"cross","value":10}}});
        let positions = if self.position == 0. {
            vec![]
        } else {
            vec![position]
        };
        let time = now + if self.wrong_clock { 1e6 } else { 0. };
        json!({"assetPositions":positions,"time":time,
            "marginSummary":{"accountValue":"100000","totalMarginUsed":"0"}})
    }
    /// `size` of a level fills.
    fn fill(&mut self, now: f64, oid: u64, size: f64) {
        let before = self.position;
        self.position += size;
        let row = self.rows.get_mut(&oid).unwrap();
        row.left = ((row.left - size) * 1e5).round() / 1e5;
        let (price, whole) = (row.price.clone(), row.left == 0.);
        if whole {
            self.rows.get_mut(&oid).unwrap().status = "filled";
        }
        self.say(now, oid);
        if whole {
            let own = self
                .rows
                .iter_mut()
                .find(|(_, child)| child.of == Some(oid));
            let (id, own) = own.expect("each level has its own stop");
            own.status = "open";
            let id = *id;
            self.say(now, id);
        }
        self.bare.push((self.position, now));
        let fill = json!({"coin":"BTC","side":"B",
            "px":price,"sz":size.to_string(),"time":now,"tid":self.frames.len() + 1_000_000 * oid as usize,
            "oid":oid,"dir":"Open Long","startPosition":before.to_string(),"closedPnl":"0","fee":"0"});
        self.fills.push(fill.clone());
        self.frames
            .push(json!({"channel":"userFills","data":{"fills":[fill]}}));
        self.look(now);
    }
}

fn account_frame(account: &Value) -> Value {
    json!({"channel":"clearinghouseState",
        "data":{"user":"x","dex":"","clearinghouseState":account}})
}

enum Due {
    Timer(TimerId),
    /// A request reaches Hyperliquid.
    Arrives(HttpRequest),
    Answer(HttpRequest, Value),
    Frame(Value),
    Flush,
    /// Prices come all the time. Without them the engine would take the socket for dead.
    Prices,
}

/// The account: the real engine, with the grid on one side and Hyperliquid on the other.
struct Account {
    engine: RefCell<Engine<Hyperliquid>>,
    socket: SocketId,
    exchange: RefCell<Exchange>,
    /// One way over the network.
    trip: f64,
    due: RefCell<Vec<(f64, Due)>>,
    left: RefCell<Vec<f64>>,
    wake: Notify,
    store: RefCell<AlgoStore>,
    subscribers: RefCell<Vec<mpsc::UnboundedSender<Change>>>,
    ids: Cell<u32>,
    waiting: RefCell<HashMap<u32, oneshot::Sender<Result<String, VenueError>>>>,
    warnings: RefCell<Vec<String>>,
    /// What the grid asked to cancel. The engine may still hold it back for other writes.
    cancels: RefCell<Vec<String>>,
}

impl Account {
    fn new(trip: f64) -> Rc<Self> {
        let (engine, socket) = ready_with_perps(PERPS);
        let account = Rc::new(Self {
            engine: RefCell::new(engine),
            socket,
            exchange: RefCell::default(),
            trip,
            due: RefCell::new(vec![(now(), Due::Flush), (now(), Due::Prices)]),
            left: RefCell::default(),
            wake: Notify::new(),
            store: RefCell::default(),
            subscribers: RefCell::default(),
            ids: Cell::new(0),
            waiting: RefCell::default(),
            warnings: RefCell::default(),
            cancels: RefCell::default(),
        });
        account.store.borrow_mut().venue = "hyperliquid".into();
        let flat = account.exchange.borrow().account(now());
        account.later(0., Due::Frame(account_frame(&flat)));
        account.flush();
        account
    }
    fn later(&self, ms: f64, due: Due) {
        self.due.borrow_mut().push((now() + ms, due));
    }
    /// Everything that is due, in order, and then what the engine wants of it.
    async fn run(self: Rc<Self>) {
        loop {
            self.collect();
            let next = {
                let due = self.due.borrow();
                let next = due.iter().enumerate();
                next.min_by(|a, b| a.1.0.total_cmp(&b.1.0))
                    .map(|(index, (at, _))| (index, *at))
            };
            let (index, at) = next.expect("the server always flushes again");
            if at > now() {
                let wait = Duration::from_secs_f64((at - now()).max(0.01) / 1_000.);
                tokio::select! {
                    () = tokio::time::sleep(wait) => {}
                    () = self.wake.notified() => {}
                }
                continue;
            }
            let (_, due) = self.due.borrow_mut().remove(index);
            self.handle(due);
        }
    }
    fn handle(&self, due: Due) {
        let mut engine = self.engine.borrow_mut();
        match due {
            Due::Timer(timer) => engine.handle(now(), Event::TimerFired { timer }),
            Due::Arrives(request) => {
                let body: Value = serde_json::from_str(request.body.as_deref().unwrap()).unwrap();
                let mut exchange = self.exchange.borrow_mut();
                // Both as Hyperliquid words them, the first on mainnet on 2026-12-31.
                let refused = |text: &str| json!({"status":"err","response":text});
                let expires = body["expiresAfter"].as_f64();
                let too_late = expires.is_some() && exchange.too_late > 0;
                if too_late || expires.is_some_and(|at| now() > at) {
                    exchange.expired += 1;
                    exchange.too_late -= usize::from(too_late);
                    let answer = refused("Action already expired");
                    self.later(self.trip, Due::Answer(request, answer));
                    return;
                }
                if body["action"]["type"] == "order" && exchange.out_of_requests {
                    let answer = refused(
                        "Too many cumulative requests sent (10001 > 10000) for cumulative volume traded $0.",
                    );
                    self.later(self.trip, Due::Answer(request, answer));
                    return;
                }
                if body["action"]["type"] == "order" && exchange.lose > 0 {
                    exchange.lose -= 1;
                    return;
                }
                let kind = body["action"]["type"].as_str().unwrap_or_default();
                let cancels = kind.starts_with("cancel").then_some(exchange.cancels);
                if cancels == Some(Cancels::Vanish) {
                    return;
                }
                if kind == "order" && std::mem::take(&mut exchange.secret) {
                    let oid = 1_000 + exchange.rows.len() as u64;
                    exchange.kept = Some(oid);
                    exchange.write(now(), &body["action"]);
                    exchange.frames.clear();
                    return;
                }
                let answer = if request.url.ends_with("/exchange") {
                    exchange.write(now(), &body["action"])
                } else {
                    let kind = body["type"].as_str().unwrap().to_owned();
                    *exchange.reads.entry(kind).or_default() += 1;
                    exchange.read(now(), &body)
                };
                drop(exchange);
                if cancels != Some(Cancels::Unanswered) {
                    self.later(self.trip, Due::Answer(request, answer));
                }
            }
            Due::Answer(request, answer) => {
                let response = Response {
                    status: 200,
                    headers: "",
                    body: &answer.to_string(),
                };
                let request = request.id;
                engine.handle(now(), Event::HttpResponse { request, response });
            }
            Due::Frame(frame) => message(&mut engine, self.socket, now(), &frame.to_string()),
            Due::Prices => {
                let prices = json!({"channel":"allMids","data":{"mids":{"BTC":"100","ETH":"100","SOL":"100"}}});
                message(&mut engine, self.socket, now(), &prices.to_string());
                self.later(1_000., Due::Prices);
            }
            Due::Flush => {
                drop(engine);
                self.flush();
                self.later(FLUSH_MS, Due::Flush);
            }
        }
        for frame in std::mem::take(&mut self.exchange.borrow_mut().frames) {
            self.later(self.trip, Due::Frame(frame));
        }
    }
    fn collect(&self) {
        let actions = prepared_now(&mut self.engine.borrow_mut());
        for action in actions {
            match action {
                Action::SetTimer { timer, at_ms } => {
                    self.due.borrow_mut().push((at_ms, Due::Timer(timer)));
                }
                Action::ClearTimer { timer } => {
                    let kept = |due: &Due| !matches!(due, Due::Timer(id) if *id == timer);
                    self.due.borrow_mut().retain(|(_, due)| kept(due));
                }
                Action::Http(request) => {
                    let mut extra = 0.;
                    if request.url.ends_with("/exchange") {
                        self.left.borrow_mut().push(now());
                        let body = request.body.as_deref().unwrap();
                        let body: Value = serde_json::from_str(body).unwrap();
                        if body["action"]["type"] == "order" {
                            let mut exchange = self.exchange.borrow_mut();
                            exchange.placements.push(body);
                            extra = exchange.late.take().unwrap_or(0.);
                        }
                    }
                    self.later(self.trip + extra, Due::Arrives(request));
                }
                Action::WsSend { text, .. } if text.contains("ping") => {
                    self.later(2. * self.trip, Due::Frame(json!({"channel":"pong"})));
                }
                Action::WsConnect { .. } | Action::WsClose { .. } => {
                    panic!("the socket must stay up at {}", now());
                }
                Action::Notice(Notice::CommandDone { command, result }) => {
                    self.answer(command, Ok(result));
                }
                Action::Notice(Notice::CommandFailed { command, error }) => {
                    self.answer(command, Err(error));
                }
                _ => {}
            }
        }
    }
    fn answer(&self, command: u32, result: Result<String, VenueError>) {
        if let Some(waiting) = self.waiting.borrow_mut().remove(&command) {
            let _ = waiting.send(result);
        }
    }
    /// What the server does with each flush (`Feed`, `RegistryPort::apply`).
    fn flush(&self) {
        let mut engine = self.engine.borrow_mut();
        let Some(frame) = engine.take_frame_owned(now(), false) else {
            return;
        };
        let fills = safe_cex_engine::wire::fills(&frame).expect("a whole frame");
        let since = self.store.borrow().engine_read;
        let minimum = |market: &_, kind| engine.order_minimum(market, kind);
        let snapshot = projection::project(engine.store(), &minimum, since);
        let change = projection::apply(&mut self.store.borrow_mut(), snapshot, fills, false);
        self.subscribers
            .borrow_mut()
            .retain(|subscriber| subscriber.send(change.clone()).is_ok());
    }
    /// The levels that rest, the nearest to the market first.
    fn levels(&self) -> Vec<u64> {
        let exchange = self.exchange.borrow();
        let level = |row: &Row| row.status == "open" && !row.reduces;
        let rows = exchange.rows.iter().filter(|(_, row)| level(row));
        rows.map(|(oid, _)| *oid).collect()
    }
    fn fill(&self, levels: &[u64], size: f64) {
        let mut exchange = self.exchange.borrow_mut();
        for level in levels {
            exchange.fill(now(), *level, size);
        }
        let account = exchange.account(now());
        exchange.frames.push(account_frame(&account));
        for frame in std::mem::take(&mut exchange.frames) {
            self.later(self.trip, Due::Frame(frame));
        }
        self.wake.notify_one();
    }
}

impl AccountPort for Account {
    fn store(&self) -> Ref<'_, AlgoStore> {
        self.store.borrow()
    }
    fn subscribe(&self) -> mpsc::UnboundedReceiver<Change> {
        let (sender, receiver) = mpsc::unbounded_channel();
        self.subscribers.borrow_mut().push(sender);
        receiver
    }
    fn next_command_id(&self) -> u32 {
        self.ids.set(self.ids.get() + 1);
        self.ids.get()
    }
    fn command(&self, command: Command) -> CommandFuture {
        let id = self.ids.get();
        let (sender, answer) = oneshot::channel();
        self.waiting.borrow_mut().insert(id, sender);
        let mut engine = self.engine.borrow_mut();
        engine.handle_command(now(), command, None).unwrap();
        self.wake.notify_one();
        Box::pin(async move { answer.await.expect("the engine answers every command") })
    }
    fn cancel_own_orders(
        &self,
        command: Command,
        _: Option<&str>,
        _: Option<Sent>,
    ) -> CommandFuture {
        if let Command::CancelOrdersWithSymbols { orders, .. } = &command {
            let ids = orders.iter().map(|order| order.id.clone());
            self.cancels.borrow_mut().extend(ids);
        }
        self.command(command)
    }
    fn capabilities(&self) -> safe_cex_engine::Capabilities {
        self.engine.borrow().capabilities()
    }
    fn emit(&self, op: &str, data: String) {
        if op == "warning" {
            self.warnings.borrow_mut().push(data);
        }
    }
}

struct Host;

impl GridHost for Host {
    fn context(&self, _: &str) -> Result<PlanContext, String> {
        Ok(PlanContext {
            market: MarketRules {
                price_tick: 0.1,
                price_digits: Some(5),
                amount_step: 0.00001,
                min_amount: 0.0,
                min_notional: 10.0,
                contract_size: 1.0,
            },
            fees: Fees {
                maker: 0.0002,
                taker: 0.0005,
            },
            margin: Margin::Cross { equity: 100_000.0 },
            maintenance_rate: 0.01,
            open_orders_left: None,
        })
    }
    fn refuses_start(&self, _: &str) -> Option<String> {
        None
    }
}

struct Clock(tokio::time::Instant);

impl executor::Executor for Clock {
    fn spawn(&self, task: executor::LocalFuture<()>) -> executor::TaskHandle {
        executor::TaskHandle::new(tokio::task::spawn_local(task).abort_handle())
    }
    fn sleep(&self, ms: f64) -> executor::LocalFuture<()> {
        let ms = ms.max(0.0);
        Box::pin(tokio::time::sleep(Duration::from_secs_f64(ms / 1_000.)))
    }
    fn monotonic_ms(&self) -> f64 {
        self.0.elapsed().as_secs_f64() * 1_000.
    }
    fn now_ms(&self) -> f64 {
        2_000. + self.monotonic_ms()
    }
}

fn now() -> f64 {
    executor::now_ms()
}

/// Starts a grid of fifty levels of 10 in each of the first `coins` coins.
async fn grids(trip: f64, coins: usize) -> (Rc<Account>, GridFactory, tokio::task::JoinHandle<()>) {
    let account = Account::new(trip);
    let cx = AlgoCx::new(account.clone(), Scope::new());
    let factory = GridFactory::new(cx.clone(), Rc::new(Host));
    let run = tokio::task::spawn_local(account.clone().run());
    tokio::time::sleep(Duration::from_secs(1)).await;

    let params = GridParams {
        side: GridSide::Long,
        lower: 50.0,
        upper: 99.0,
        levels: LEVELS as u32,
        spacing: Spacing::Arithmetic,
        size: 10.0 * LEVELS as f64,
        max_loss: 22_500.0,
    };
    for coin in &COINS[..coins] {
        let symbol = format!("{coin}-PERP");
        let planned = plan(&params, &Host.context(&symbol).unwrap()).unwrap();
        let start = json!({"id":coin,"symbol":symbol,"side":"long","lower":params.lower,
            "upper":params.upper,"levels":params.levels,"spacing":"arithmetic","size":params.size,
            "maxLoss":params.max_loss,"plan":plan_json(&planned)});
        factory
            .handle("grid:start", &start.to_string(), &cx)
            .unwrap();
        tokio::time::sleep(Duration::from_secs(120)).await;
    }
    let states = factory.active_grids();
    assert_eq!(
        account.levels().len(),
        LEVELS * coins,
        "{:?} {states:?}",
        account.warnings.borrow()
    );
    (account, factory, run)
}

/// Fifty levels of 10 whose every one fills these `parts`, one part each `every` ms. Returns the
/// longest that part of the position was without a working stop at Hyperliquid, and the most
/// orders open there at once.
async fn fifty_levels(trip: f64, parts: &[f64], every: u64, lose: bool) -> (f64, usize) {
    let (account, factory, run) = grids(trip, 1).await;
    let levels = account.levels();
    account.exchange.borrow_mut().lose = usize::from(lose);
    for part in parts {
        account.fill(&levels, *part);
        tokio::time::sleep(Duration::from_millis(every)).await;
    }
    tokio::time::sleep(Duration::from_secs(180)).await;
    let state = factory.active_grids().pop().expect("the grid runs");
    let warnings = account.warnings.borrow();
    // One that never arrived has expired, so the grid didn't have to pause for it. Before stops had
    // an expiry it stayed paused for good here (lead, 2026-12-31).
    assert_eq!(state["status"], "running", "{warnings:?}");
    assert_eq!(state["unprotectedSize"], 0.0);
    let exchange = account.exchange.borrow();
    assert_eq!(exchange.bare, [], "part of it never got a stop");
    let filled: f64 = parts.iter().sum();
    assert!((exchange.position - filled * LEVELS as f64).abs() < 1e-6);
    let close = |row: &&Row| row.status == "open" && row.trigger.is_none() && row.reduces;
    assert_eq!(exchange.rows.values().filter(close).count(), LEVELS);
    only_shared_stops_expire(&exchange.placements);
    let left = account.left.borrow();
    let nearest = left.windows(2).map(|pair| pair[1] - pair[0]);
    let nearest = nearest.fold(f64::MAX, f64::min);
    // Give or take the clock's rounding.
    assert!(nearest > 333.99, "{nearest} ms between two writes");
    run.abort();
    (exchange.longest, exchange.most_open)
}

/// Every other order leaves as it always did.
fn only_shared_stops_expire(placements: &[Value]) {
    for body in placements {
        let orders = body["action"]["orders"].as_array().unwrap();
        let stop = orders.len() == 1 && orders[0]["t"]["trigger"]["tpsl"] == "sl";
        assert_eq!(body.get("expiresAfter").is_some(), stop, "{body}");
    }
}

/// A server that stops with a grid of fifty levels in each of `coins` coins, one level filled.
/// Returns how long the last level stayed open, how long the server waited, and how many levels
/// it left open.
async fn stopping(trip: f64, coins: usize, cancels: Cancels) -> (f64, f64, usize) {
    let (account, factory, run) = grids(trip, coins).await;
    let nearest = account.levels()[0];
    let size = account.exchange.borrow().rows[&nearest].left;
    account.fill(&[nearest], size);
    tokio::time::sleep(Duration::from_secs(10)).await;
    let kept = |account: &Account| -> Vec<u64> {
        let exchange = account.exchange.borrow();
        let kept = |row: &Row| row.status == "open" && row.reduces;
        let rows = exchange.rows.iter().filter(|(_, row)| kept(row));
        rows.map(|(oid, _)| *oid).collect()
    };
    let before = kept(&account);
    assert_eq!(
        before.len(),
        2,
        "the filled level has a stop and a closing order"
    );
    {
        let mut exchange = account.exchange.borrow_mut();
        exchange.cancels = cancels;
        exchange.cancelled.clear();
        exchange.reads.clear();
    }
    account.left.borrow_mut().clear();

    if cancels == Cancels::TradersToo {
        let id = account.levels()[7].to_string();
        let command = Command::CancelOrdersWithSymbols {
            command: account.next_command_id(),
            orders: vec![CancelOrderRef {
                id,
                symbol: format!("{}-PERP", COINS[0]),
            }],
            own_orders: false,
        };
        drop(account.command(command));
    }

    let began = now();
    let last = async {
        while !account.levels().is_empty() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        now() - began
    };
    let stop = async {
        let settled = factory.shutdown(StopReason::ServerRestart).await;
        (settled, now() - began)
    };
    let last = tokio::time::timeout(Duration::from_secs(10), last);
    let (last, (settled, waited)) = tokio::join!(last, stop);
    let left = account.levels().len();
    assert_eq!(settled, left == 0, "{:?}", account.warnings.borrow());
    assert_eq!(kept(&account), before, "stops and closing orders stay");
    if cancels != Cancels::TradersToo {
        assert_eq!(
            account.left.borrow().len(),
            coins,
            "one action for each coin"
        );
    }
    let exchange = account.exchange.borrow();
    println!("reads: {:?}", exchange.reads);
    if matches!(cancels, Cancels::Answered | Cancels::Unanswered) {
        // One list and one read of the fills (two requests) a coin, no look-up of each level.
        assert!(!exchange.reads.contains_key("orderStatus"));
        assert!(exchange.reads.values().sum::<usize>() <= 3 * coins);
    }
    for ids in &exchange.cancelled {
        let price = |id: &u64| exchange.rows[id].price.parse::<f64>().unwrap();
        assert!(
            ids.is_sorted_by(|a, b| price(a) > price(b)),
            "nearest first"
        );
    }
    run.abort();
    (last.unwrap_or(f64::INFINITY), waited, left)
}

async fn stops_within(limit: f64, trip: f64, coins: usize, cancels: Cancels) {
    LocalSet::new()
        .run_until(async {
            let clock = Clock(tokio::time::Instant::now());
            let old = executor::set_current(Some(Rc::new(clock)));
            let (last, waited, left) = stopping(trip, coins, cancels).await;
            executor::set_current(old);
            println!(
                "{} levels, {trip} ms away, {cancels:?}: the last closed after {last:.0} ms, \
                 the server waited {waited:.0} ms, {left} left open",
                coins * LEVELS
            );
            assert!(last <= limit, "{last} ms until the last level closed");
            assert!(waited <= 8_100., "{waited} ms");
        })
        .await;
}

async fn within(limit: f64, trip: f64, every: u64, lose: bool) {
    // Each part is more than all before it, so what stands never covers the next.
    let parts = [0.5, 0.6, 1.2, 2.4, 4.8];
    LocalSet::new()
        .run_until(async {
            let clock = Clock(tokio::time::Instant::now());
            let old = executor::set_current(Some(Rc::new(clock)));
            let (longest, most) = fifty_levels(trip, &parts, every, lose).await;
            executor::set_current(old);
            println!("{trip} ms away, parts {every} ms apart: {longest:.0} ms, {most} orders open");
            assert!(longest <= limit, "{longest} ms without a stop");
        })
        .await;
}

/// The worst found over 40 paces from 100 to 2,950 ms was 1,286 ms: a larger stop waits until the
/// last has stood for a second.
#[tokio::test(start_paused = true)]
async fn a_part_fill_gets_its_stop_within_a_second_and_a_half() {
    within(1_400., 150., 700, false).await;
    within(1_400., 50., 250, false).await;
}

/// The grid is replacing its closing orders when the parts come. A stop once waited behind those
/// for 2,367 ms.
#[tokio::test(start_paused = true)]
async fn a_stop_does_not_wait_behind_the_closing_orders() {
    within(700., 50., 1_600, false).await;
}

/// Hyperliquid never gets the first stop and nothing answers, so a second follows after 3 s.
#[tokio::test(start_paused = true)]
async fn a_lost_stop_leaves_a_part_fill_bare_for_three_seconds() {
    within(3_300., 50., 1_000, true).await;
}

/// A server has 8 seconds to stop. With one action for each level, fifty levels took 17.
#[tokio::test(start_paused = true)]
async fn a_server_that_stops_closes_every_level_in_time() {
    for coins in [1, 3] {
        stops_within(1_000., 50., coins, Cancels::Answered).await;
        stops_within(1_200., 150., coins, Cancels::Answered).await;
    }
}

/// The two cancels name the same level. The others must not stay open for it.
#[tokio::test(start_paused = true)]
async fn a_trader_cancelling_one_level_does_not_keep_the_others_open() {
    stops_within(3_000., 150., 1, Cancels::TradersToo).await;
}

/// The levels that leave the list are read, so a lost answer is not taken for open levels.
#[tokio::test(start_paused = true)]
async fn a_lost_answer_does_not_leave_the_levels_in_doubt() {
    for coins in [1, 3] {
        stops_within(1_200., 150., coins, Cancels::Unanswered).await;
    }
}

/// Nothing arrives: the server says so, and the restored grids cancel what is left.
#[tokio::test(start_paused = true)]
async fn cancels_that_never_arrive_leave_the_levels_and_the_server_says_so() {
    for coins in [1, 3] {
        stops_within(f64::INFINITY, 150., coins, Cancels::Vanish).await;
    }
}

/// Hyperliquid's answer alone puts the accepted stop into our open orders. That does not show it,
/// so the one it takes over from stays until a new list does (lead, 2026-12-31).
#[tokio::test(start_paused = true)]
async fn an_accepted_fourth_stop_is_not_shown_yet() {
    LocalSet::new()
        .run_until(async {
            let clock = Clock(tokio::time::Instant::now());
            let old = executor::set_current(Some(Rc::new(clock)));
            let (account, factory, run) = grids(50., 1).await;
            let levels = account.levels();
            let shared = || -> Vec<(u64, f64, &'static str)> {
                let exchange = account.exchange.borrow();
                let own = |row: &&Row| row.trigger.is_some() && row.of.is_none();
                let rows = exchange.rows.iter().filter(|(_, row)| own(row));
                rows.map(|(oid, row)| (*oid, row.size, row.status))
                    .collect()
            };
            account.fill(&levels[..1], 0.5);
            tokio::time::sleep(Duration::from_secs(5)).await;
            assert_eq!(shared().len(), 1);
            let first = shared()[0];

            // Two get lost, and the one after them is accepted but not found.
            {
                let mut exchange = account.exchange.borrow_mut();
                exchange.lose = 2;
                exchange.hides = Some(1_000 + exchange.rows.len() as u64);
            }
            account.fill(&levels[..1], 0.6);
            tokio::time::sleep(Duration::from_secs(9)).await;
            let stops = shared();
            assert_eq!(stops.len(), 2, "{stops:?}");
            assert_eq!(stops[0], first, "the old one stays");
            let asked = || account.cancels.borrow().contains(&first.0.to_string());
            assert!(!asked(), "nothing has shown the new one");
            assert_eq!(stops[1].2, "open");

            account.exchange.borrow_mut().hides = None;
            tokio::time::sleep(Duration::from_secs(20)).await;
            let stops = shared();
            assert!(asked());
            assert_eq!(stops[0].2, "canceled", "{stops:?}");
            assert_eq!(stops[1].2, "open");
            let state = factory.active_grids().pop().expect("the grid runs");
            assert_eq!(state["status"], "running", "{state}");
            run.abort();
            executor::set_current(old);
        })
        .await;
}

/// One level of a running grid fills for a part, after `setup`. `check` looks 200 s later.
async fn after_a_part_fill(setup: fn(&mut Exchange), check: fn(&Exchange, &Value, &[String])) {
    LocalSet::new()
        .run_until(async {
            let clock = Clock(tokio::time::Instant::now());
            let old = executor::set_current(Some(Rc::new(clock)));
            let (account, factory, run) = grids(50., 1).await;
            setup(&mut account.exchange.borrow_mut());
            account.exchange.borrow_mut().placements.clear();
            account.fill(&account.levels()[..1], 0.5);
            tokio::time::sleep(Duration::from_secs(200)).await;
            let state = factory.active_grids().pop().expect("the grid runs");
            let warnings = account.warnings.borrow();
            check(&account.exchange.borrow(), &state, &warnings);
            run.abort();
            executor::set_current(old);
        })
        .await;
}

fn open_stops(exchange: &Exchange) -> usize {
    let own = |row: &&Row| row.trigger.is_some() && row.of.is_none() && row.status == "open";
    exchange.rows.values().filter(own).count()
}

/// Twelve seconds on the way. Hyperliquid refuses it, so it can't rest beside the one that followed.
#[tokio::test(start_paused = true)]
async fn a_stop_that_arrives_after_its_expiry_is_refused() {
    let setup = |exchange: &mut Exchange| exchange.late = Some(12_000.);
    after_a_part_fill(setup, |exchange, state, warnings| {
        assert_eq!(exchange.expired, 1);
        assert_eq!(open_stops(exchange), 1);
        assert_eq!(state["status"], "running", "{warnings:?}");
        assert_eq!(state["unprotectedSize"], 0.0);
    })
    .await;
}

/// The refusal proves that the stop never becomes an order, and says nothing against it. So it is sent
/// again without waiting.
#[tokio::test(start_paused = true)]
async fn a_stop_refused_as_expired_is_sent_again() {
    let setup = |exchange: &mut Exchange| (exchange.lose, exchange.too_late) = (0, 1);
    after_a_part_fill(setup, |exchange, state, warnings| {
        assert_eq!(exchange.expired, 1);
        assert_eq!(open_stops(exchange), 1);
        // An answer that says nothing takes over three seconds.
        assert!(exchange.longest < 1_500., "{} ms without", exchange.longest);
        assert_eq!(warnings, [""; 0]);
        assert_eq!(state["status"], "running");
        assert_eq!(state["unprotectedSize"], 0.0);
    })
    .await;
}

/// Each refusal costs five requests, so the wait doubles, and each try has an expiry of its own.
#[tokio::test(start_paused = true)]
async fn a_stop_refused_as_expired_again_and_again_waits_longer_each_time() {
    let setup = |exchange: &mut Exchange| (exchange.lose, exchange.too_late) = (0, 3);
    after_a_part_fill(setup, |exchange, state, warnings| {
        assert_eq!(exchange.expired, 3);
        assert_eq!(open_stops(exchange), 1);
        let expiries = exchange.placements.iter();
        let expiries: Vec<f64> = expiries
            .filter_map(|body| body["expiresAfter"].as_f64())
            .collect();
        let gaps: Vec<f64> = expiries.windows(2).map(|two| two[1] - two[0]).collect();
        assert_eq!(gaps.len(), 3, "{expiries:?}");
        for (gap, wait) in gaps.iter().zip([250., 500., 1_000.]) {
            assert!(*gap >= wait, "{gaps:?}");
        }
        assert!(exchange.longest < 3_500., "{} ms without", exchange.longest);
        assert_eq!(state["status"], "running", "{warnings:?}");
        assert_eq!(state["unprotectedSize"], 0.0);
    })
    .await;
}

/// Eight seconds on the way: it is accepted, and one of the two goes.
#[tokio::test(start_paused = true)]
async fn a_stop_that_arrives_late_but_before_its_expiry_rests() {
    let setup = |exchange: &mut Exchange| exchange.late = Some(8_000.);
    after_a_part_fill(setup, |exchange, state, warnings| {
        assert_eq!(exchange.expired, 0);
        assert_eq!(open_stops(exchange), 1);
        let own = |row: &&Row| row.trigger.is_some() && row.of.is_none();
        assert_eq!(exchange.rows.values().filter(own).count(), 2);
        assert_eq!(state["status"], "running", "{warnings:?}");
        assert_eq!(state["unprotectedSize"], 0.0);
    })
    .await;
}

/// It was accepted in time and rests, though nothing ever said so. After its expiry the cancel by its
/// client ID takes it away.
#[tokio::test(start_paused = true)]
async fn a_stop_that_nothing_shows_goes_by_its_client_id() {
    let setup = |exchange: &mut Exchange| exchange.secret = true;
    after_a_part_fill(setup, |exchange, state, warnings| {
        assert_eq!(state["status"], "running", "{warnings:?}");
        let hidden = &exchange.rows[&exchange.kept.unwrap()];
        assert_eq!(
            exchange.by_client_id,
            std::slice::from_ref(&hidden.cloid),
            "{warnings:?}"
        );
        assert_eq!(hidden.status, "canceled");
        assert_eq!(open_stops(exchange), 1);
        assert_eq!(state["unprotectedSize"], 0.0);
    })
    .await;
}

/// The same without an expiry. The connection never brought an answer, so the stop could still
/// arrive after its cancel: nothing is sent, and the grid stays paused beside another stop.
#[tokio::test(start_paused = true)]
async fn a_lost_stop_without_an_expiry_keeps_the_grid_paused() {
    let setup = |exchange: &mut Exchange| (exchange.secret, exchange.wrong_clock) = (true, true);
    after_a_part_fill(setup, |exchange, state, warnings| {
        let expires = |body: &Value| body.get("expiresAfter").is_some();
        assert!(!exchange.placements.iter().any(expires));
        assert_eq!(exchange.by_client_id, [Value::Null; 0], "{warnings:?}");
        assert_eq!(state["status"], "paused", "{warnings:?}");
        assert_eq!(state["unprotectedSize"], 0.0);
    })
    .await;
}

/// A write that comes late costs five requests, so none expires once the account is out of them.
#[tokio::test(start_paused = true)]
async fn no_stop_expires_once_the_account_is_out_of_requests() {
    let setup = |exchange: &mut Exchange| exchange.out_of_requests = true;
    after_a_part_fill(setup, |exchange, _, warnings| {
        let expires = |body: &Value| body.get("expiresAfter").is_some();
        let stops: Vec<bool> = exchange.placements.iter().map(expires).collect();
        assert!(stops.len() > 1, "{warnings:?}");
        assert!(stops[0], "nothing had said so yet");
        assert!(stops[1..].iter().all(|expires| !expires), "{stops:?}");
    })
    .await;
}
