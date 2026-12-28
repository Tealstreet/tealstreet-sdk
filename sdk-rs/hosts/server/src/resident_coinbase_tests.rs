//! TEAL-1122: the resident on US futures, its commands answered by the real Coinbase engine (its own
//! `prepare_job` and order lists) over an exchange made here. A fake port would take a placement that
//! engine refuses, and would not list an order the engine only assumes.

use super::*;
use safe_cex_algos::projection;
use safe_cex_engine::{
    Action as EngineAction, Engine, Event as EngineEvent, HttpRequest, Method, Notice, Response,
    SocketId, TimerId, test_support,
};
use safe_cex_venue_coinbase::{Coinbase, Options};

const FUTURE: &str = "BTC-CDE";
/// Where a max loss of 100, less fees, puts the stop of 10 contracts at 60,000.
const FIRST_STOP: &str = "59065";
const START: f64 = 1_000_000.0;
const PRODUCTS: &str = r#"{"products":[{"product_id":"BTC-CDE","product_type":"FUTURE","base_currency_id":"BTC","quote_currency_id":"USD","status":"TRADING","base_increment":"1","price_increment":"5","base_min_size":"1","base_max_size":"1000","price":"60000","volume_24h":"2","price_percentage_change_24h":"1","future_product_details":{"contract_expiry_type":"EXPIRING","contract_root_unit":"BTC","contract_size":"0.01"}}]}"#;

#[derive(Clone, Debug)]
struct Row {
    id: String,
    client: String,
    config: Value,
    status: &'static str,
}

struct Exchange {
    engine: Engine<Coinbase>,
    clock: Rc<Clock>,
    now: f64,
    timers: Vec<(f64, TimerId)>,
    socket: Option<SocketId>,
    sequence: u64,
    done: BTreeMap<CommandId, Result<String, VenueError>>,
    fills: Vec<Fill>,
    change: Change,
    /// A long of this many contracts entered at this price.
    contracts: u32,
    entry: f64,
    rows: Vec<Row>,
    /// Orders taken so far, so no id is given twice.
    placed: usize,
    /// What reached it, in order: "place", "cancel" and "list" (a whole scan's first page).
    log: Vec<&'static str>,
    refuses_cancels: bool,
    /// The user stream says a stop was cancelled, as Coinbase's does; else only the next list shows it gone.
    streams_cancels: bool,
    /// Cancelled stops it has yet to say.
    cancelled: Vec<Row>,
    /// Answers each list as if the newest order were not there.
    hides_newest: bool,
    /// The product whose list also shows a bracket the trader placed on Coinbase, which the engine cannot map.
    bracket: Option<&'static str>,
    brackets_listed: usize,
}

impl Exchange {
    fn body(&mut self, request: &HttpRequest) -> String {
        let url = &request.url;
        let sent = || -> Value {
            serde_json::from_str(&request.body.as_ref().expect("a write's body").to_string())
                .unwrap()
        };
        if request.method == Method::Post && url.ends_with("/batch_cancel") {
            self.log.push("cancel");
            let ids: Vec<String> = serde_json::from_value(sent()["order_ids"].clone()).unwrap();
            let refuses = self.refuses_cancels;
            if !refuses {
                let rows = std::mem::take(&mut self.rows);
                let (gone, left) = rows.into_iter().partition(|row| ids.contains(&row.id));
                self.rows = left;
                if self.streams_cancels {
                    self.cancelled = gone;
                }
            }
            let answers = ids.iter().map(|id| {
                json!({ "success": !refuses, "order_id": id, "failure_reason": "UNKNOWN_CANCEL_FAILURE_REASON" })
            });
            return json!({ "results": answers.collect::<Vec<_>>() }).to_string();
        }
        if request.method == Method::Post {
            self.log.push("place");
            let sent = sent();
            assert_eq!(sent["side"], "SELL", "only stops of the long");
            self.placed += 1;
            let id = format!("stop-{}", self.placed);
            self.rows.push(Row {
                id: id.clone(),
                client: sent["client_order_id"].as_str().unwrap().into(),
                config: sent["order_configuration"].clone(),
                status: "OPEN",
            });
            return json!({ "success": true, "success_response": { "order_id": id } }).to_string();
        }
        if url.ends_with("/key_permissions") {
            return r#"{"can_view":true,"can_trade":true,"portfolio_uuid":"one"}"#.into();
        }
        if url.ends_with("/portfolios") {
            return r#"{"portfolios":[{"uuid":"one","type":"DEFAULT"}]}"#.into();
        }
        if url.contains("/cfm/balance_summary") {
            return r#"{"balance_summary":{"total_usd_balance":{"value":"10000"},"available_margin":{"value":"9000"},"unrealized_pnl":{"value":"0"}}}"#.into();
        }
        if url.contains("/portfolios/one") {
            return r#"{"breakdown":{"spot_positions":[]}}"#.into();
        }
        if url.contains("/cfm/positions") {
            let held = (self.contracts > 0).then(|| {
                json!({ "product_id": FUTURE, "side": "LONG", "number_of_contracts": self.contracts.to_string(),
                    "avg_entry_price": self.entry.to_string(), "current_price": "60000", "unrealized_pnl": "0" })
            });
            return json!({ "positions": held.into_iter().collect::<Vec<_>>() }).to_string();
        }
        if url.contains("/orders/historical/batch") {
            let open = url.contains("order_status=OPEN") && url.contains("FUTURE");
            if open {
                self.log.push("list");
            }
            let hidden = usize::from(self.hides_newest);
            let shown = self.rows.len().saturating_sub(hidden);
            let mut rows: Vec<Value> = self.rows[..shown]
                .iter()
                .filter(|row| open && row.status == "OPEN")
                .map(|row| {
                    json!({ "order_id": row.id, "client_order_id": row.client, "product_id": FUTURE,
                        "side": "SELL", "status": row.status, "filled_size": "0", "order_type": "STOP_LIMIT",
                        "order_configuration": row.config })
                })
                .collect();
            if let Some(kind) = self.bracket
                && url.contains("order_status=OPEN")
                && url.contains(&format!("product_type={kind}"))
            {
                let product = if kind == "FUTURE" { FUTURE } else { "BTC-USD" };
                rows.push(json!({ "order_id": "bracket", "client_order_id": "made-on-coinbase", "product_id": product,
                    "side": "SELL", "status": "OPEN", "filled_size": "0", "order_type": "BRACKET",
                    "order_configuration": { "trigger_bracket_gtc": { "base_size": "1", "limit_price": "70000",
                        "stop_trigger_price": "50000" } } }));
                self.brackets_listed += 1;
            }
            return json!({ "orders": rows, "has_next": false }).to_string();
        }
        if url.contains("/products") {
            let futures =
                url.contains("product_type=FUTURE") && !url.contains("contract_expiry_type=PERP");
            return if futures {
                PRODUCTS.into()
            } else {
                r#"{"products":[]}"#.into()
            };
        }
        if url.contains("international") {
            return "[]".into();
        }
        panic!("unhandled {url}")
    }

    /// Answers everything the engine asks for now; true when it asked for anything.
    fn answer(&mut self) -> bool {
        let actions = test_support::prepared_actions(&mut self.engine, self.now);
        let mut asked = false;
        for action in actions {
            match action {
                EngineAction::Http(request) => {
                    asked = true;
                    let body = self.body(&request);
                    self.engine.handle(
                        self.now,
                        EngineEvent::HttpResponse {
                            request: request.id,
                            response: Response {
                                status: 200,
                                headers: "",
                                body: &body,
                            },
                        },
                    );
                    for row in std::mem::take(&mut self.cancelled) {
                        let mut gone = Self::streamed(&row);
                        gone["status"] = json!("CANCELLED");
                        gone["leaves_quantity"] = json!("0");
                        self.user("update", &json!([gone]).to_string());
                    }
                }
                EngineAction::Notice(Notice::CommandDone { command, result }) => {
                    self.done.insert(command, Ok(result));
                }
                EngineAction::Notice(Notice::CommandFailed { command, error }) => {
                    self.done.insert(command, Err(error));
                }
                EngineAction::SetTimer { timer, at_ms } => self.timers.push((at_ms, timer)),
                EngineAction::ClearTimer { timer } => self.timers.retain(|(_, t)| *t != timer),
                EngineAction::WsConnect { socket, url, .. } if url.contains("ws-user") => {
                    self.socket = Some(socket);
                    self.sequence = 0;
                    self.engine
                        .handle(self.now, EngineEvent::WsOpened { socket });
                    let resting = json!(self.rows.iter().map(Self::streamed).collect::<Vec<_>>());
                    self.user("snapshot", &resting.to_string());
                }
                _ => {}
            }
        }
        asked
    }

    /// A resting stop as the user stream lists it.
    fn streamed(row: &Row) -> Value {
        let stop = &row.config["stop_limit_stop_limit_gtc"];
        json!({ "order_id": row.id, "client_order_id": row.client, "product_id": FUTURE,
            "status": "OPEN", "order_side": "SELL", "order_type": "Stop Limit",
            "cumulative_quantity": "0", "leaves_quantity": stop["base_size"], "avg_price": "0",
            "limit_price": stop["limit_price"], "stop_price": stop["stop_price"] })
    }

    /// The stream says it is alive, without which the engine opens another.
    fn heartbeat(&mut self) {
        let Some(socket) = self.socket else { return };
        let text = format!(
            r#"{{"channel":"heartbeats","sequence_num":{},"events":[]}}"#,
            self.sequence
        );
        self.sequence += 1;
        let beat = EngineEvent::WsMessage {
            socket,
            text: &text,
        };
        self.engine.handle(self.now, beat);
    }

    fn user(&mut self, kind: &str, orders: &str) {
        let text = format!(
            r#"{{"channel":"user","sequence_num":{},"events":[{{"type":"{kind}","orders":{orders}}}]}}"#,
            self.sequence
        );
        self.sequence += 1;
        let socket = self.socket.expect("the user stream");
        let message = EngineEvent::WsMessage {
            socket,
            text: &text,
        };
        self.engine.handle(self.now, message);
    }

    /// The stop `id` fires and fills whole.
    fn fill(&mut self, id: &str) {
        let at = self.rows.iter().position(|row| row.id == id).unwrap();
        let row = self.rows.remove(at);
        let stop = &row.config["stop_limit_stop_limit_gtc"];
        let filled = json!([{ "order_id": row.id, "client_order_id": row.client, "product_id": FUTURE,
            "status": "FILLED", "order_side": "SELL", "order_type": "Stop Limit",
            "cumulative_quantity": stop["base_size"], "leaves_quantity": "0", "avg_price": stop["stop_price"],
            "limit_price": stop["limit_price"], "stop_price": stop["stop_price"] }]);
        self.user("update", &filled.to_string());
    }

    /// The next thing that happens by `until`; false when nothing is left before it.
    fn step(&mut self, until: f64) -> bool {
        if self.answer() {
            return true;
        }
        self.timers.sort_by(|a, b| a.0.total_cmp(&b.0));
        if self.timers.first().is_none_or(|(at, _)| *at > until) {
            return false;
        }
        let (at, timer) = self.timers.remove(0);
        self.now = self.now.max(at);
        self.clock.0.set(self.now);
        self.engine
            .handle(self.now, EngineEvent::TimerFired { timer });
        true
    }

    fn command(&mut self, id: CommandId, command: Command) -> Result<String, VenueError> {
        self.engine.handle(self.now, EngineEvent::Command(command));
        let until = self.now + 30_000.0;
        loop {
            if let Some(answer) = self.done.remove(&id) {
                return answer;
            }
            assert!(self.step(until), "no answer to a command");
        }
    }

    /// Shows the resident's port the engine's store as the algo host does.
    fn project(&mut self, store: &mut AlgoStore) {
        if let Some(frame) = self.engine.take_frame(self.now) {
            self.fills
                .extend(safe_cex_engine::wire::fills(frame).unwrap_or_default());
        }
        let engine = &self.engine;
        let snapshot = projection::project(
            engine.store(),
            &|market, kind| engine.order_minimum(market, kind),
            store.engine_read,
        );
        let change = projection::apply(store, snapshot, Vec::new(), false);
        self.change.orders |= change.orders;
        self.change.orders_read |= change.orders_read;
        self.change.positions |= change.positions;
    }
}

struct Futures {
    world: World,
    exchange: Rc<RefCell<Exchange>>,
    _clock: ClockGuard,
}

impl Futures {
    /// A resident on an account long 10 contracts at 60,000, its first stop placed and listed.
    async fn protected() -> Self {
        Self::protected_beside(None).await
    }

    /// The same, with a bracket of the trader's listed under this product all along.
    async fn protected_beside(bracket: Option<&'static str>) -> Self {
        let guard = ClockGuard::at(START);
        let venue = Coinbase::new(Options {
            key: "organizations/test/apiKeys/test".into(),
            secret: "BwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwc=".into(),
            ..Options::default()
        })
        .unwrap();
        let mut engine = test_support::seeded_engine(venue);
        engine.start(START);
        let exchange = Rc::new(RefCell::new(Exchange {
            engine,
            clock: guard.clock.clone(),
            now: START,
            timers: Vec::new(),
            socket: None,
            sequence: 0,
            done: BTreeMap::new(),
            fills: Vec::new(),
            change: Change::default(),
            contracts: 10,
            entry: 60_000.0,
            rows: Vec::new(),
            placed: 0,
            log: Vec::new(),
            refuses_cancels: false,
            streams_cancels: true,
            cancelled: Vec::new(),
            hides_newest: false,
            bracket,
            brackets_listed: 0,
        }));
        let mut world = world();
        {
            let mut store = world.venue.store.borrow_mut();
            *store = AlgoStore {
                venue: "coinbase".into(),
                ..AlgoStore::default()
            };
        }
        let through = {
            let (exchange, venue) = (exchange.clone(), Rc::downgrade(&world.venue));
            Rc::new(move |command: &Command| {
                let mut exchange = exchange.borrow_mut();
                let id = command.completion_id().expect("a command with an answer");
                let answer = exchange.command(id, command.clone());
                let venue = venue.upgrade().unwrap();
                exchange.project(&mut venue.store.borrow_mut());
                answer
            })
        };
        let refresh = through.clone();
        *world.venue.answer.borrow_mut() = Some(Box::new(move |command| through(command)));
        *world.venue.on_refresh.borrow_mut() = Some(Box::new(move |command| {
            refresh(command).unwrap();
        }));
        // as this engine answers one (`refreshes_orders` false)
        world.venue.orders_read.set(ReadAnswer::Unsupported);
        world.resident.deliver(&delivery(1, true));
        let mut futures = Futures {
            world,
            exchange,
            _clock: guard,
        };
        for _ in 0..400 {
            futures.run(100.0).await;
        }
        assert_eq!(futures.writes(), ["place"]);
        assert_eq!(
            futures.resting(),
            [(FIRST_STOP.to_owned(), "10".to_owned())]
        );
        futures.exchange.borrow_mut().log.clear();
        futures
    }

    /// `ms` of the exchange, then what the resident's loop does on it.
    async fn run(&mut self, ms: f64) {
        let (fills, change) = {
            let mut exchange = self.exchange.borrow_mut();
            let until = exchange.now + ms;
            while exchange.step(until) {}
            exchange.now = exchange.now.max(until);
            exchange.clock.0.set(exchange.now);
            exchange.heartbeat();
            exchange.project(&mut self.world.venue.store.borrow_mut());
            (
                std::mem::take(&mut exchange.fills),
                std::mem::take(&mut exchange.change),
            )
        };
        let (resident, now) = (&mut self.world.resident, executor::now_ms());
        let due = resident.rechecks.values().any(|at| *at <= now);
        resident.rechecks.retain(|_, at| *at > now);
        let woken = resident.settle_filled(&fills) | resident.wakes(&change) | due;
        resident.round(woken).await;
    }

    /// Runs until `done`, at most `ms`; how long it took.
    async fn until(&mut self, ms: f64, done: impl Fn(&Exchange) -> bool) -> f64 {
        let from = executor::now_ms();
        while !done(&self.exchange.borrow()) {
            assert!(
                executor::now_ms() - from < ms,
                "not in {ms} ms: {:?}",
                self.exchange.borrow().log
            );
            self.run(100.0).await;
        }
        executor::now_ms() - from
    }

    fn writes(&self) -> Vec<&'static str> {
        let log = &self.exchange.borrow().log;
        log.iter().copied().filter(|what| *what != "list").collect()
    }

    /// The trigger and size of each stop the exchange holds.
    fn resting(&self) -> Vec<(String, String)> {
        let exchange = self.exchange.borrow();
        let stops = exchange
            .rows
            .iter()
            .map(|row| &row.config["stop_limit_stop_limit_gtc"]);
        stops
            .map(|stop| {
                let text = |key: &str| stop[key].as_str().unwrap().to_owned();
                (text("stop_price"), text("base_size"))
            })
            .collect()
    }

    fn holds_only_the_moved_stop(&self) {
        let resting = self.resting();
        let [(at, size)] = &resting[..] else {
            panic!("{resting:?}")
        };
        let moved = at.parse::<f64>().unwrap() - FIRST_STOP.parse::<f64>().unwrap();
        assert!(
            (400.0..600.0).contains(&moved) && size == "10",
            "{resting:?}"
        );
    }

    fn enters_at(&self, entry: f64) {
        self.exchange.borrow_mut().entry = entry;
    }
}

fn placed(exchange: &Exchange) -> bool {
    exchange.log.contains(&"place")
}

fn cancelled(exchange: &Exchange) -> bool {
    exchange.log.contains(&"cancel")
}

// the engine lists the new stop itself once it is accepted, so only a list read after that lets the old one go
#[tokio::test(start_paused = true)]
async fn a_us_futures_stop_moves_by_a_full_size_one_the_exchange_lists_first() {
    let mut futures = Futures::protected().await;
    futures.exchange.borrow_mut().streams_cancels = false;
    futures.enters_at(60_500.0);
    futures.until(40_000.0, placed).await;
    let own = futures.world.venue.store.borrow().orders.len();
    assert_eq!(own, 2, "the engine's own row of the new stop is there");
    futures.until(10_000.0, cancelled).await;
    let log = futures.exchange.borrow().log.clone();
    let at = |what: &str| log.iter().rposition(|entry| *entry == what).unwrap();
    assert!(
        at("place") < at("list") && at("list") < at("cancel"),
        "{log:?}"
    );
    futures.run(20_000.0).await;
    assert_eq!(futures.writes(), ["place", "cancel"]);
    futures.holds_only_the_moved_stop();
    assert!(auto_stop_failures(&futures.world).is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_us_futures_stop_follows_a_smaller_position() {
    let mut futures = Futures::protected().await;
    futures.exchange.borrow_mut().contracts = 4;
    for _ in 0..600 {
        futures.run(100.0).await;
    }
    assert_eq!(futures.writes(), ["place", "cancel"]);
    let resting = futures.resting();
    assert_eq!(resting.len(), 1, "{resting:?}");
    assert_eq!(resting[0].1, "4");
    assert!(auto_stop_failures(&futures.world).is_empty());
}

// a stop beside no position opens one, so nothing is waited for once the new stop filled
#[tokio::test(start_paused = true)]
async fn a_new_us_futures_stop_that_fills_first_takes_the_old_one_with_it() {
    for next_trade in [false, true] {
        let mut futures = Futures::protected().await;
        futures.enters_at(60_500.0);
        futures.until(40_000.0, placed).await;
        {
            let mut exchange = futures.exchange.borrow_mut();
            let new = exchange.rows.last().unwrap().id.clone();
            exchange.log.clear();
            exchange.contracts = 0;
            exchange.fill(&new);
        }
        let took = futures.until(5_000.0, cancelled).await;
        assert!(took <= 1_500.0, "{next_trade}: {took} ms");
        assert!(
            !futures.writes().contains(&"place"),
            "{next_trade}: the cancel goes first"
        );
        futures.run(6_000.0).await;
        if next_trade {
            futures.exchange.borrow_mut().contracts = 10;
        }
        for _ in 0..300 {
            futures.run(100.0).await;
        }
        let resting = futures.resting();
        assert_eq!(resting.len(), usize::from(next_trade), "{resting:?}");
        let told = auto_stop_failures(&futures.world);
        assert!(told.is_empty(), "{next_trade}: {told:?}");
    }
}

#[tokio::test(start_paused = true)]
async fn a_refused_us_futures_cancel_is_told_once_and_tried_until_it_lands() {
    let mut futures = Futures::protected().await;
    futures.exchange.borrow_mut().refuses_cancels = true;
    futures.enters_at(60_500.0);
    futures.until(40_000.0, placed).await;
    for _ in 0..600 {
        futures.run(100.0).await;
    }
    let tries = futures
        .writes()
        .iter()
        .filter(|what| **what == "cancel")
        .count();
    assert!((2..=12).contains(&tries), "{:?}", futures.writes());
    assert_eq!(
        futures.resting().len(),
        2,
        "the new stop is never taken back"
    );
    assert_eq!(auto_stop_failures(&futures.world).len(), 1);
    futures.exchange.borrow_mut().refuses_cancels = false;
    for _ in 0..900 {
        futures.run(100.0).await;
    }
    futures.holds_only_the_moved_stop();
    assert_eq!(auto_stop_failures(&futures.world).len(), 1);
}

#[tokio::test(start_paused = true)]
async fn a_new_us_futures_stop_never_listed_keeps_the_old_one_and_is_told() {
    let mut futures = Futures::protected().await;
    futures.exchange.borrow_mut().hides_newest = true;
    futures.enters_at(60_500.0);
    // the first stop is hidden too until there are two
    futures.until(40_000.0, placed).await;
    for _ in 0..400 {
        futures.run(100.0).await;
    }
    assert_eq!(futures.writes(), ["place"]);
    assert_eq!(futures.resting().len(), 2);
    assert_eq!(auto_stop_failures(&futures.world).len(), 1);
}

// a bracket made on Coinbase is in every list while it rests, and the engine cannot map it
#[tokio::test(start_paused = true)]
async fn a_traders_bracket_never_freezes_a_us_futures_side() {
    for kind in ["FUTURE", "SPOT"] {
        let beside = || Futures::protected_beside(Some(kind));

        let futures = beside().await;
        assert!(futures.exchange.borrow().brackets_listed > 0, "{kind}");
        assert!(
            futures.world.resident.held().is_empty(),
            "{kind}: its first stop is let go"
        );
        assert!(auto_stop_failures(&futures.world).is_empty(), "{kind}");

        let mut moved = beside().await;
        moved.enters_at(60_500.0);
        moved.until(40_000.0, placed).await;
        moved.until(10_000.0, cancelled).await;
        moved.run(20_000.0).await;
        assert_eq!(moved.writes(), ["place", "cancel"], "{kind}");
        moved.holds_only_the_moved_stop();
        assert!(auto_stop_failures(&moved.world).is_empty(), "{kind}");

        let mut grown = beside().await;
        grown.exchange.borrow_mut().contracts = 15;
        for _ in 0..600 {
            grown.run(100.0).await;
        }
        let covered = |futures: &Futures| -> u32 {
            let sizes = futures.resting().into_iter();
            sizes.map(|(_, size)| size.parse::<u32>().unwrap()).sum()
        };
        assert_eq!(covered(&grown), 15, "{kind}: {:?}", grown.resting());
        // the old stop's move waits for the added one's list, which is no failure to tell of
        assert!(auto_stop_failures(&grown.world).is_empty(), "{kind}");

        let mut closed = beside().await;
        closed.exchange.borrow_mut().contracts = 0;
        for _ in 0..600 {
            closed.run(100.0).await;
        }
        assert_eq!(
            closed.resting(),
            [],
            "{kind}: no stop outlives the position"
        );
        assert!(auto_stop_failures(&closed.world).is_empty(), "{kind}");
    }
}
