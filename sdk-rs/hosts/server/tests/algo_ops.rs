// Rule 5 (Sam, 2026-11-20): display wording only; outcome and no-retry checks stay.
//! Every hosted algo op with the exact payload the web sends (NX call sites named
//! on each test), through the server's algo host, asserting no refusal and the
//! reply and event shapes the web's handlers read. The live e2e cannot exercise
//! algos on a real account, so these are the gate.
/// The algos' schedules on tokio's clock, paused or not.
#[allow(dead_code)]
#[path = "../../../algos/twap/tests/support/mod.rs"]
mod clock;

use safe_cex_engine::book::Book;
use safe_cex_engine::model::{InstrumentClassification, Limits, Market, MinMax, Precision, Ticker};
use safe_cex_engine::{Command, Cx, HttpRequest, Response, SocketId, TimerId, Venue};
use safe_cex_exchange_server::accounts::PlacedSymbols;
use safe_cex_exchange_server::algos::{self, AlgoInput, Reinit};
use safe_cex_exchange_server::audit::Who;
use safe_cex_exchange_server::out::{Delivery, Out};
use safe_cex_native::{Events, Host, HostEvent, ServerConfig, Transport};
use serde_json::{Value, json};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::mpsc;
use tokio::task::LocalSet;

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
        let _ = events.send(HostEvent::WsMessage(socket, "price".into()));
        mpsc::unbounded_channel().0
    }
    fn request(&self, _: HttpRequest, _: Events) {
        panic!("the test venue never requests HTTP")
    }
}

/// A price connection the test drops and brings back.
#[derive(Clone, Default)]
struct PriceLink(Arc<Mutex<Option<(SocketId, Events)>>>);
impl PriceLink {
    fn event(&self, event: impl FnOnce(SocketId) -> HostEvent) {
        let link = self.0.lock().unwrap();
        let (socket, events) = link.as_ref().unwrap();
        events.send(event(*socket)).unwrap();
    }
    fn hears(&self, text: &str) {
        self.event(|socket| HostEvent::WsMessage(socket, text.into()));
    }
}
impl Transport for PriceLink {
    fn connect(
        &self,
        socket: SocketId,
        _: String,
        events: Events,
    ) -> mpsc::UnboundedSender<String> {
        *self.0.lock().unwrap() = Some((socket, events));
        mpsc::unbounded_channel().0
    }
    fn request(&self, _: HttpRequest, _: Events) {
        panic!("the test venue never requests HTTP")
    }
}

/// One BTCUSDT perp, no orders or positions; accepts and records every command.
struct AlgoVenue {
    book: Book,
    commands: Arc<Mutex<Vec<String>>>,
    hold_placements: bool,
}
impl Venue for AlgoVenue {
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
        cx.store
            .set_instrument_classifications(vec![InstrumentClassification {
                market: 0,
                symbol_type: None,
                market_region: None,
                underlying_ticker: None,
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
        cx.store.set_orders(Vec::new());
        cx.store.set_positions(Vec::new());
        cx.connect("test");
    }
    fn on_open(&mut self, _: &mut Cx<'_, ()>, _: SocketId) {}
    fn on_message(&mut self, cx: &mut Cx<'_, ()>, _: SocketId, text: &str) {
        if text == "price" {
            // Bid, ask and last, reported unchanged.
            cx.store.observe_ticker_fields("BTCUSDT", 0b111);
        }
    }
    fn on_close(&mut self, cx: &mut Cx<'_, ()>, _: SocketId, _: u16) {
        cx.connect("test");
    }
    fn on_response(&mut self, _: &mut Cx<'_, ()>, _: (), _: Response<'_>) {}
    fn on_request_failed(&mut self, _: &mut Cx<'_, ()>, _: (), _: &str) {}
    fn on_timer(&mut self, _: &mut Cx<'_, ()>, _: TimerId) {}
    fn on_command(&mut self, cx: &mut Cx<'_, ()>, command: Command) {
        let Some(id) = command.completion_id() else {
            return;
        };
        let result = match &command {
            Command::PlaceOrders { orders, .. } => {
                let ids: Vec<String> = (0..orders.len()).map(|i| format!("o-{i}")).collect();
                serde_json::to_string(&ids).unwrap()
            }
            _ => "null".into(),
        };
        self.commands.lock().unwrap().push(format!("{command:?}"));
        if !(self.hold_placements && matches!(command, Command::PlaceOrders { .. })) {
            cx.done(id, result);
        }
    }
    fn book(&self, _: &str) -> Option<&Book> {
        Some(&self.book)
    }
    fn books(&self) -> Box<dyn Iterator<Item = (&str, &Book)> + '_> {
        Box::new(std::iter::once(("BTCUSDT", &self.book)))
    }
}

/// The account's algo host, fed as the session feeds it, with every envelope it sends.
struct Algos {
    inbox: mpsc::UnboundedSender<AlgoInput>,
    out: mpsc::UnboundedReceiver<String>,
    seen: Vec<Value>,
    pending_events: Vec<Value>,
    commands: Arc<Mutex<Vec<String>>>,
    owner: Arc<safe_cex_exchange_server::twap_owner::Binding>,
    /// Weak, so the host's own end still closes the stream.
    tx: mpsc::WeakUnboundedSender<String>,
    /// The sockets holding the account, oldest first: none while the device is away.
    live: Arc<Mutex<Vec<u64>>>,
    sockets: Sockets,
}

/// Sockets with their own numbered queue, as `http.rs` serves them; any other
/// socket id is a bare test socket. Every frame each one is sent is recorded.
#[derive(Clone, Default)]
struct Sockets {
    outs: Arc<Mutex<std::collections::HashMap<u64, Out>>>,
    sent: Arc<Mutex<Vec<(u64, Value)>>>,
}

/// Socket ids for the sockets a test adds, apart from the bare socket 1.
static NEXT_SOCKET: AtomicU64 = AtomicU64::new(2);

impl Sockets {
    fn send(&self, socket: u64, text: String, tx: &mpsc::UnboundedSender<String>) {
        let out = self.outs.lock().unwrap().get(&socket).cloned();
        match out {
            Some(out) => {
                out.send(text);
            }
            None => {
                self.record(socket, &text);
                let _ = tx.send(text);
            }
        }
    }

    fn record(&self, socket: u64, text: &str) {
        let message: Value = serde_json::from_str(text).unwrap();
        self.sent
            .lock()
            .unwrap()
            .push((socket, message["d"].clone()));
    }

    /// The `chaser:complete` frames socket `socket` was sent.
    fn ends(&self, socket: u64) -> usize {
        self.sent
            .lock()
            .unwrap()
            .iter()
            .filter(|(to, d)| *to == socket && d["op"] == "chaser:complete")
            .count()
    }
}

impl Algos {
    async fn start() -> Self {
        Self::with_held_placements(false).await
    }
    async fn with_held_placements(hold_placements: bool) -> Self {
        Self::with_binding(
            hold_placements,
            Arc::new(safe_cex_exchange_server::twap_owner::Binding::new("u")),
        )
        .await
    }
    async fn with_binding(
        hold_placements: bool,
        owner: Arc<safe_cex_exchange_server::twap_owner::Binding>,
    ) -> Self {
        Self::on(Quiet, hold_placements, owner).await
    }
    async fn on(
        transport: impl Transport + 'static,
        hold_placements: bool,
        owner: Arc<safe_cex_exchange_server::twap_owner::Binding>,
    ) -> Self {
        let commands: Arc<Mutex<Vec<String>>> = Arc::default();
        let engine = safe_cex_engine::test_support::seeded_engine(AlgoVenue {
            book: Book::default(),
            commands: commands.clone(),
            hold_placements,
        });
        let config = ServerConfig {
            flush_every: Duration::from_millis(1),
            io_timeout: Duration::from_millis(100),
            ..ServerConfig::default()
        };
        let (handle, _task) =
            safe_cex_native::spawn_account(Host::new(engine, transport), config).unwrap();
        handle.configure_store_frames("acct", "bybit");
        let mut frames = handle.join(2, true).await.unwrap();
        let (tx, out) = mpsc::unbounded_channel::<String>();
        let frame_tx = tx.clone();
        let tx_for_sockets = tx.downgrade();
        tokio::task::spawn_local(async move {
            let mut rows = json!({"activeChasers":[], "activeTWAPs":[]});
            while let Some(item) = frames.outgoing.recv().await {
                let safe_cex_native::Outgoing::Frame(bytes) = item else {
                    continue;
                };
                let mut changed = false;
                for (kind, payload) in safe_cex_engine::wire::sections(&bytes) {
                    let field = match kind {
                        27 => "activeChasers",
                        28 => "activeTWAPs",
                        _ => continue,
                    };
                    rows[field] = serde_json::to_value(
                        safe_cex_store_frames::decode_section(payload).unwrap(),
                    )
                    .unwrap();
                    changed = true;
                }
                if changed {
                    let _ = frame_tx
                        .send(json!({"t":"msg","d":{"op":"frame","data":rows}}).to_string());
                }
            }
        });
        let (inbox, inbox_rx) = mpsc::unbounded_channel();
        let live = Arc::new(Mutex::new(vec![1]));
        let holders = live.clone();
        let running = Arc::new(algos::Running::default());
        let sockets = Sockets::default();
        let (emitted, broadcast) = (sockets.clone(), sockets.clone());
        let signing = live.clone();
        tokio::task::spawn_local(algos::run(
            handle,
            1,
            Who {
                user: "u".into(),
                account: "acct".into(),
                venue: "bybit".into(),
            },
            // As `Account::notify`: the newest holder signs.
            Box::new({
                let tx = tx.clone();
                move |text| match signing.lock().unwrap().last() {
                    Some(socket) => emitted.send(*socket, text, &tx),
                    None => {
                        let _ = tx.send(text);
                    }
                }
            }),
            Box::new(move |text| {
                let live = holders.lock().unwrap().clone();
                if let Some(text) = text {
                    for socket in &live {
                        broadcast.send(*socket, text.clone(), &tx);
                    }
                }
                safe_cex_exchange_server::algos::Holding {
                    client_writes_auto_stop: !live.is_empty(),
                    maintaining_holds: 0,
                    live,
                    parked: false,
                }
            }),
            None,
            PlacedSymbols::default(),
            Arc::new(AtomicBool::new(true)),
            running.clone(),
            owner.clone(),
            inbox_rx,
        ));
        // The feed's join snapshot loads the market before any op.
        tokio::time::sleep(Duration::from_millis(100)).await;
        Self {
            inbox,
            out,
            seen: Vec::new(),
            pending_events: Vec::new(),
            commands,
            owner,
            live,
            sockets,
            tx: tx_for_sockets,
        }
    }

    /// A new socket with its own numbered queue, published for delivery proof.
    fn socket(&self) -> (u64, Arc<Delivery>) {
        let id = NEXT_SOCKET.fetch_add(1, Ordering::Relaxed);
        let (out, mut rx, _) = Out::channel(64);
        let delivery = rx.delivery().clone();
        self.sockets.outs.lock().unwrap().insert(id, out);
        let (sockets, tx) = (self.sockets.clone(), self.tx.clone());
        tokio::task::spawn_local(async move {
            while let Some(text) = rx.recv().await {
                sockets.record(id, &text);
                if let Some(tx) = tx.upgrade() {
                    let _ = tx.send(text);
                }
            }
        });
        (id, delivery)
    }

    /// `socket` joins as `device`: it holds the account, newest, and signs.
    fn join(&self, socket: u64, device: &str) {
        self.join_as(socket, Some(device.into()));
    }

    /// `socket` joins without an `instanceId`, as the CLI and older clients do.
    fn join_bare(&self, socket: u64) {
        self.join_as(socket, None);
    }

    /// `socket` re-inits the account as `device`, replacing registration `from`
    /// (`None`: it was bare), as an NX reload or a named COSIGNED resume does.
    fn reinit(&self, socket: u64, from: Option<&str>, device: &str) {
        let replaces = Some(Reinit {
            previous: from.map(Arc::from),
        });
        self.send_joined(socket, Some(device.into()), replaces);
    }

    fn join_as(&self, socket: u64, device: Option<Arc<str>>) {
        self.send_joined(socket, device, None);
    }

    fn send_joined(&self, socket: u64, device: Option<Arc<str>>, replaces: Option<Reinit>) {
        {
            let mut live = self.live.lock().unwrap();
            live.retain(|held| *held != socket);
            live.push(socket);
        }
        let out = self.sockets.outs.lock().unwrap().get(&socket).cloned();
        let (outbox, delivery): (safe_cex_remote_signer::Outbox, _) = match out {
            Some(out) => (
                Arc::new({
                    let out = out.clone();
                    move |text| out.send(text)
                }),
                out.delivery(),
            ),
            None => {
                let (sockets, tx) = (self.sockets.clone(), self.tx.clone());
                (
                    Arc::new(move |text: String| {
                        sockets.record(socket, &text);
                        tx.upgrade().is_some_and(|tx| tx.send(text).is_ok())
                    }),
                    Arc::default(),
                )
            }
        };
        self.inbox
            .send(AlgoInput::Joined {
                socket,
                device,
                replaces,
                outbox,
                delivery,
            })
            .unwrap();
    }

    fn leave(&self, socket: u64) {
        self.live.lock().unwrap().retain(|held| *held != socket);
    }

    /// Lets queued frames and replays reach their sockets.
    async fn settle(&mut self) {
        tokio::time::sleep(Duration::from_millis(300)).await;
        while let Ok(text) = self.out.try_recv() {
            self.seen
                .push(serde_json::from_str::<Value>(&text).unwrap()["d"].clone());
        }
    }

    /// A chase started and then stopped by the page; returns its id.
    async fn chase_ended(&mut self, before_end: impl FnOnce(&Self)) -> Value {
        self.op("chaser:start", web_chase(None));
        let store = self
            .next("frame", |data| !active_chasers(data).is_empty())
            .await;
        let id = active_chasers(&store["data"])[0]["id"].clone();
        before_end(self);
        self.op("chaser:terminate", id.clone());
        self.next("frame", |data| active_chasers(data).is_empty())
            .await;
        self.settle().await;
        id
    }

    /// As `session.rs`: the web's `{op, data}` with `data` re-serialized.
    fn op(&self, op: &str, data: Value) {
        self.inbox
            .send(AlgoInput::Op {
                op: op.into(),
                data: data.to_string(),
                origin: "socket:1".into(),
                twap_owner: self.owner.snapshot(),
                signing: None,
                action: None,
            })
            .unwrap();
    }

    /// The `d` of the next envelope with `op` whose data matches, never past a refusal.
    async fn next(&mut self, op: &str, matches: impl Fn(&Value) -> bool) -> Value {
        if op != "frame"
            && let Some(i) = self
                .pending_events
                .iter()
                .position(|d| d["op"] == op && matches(&d["data"]))
        {
            return self.pending_events.remove(i);
        }
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let text = self.out.recv().await.expect("algo host alive");
                let message: Value = serde_json::from_str(&text).unwrap();
                let d = message["d"].clone();
                assert_ne!(d["op"], "error", "refused: {d}");
                self.seen.push(d.clone());
                if d["op"] == op && matches(&d["data"]) {
                    return d;
                }
                if d["op"] != "frame" {
                    self.pending_events.push(d);
                }
            }
        })
        .await
        .unwrap_or_else(|_| panic!("no {op}; saw {:?}", self.seen))
    }
}

/// The client's socket answering the keepalive Ping the server writes next.
fn pong(delivery: &Delivery) {
    delivery.ponged(&delivery.ping());
}

/// The listener's first argument: exchangeAccountController spreads an array
/// `data` and wraps a lone value.
fn first(data: &Value) -> &Value {
    match data {
        Value::Array(items) => items.first().unwrap_or(&Value::Null),
        other => other,
    }
}

/// `chaseOrder.ts`: the order form, hotkeys and ladder chase.
fn web_chase(client_id: Option<&str>) -> Value {
    let mut chase = json!({"symbol":"BTCUSDT","size":0.01,"side":"buy","maxAttempts":1000,
        "reduceOnly":false,"delay":500,"origin":"web"});
    if let Some(id) = client_id {
        chase["clientId"] = id.into();
    }
    chase
}

/// The web `Market` the TWAP forms pass as `activeMarket`.
fn web_market() -> Value {
    json!({"id":"BTCUSDT","symbol":"BTCUSDT","base":"BTC","quote":"USDT","active":true,
        "precision":{"amount":0.001,"price":0.1},
        "limits":{"amount":{"min":0.001,"max":1000},"leverage":{"min":1,"max":100}},
        "isPerpetual":true})
}

/// `createTWAPOrder.ts` from the classic TWAP form (`TWAPOrder.tsx`).
fn web_twap() -> Value {
    json!({"accountName":"acct","activeMarket":web_market(),"size":0.1,"duration":10,
        "ordersCount":10,"side":"buy","chaserDelay":500,"reduceOnly":false,
        "randomnessPercentage":0,"useLimitOrders":false,"useChaserOrders":false,"origin":"web"})
}

fn active_chasers(store: &Value) -> Vec<Value> {
    store["activeChasers"]
        .as_array()
        .cloned()
        .unwrap_or_default()
}

fn active_twaps(store: &Value) -> Vec<Value> {
    store["activeTWAPs"].as_array().cloned().unwrap_or_default()
}

/// The fields ActiveChasers.tsx and useActiveChasersColumns.tsx read (the web adds accountName).
fn assert_chaser_row(row: &Value) {
    for (field, check) in [
        ("id", Value::is_string as fn(&Value) -> bool),
        ("symbol", Value::is_string),
        ("size", Value::is_number),
        ("side", Value::is_string),
        ("maxAttempts", Value::is_number),
        ("reduceOnly", Value::is_boolean),
        ("attempts", Value::is_number),
        ("isStopped", Value::is_boolean),
        ("stopReason", Value::is_string),
        ("currentOrderIds", Value::is_array),
    ] {
        assert!(check(&row[field]), "activeChasers.{field}: {row}");
    }
}

/// The fields ActiveTWAPs.tsx and useTwapColumns.tsx read.
fn assert_twap_row(row: &Value) {
    for (field, check) in [
        ("id", Value::is_string as fn(&Value) -> bool),
        ("accountName", Value::is_string),
        ("symbol", Value::is_string),
        ("side", Value::is_string),
        ("size", Value::is_number),
        ("duration", Value::is_number),
        ("ordersCount", Value::is_number),
        ("ordersExecuted", Value::is_number),
        ("randomnessPercentage", Value::is_number),
        ("reduceOnly", Value::is_boolean),
        ("status", Value::is_string),
        ("origin", Value::is_string),
    ] {
        assert!(check(&row[field]), "activeTWAPs.{field}: {row}");
    }
    for field in ["base", "quote", "symbol"] {
        assert!(
            row["activeMarket"][field].is_string(),
            "activeMarket.{field}: {row}"
        );
    }
}

#[tokio::test]
async fn chaser_start_from_the_order_form_lists_an_active_chaser() {
    LocalSet::new()
        .run_until(async {
            let mut algos = Algos::start().await;
            algos.op("chaser:start", web_chase(None));
            let store = algos
                .next("frame", |data| !active_chasers(data).is_empty())
                .await;
            let row = &active_chasers(&store["data"])[0];
            assert_chaser_row(row);
            assert_eq!(row["origin"], "web");
            assert_eq!(row["symbol"], "BTCUSDT");
        })
        .await;
}

#[tokio::test]
async fn chaser_start_from_cross_trade_has_no_origin_and_still_runs() {
    LocalSet::new()
        .run_until(async {
            let mut algos = Algos::start().await;
            // crossTradePlaceOrder.ts.
            algos.op(
                "chaser:start",
                json!({"symbol":"BTCUSDT","size":0.01,"side":"sell","maxAttempts":1000,
                    "reduceOnly":true,"delay":1000}),
            );
            let store = algos
                .next("frame", |data| !active_chasers(data).is_empty())
                .await;
            assert_chaser_row(&active_chasers(&store["data"])[0]);
        })
        .await;
}

#[tokio::test]
async fn chaser_terminate_by_id_completes_with_the_tp_sl_client_id() {
    LocalSet::new()
        .run_until(async {
            let mut algos = Algos::start().await;
            algos.op("chaser:start", web_chase(Some("track-1")));
            let store = algos
                .next("frame", |data| !active_chasers(data).is_empty())
                .await;
            let id = active_chasers(&store["data"])[0]["id"].clone();
            // ActiveChasers.tsx / useActiveChasersColumns.tsx emit the bare id.
            algos.op("chaser:terminate", id.clone());
            let complete = algos.next("chaser:complete", |_| true).await;
            // The controller spreads `data`: chaseCompletionRegistry reads one ChaserCompleteEvent.
            let event = first(&complete["data"]);
            assert_eq!(event["id"], id);
            assert_eq!(event["clientId"], "track-1");
            for (field, check) in [
                ("symbol", Value::is_string as fn(&Value) -> bool),
                ("side", Value::is_string),
                ("reduceOnly", Value::is_boolean),
                ("size", Value::is_number),
                ("filled", Value::is_number),
                ("stopReason", Value::is_string),
            ] {
                assert!(check(&event[field]), "chaser:complete.{field}: {event}");
            }
            // Native publication is on the account cadence; the completion
            // event can arrive before its stopped-row frame.
            let frame = algos
                .next("frame", |data| {
                    active_chasers(data)
                        .iter()
                        .any(|row| row["isStopped"] == true)
                })
                .await;
            let stopped = active_chasers(&frame["data"])[0].clone();
            assert_eq!(stopped["isStopped"], true);
            assert_eq!(stopped["stopReason"], "User cancelled");
        })
        .await;
}

#[tokio::test]
async fn twap_start_from_the_form_lists_a_twap_and_persists_its_state() {
    LocalSet::new()
        .run_until(async {
            let mut algos = Algos::start().await;
            algos.op("twap:start", web_twap());
            let store = algos
                .next("frame", |data| !active_twaps(data).is_empty())
                .await;
            assert_twap_row(&active_twaps(&store["data"])[0]);
            // exchangeAccountController persists a Record<id, {options, state}> per account.
            let update = algos.next("twap:stateUpdate", |_| true).await;
            // ...and discards an array: it must be the record itself.
            let rows = update["data"].as_object().expect("a record by id").clone();
            let (_, row) = rows.iter().next().expect("one TWAP");
            assert_eq!(row["options"]["accountName"], "acct");
            assert!(row["state"]["status"].is_string(), "{row}");
        })
        .await;
}

#[tokio::test]
async fn twap_pause_resume_stop_and_cleanup_take_the_bare_id() {
    LocalSet::new()
        .run_until(async {
            let mut algos = Algos::start().await;
            algos.op("twap:start", web_twap());
            let store = algos
                .next("frame", |data| !active_twaps(data).is_empty())
                .await;
            let id = active_twaps(&store["data"])[0]["id"].clone();
            // useTwapColumns.tsx: pause, resume, stop, cleanup with instance.id.
            algos.op("twap:pause", id.clone());
            algos
                .next("frame", |data| {
                    active_twaps(data)
                        .first()
                        .is_some_and(|row| row["status"] == "paused")
                })
                .await;
            algos.op("twap:resume", id.clone());
            algos
                .next("frame", |data| {
                    active_twaps(data)
                        .first()
                        .is_some_and(|row| row["status"] == "running")
                })
                .await;
            // ActiveTWAPs.tsx stop, then cleanup removes it.
            algos.op("twap:stop", id.clone());
            algos.op("twap:cleanup", id.clone());
            algos
                .next("frame", |data| active_twaps(data).is_empty())
                .await;
        })
        .await;
}

#[tokio::test]
async fn bound_twap_host_resumes_only_matching_persisted_ownership() {
    LocalSet::new()
        .run_until(async {
            for case in ["same", "foreign", "stale", "untagged"] {
                let mut algos = Algos::start().await;
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_millis() as f64;
                let generation = algos.owner.snapshot().generation;
                let mut row = json!({"id":"saved", "ownerId":"u", "ownerGeneration":generation,
                "options":web_twap(), "state":{
                    "accountName":"acct", "activeMarket":web_market(), "size":0.1,
                    "ordersSizes":[0.01], "side":"buy", "status":"running", "ordersCount":10,
                    "ordersExecuted":9, "nextOrderAt":now + 100.0
                }});
                if case == "foreign" {
                    row["ownerId"] = json!("other-user");
                }
                if case == "stale" {
                    row["ownerGeneration"] = json!(generation + 1);
                }
                if case == "untagged" {
                    row.as_object_mut().unwrap().remove("ownerId");
                    row.as_object_mut().unwrap().remove("ownerGeneration");
                }
                algos.op("twap:state", json!([row]));
                if case == "same" {
                    algos
                        .next("frame", |data| !active_twaps(data).is_empty())
                        .await;
                    tokio::time::sleep(Duration::from_millis(150)).await;
                    assert!(
                        algos
                            .commands
                            .lock()
                            .unwrap()
                            .iter()
                            .any(|command| command.contains("PlaceOrders"))
                    );
                } else {
                    let refusal = tokio::time::timeout(Duration::from_secs(2), async {
                        loop {
                            let message: Value =
                                serde_json::from_str(&algos.out.recv().await.unwrap()).unwrap();
                            if message["d"]["op"] == "error" {
                                break message["d"]["data"].clone();
                            }
                        }
                    })
                    .await
                    .unwrap();
                    assert_eq!(refusal[1]["forceToast"], true, "{case}: {refusal}");
                    assert!(
                        refusal
                            .to_string()
                            .contains("persisted TWAP owner or generation does not match"),
                        "{case}: {refusal}"
                    );
                    tokio::time::sleep(Duration::from_millis(150)).await;
                    assert!(
                        algos.commands.lock().unwrap().is_empty(),
                        "{case} placed a stale slice"
                    );
                }
            }
        })
        .await;
}

#[tokio::test]
async fn a_twap_queued_before_rebind_is_dropped_instead_of_adopted() {
    LocalSet::new()
        .run_until(async {
            for rebind in [false, true] {
                let mut algos = Algos::start().await;
                // No yield between enqueue and rebind: the op carries the old snapshot.
                algos.op("twap:start", web_twap());
                if rebind {
                    algos.owner.rebind_owner("other-user");
                    let refusal = tokio::time::timeout(Duration::from_secs(2), async {
                        loop {
                            let message: Value =
                                serde_json::from_str(&algos.out.recv().await.unwrap()).unwrap();
                            if message["d"]["op"] == "error" {
                                break message["d"]["data"].clone();
                            }
                        }
                    })
                    .await
                    .unwrap();
                    assert_eq!(
                        refusal[0],
                        "The automated-order request stopped because its account connection changed"
                    );
                    assert_eq!(refusal[1]["forceToast"], true);
                    tokio::time::sleep(Duration::from_millis(150)).await;
                    assert!(algos.commands.lock().unwrap().is_empty());
                    // A newly captured op still works under the new generation.
                    algos.op("twap:start", web_twap());
                }
                algos
                    .next("frame", |data| !active_twaps(data).is_empty())
                    .await;
                assert_eq!(algos.commands.lock().unwrap().len(), 1);
            }
        })
        .await;
}

#[tokio::test]
async fn a_same_user_resume_keeps_a_running_twap() {
    LocalSet::new()
        .run_until(async {
            let mut algos = Algos::start().await;
            algos.op("twap:start", web_twap());
            // A same-user reconnect/resume inside the 60-second window is not an owner change.
            assert!(!algos.owner.rebind_owner("u"));
            algos
                .next("frame", |data| !active_twaps(data).is_empty())
                .await;
            assert_eq!(algos.commands.lock().unwrap().len(), 1);
            assert!(
                !algos
                    .seen
                    .iter()
                    .any(|event| event.to_string().contains("account connection changed")),
                "a same-user resume cancelled the TWAP"
            );
        })
        .await;
}

#[tokio::test]
async fn twap_state_restores_the_rows_its_own_state_updates_persisted() {
    LocalSet::new()
        .run_until(async {
            let mut first = Algos::start().await;
            first.op("twap:start", web_twap());
            // Once the first slice settled: a row persisted mid-placement is settled on restore.
            let update = first
                .next("twap:stateUpdate", |data| {
                    data.as_object().is_some_and(|rows| {
                        rows.values()
                            .all(|row| row["state"].get("inFlight").is_none())
                    })
                })
                .await;
            let (id, row) = update["data"]
                .as_object()
                .unwrap()
                .iter()
                .next()
                .map(|(id, row)| (id.clone(), row.clone()))
                .unwrap();
            // Persistence retains the original tags; a fresh host for the same binding resumes.
            let mut restored = Algos::with_binding(false, first.owner.clone()).await;
            let mut saved = row.clone();
            saved["id"] = id.clone().into();
            restored.op("twap:state", json!([saved]));
            let store = restored
                .next("frame", |data| !active_twaps(data).is_empty())
                .await;
            let twap = &active_twaps(&store["data"])[0];
            assert_eq!(twap["id"], id);
            assert_twap_row(twap);
        })
        .await;
}

#[tokio::test]
async fn exec_from_the_cli_answers_exec_result_with_its_req_id() {
    LocalSet::new()
        .run_until(async {
            let mut algos = Algos::start().await;
            // runCliLine.ts / cliChainRunner.ts.
            algos.op(
                "exec",
                json!({"account":"acct","symbol":"BTCUSDT","command":"echo hi","reqId":"req-1"}),
            );
            let result = algos
                .next("exec-result", |data| first(data)["reqId"] == "req-1")
                .await;
            // The controller spreads `data`; cliChainRunner reads reqId, handled, success.
            let result = first(&result["data"]);
            assert_eq!(result["handled"], true, "{result}");
            assert_eq!(result["success"], true, "{result}");
        })
        .await;
}

#[tokio::test]
async fn an_exec_sleep_cannot_start_a_twap_after_its_binding_is_retired() {
    LocalSet::new()
        .run_until(async {
            for rebind in [false, true] {
                let mut algos = Algos::start().await;
                algos.op(
                    "exec",
                    json!({"symbol":"BTCUSDT", "reqId":"deferred-twap",
                    "command":"echo checkpoint; sleep 100ms; twap buy $1000 into 2 over 1"}),
                );
                algos
                    .next("exec-log", |data| first(data)["message"] == "checkpoint")
                    .await;
                if rebind {
                    algos.owner.rebind_owner("other-user");
                }
                let result = algos
                    .next("exec-result", |data| {
                        first(data)["reqId"] == "deferred-twap"
                    })
                    .await;
                let result = first(&result["data"]);
                assert_eq!(result["success"], !rebind, "{result}");
                if rebind {
                    assert!(result["error"].as_str().unwrap().contains(
                        "The TWAP couldn’t start because the account connection changed"
                    ));
                    assert!(algos.commands.lock().unwrap().is_empty());
                } else {
                    assert!(algos.seen.iter().any(|event| {
                        event["op"] == "twap:stateUpdate"
                            && event["data"]
                                .as_object()
                                .is_some_and(|rows| !rows.is_empty())
                    }));
                    tokio::time::timeout(Duration::from_secs(2), async {
                        while algos.commands.lock().unwrap().is_empty() {
                            tokio::task::yield_now().await;
                        }
                    })
                    .await
                    .unwrap();
                    assert_eq!(algos.commands.lock().unwrap().len(), 1);
                }
            }
        })
        .await;
}

#[tokio::test]
async fn exec_from_a_macro_without_req_id_logs() {
    LocalSet::new()
        .run_until(async {
            let mut algos = Algos::start().await;
            // MacroPanel.tsx: no reqId; the terminal shows exec-log lines.
            algos.op(
                "exec",
                json!({"account":"acct","symbol":"BTCUSDT","command":"echo macro"}),
            );
            let log = algos.next("exec-log", |_| true).await;
            assert!(first(&log["data"])["message"].is_string(), "{log}");
        })
        .await;
}

#[tokio::test]
async fn twap_state_restores_a_row_the_ts_worker_persisted() {
    LocalSet::new()
        .run_until(async {
            let mut algos = Algos::start().await;
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_millis() as f64;
            // TwapState.ts / TwapOptions.ts as a pre-cutover tab's sessionStorage holds them;
            // TwapInstance.ts shifts one size off ordersSizes per executed slice.
            let options = web_twap();
            let state = json!({"accountName":"acct","activeMarket":web_market(),"size":0.1,
                "ordersSizes":[0.01,0.01,0.01,0.01,0.01,0.01,0.01],
                "side":"buy","status":"running","ordersCount":10,"ordersExecuted":3,
                "nextOrderAt":now + 60_000.0,"origin":"web","createdAt":now - 180_000.0,
                "startedAt":now - 180_000.0});
            algos.op(
                "twap:state",
                json!([{"id":"ts-twap-1","ownerId":"u","ownerGeneration":algos.owner.snapshot().generation,"options":options,"state":state}]),
            );
            let store = algos
                .next("frame", |data| !active_twaps(data).is_empty())
                .await;
            let twap = &active_twaps(&store["data"])[0];
            assert_eq!(twap["id"], "ts-twap-1");
            assert_eq!(twap["ordersExecuted"].as_f64(), Some(3.0));
            assert_twap_row(twap);
        })
        .await;
}

#[tokio::test]
async fn a_joining_socket_sees_the_running_chases_again() {
    // A resume (or another tab) gets the algo rows even though they did not change.
    LocalSet::new()
        .run_until(async {
            let mut algos = Algos::start().await;
            algos.op("chaser:start", web_chase(None));
            algos
                .next("frame", |data| !active_chasers(data).is_empty())
                .await;
            algos.join(1, "web");
            let store = algos
                .next("frame", |data| !active_chasers(data).is_empty())
                .await;
            assert_eq!(active_chasers(&store["data"]).len(), 1);
        })
        .await;
}

/// A drain reads the cancel's answer: it ends at once and reports the chase,
/// not after its whole deadline with its cancels called unsettled.
#[tokio::test]
async fn a_dispose_settles_a_running_chase_well_inside_its_deadline() {
    LocalSet::new()
        .run_until(async {
            let mut algos = Algos::start().await;
            algos.op("chaser:start", web_chase(None));
            algos
                .next("frame", |data| !active_chasers(data).is_empty())
                .await;
            algos
                .inbox
                .send(AlgoInput::Dispose {
                    reason: "the server is restarting".into(),
                    server_stopped: None,
                    signer_failed: false,
                    stopped: None,
                })
                .unwrap();
            // The stop itself is told as an error; a settled one adds no "may rest".
            tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    let text = algos.out.recv().await.expect("algo host alive");
                    assert!(
                        !text.contains("may rest") && !text.contains("may still"),
                        "{text}"
                    );
                    let message: Value = serde_json::from_str(&text).unwrap();
                    if message["d"]["op"] == "chaser:complete" {
                        return;
                    }
                }
            })
            .await
            .expect("the drain reported its chase inside its deadline");
        })
        .await;
}

#[tokio::test]
async fn disposing_for_no_browser_stops_the_chases_and_says_why() {
    LocalSet::new()
        .run_until(async {
            let mut algos = Algos::start().await;
            algos.op("chaser:start", web_chase(None));
            algos
                .next("frame", |data| !active_chasers(data).is_empty())
                .await;
            algos
                .inbox
                .send(AlgoInput::Dispose {
                    reason: "no browser for 60s".into(),
                    server_stopped: None,
                    signer_failed: false,
                    stopped: None,
                })
                .unwrap();
            let mut ops = Vec::new();
            let _ = tokio::time::timeout(Duration::from_secs(5), async {
                while let Some(text) = algos.out.recv().await {
                    let message: Value = serde_json::from_str(&text).unwrap();
                    ops.push(message["d"].clone());
                }
            })
            .await;
            assert!(
                ops.iter().any(|d| d["op"] == "error"
                    && d["data"][0] == "Chase on BTCUSDT stopped: no browser for 60s."),
                "{ops:?}"
            );
            assert!(
                ops.iter().any(|d| d["op"] == "warning"
                    && d["data"]
                        .as_str()
                        .is_some_and(|text| text.contains("was stopped"))),
                "the chase reports its stop: {ops:?}"
            );
        })
        .await;
}

/// The live run: the chase ended (filled) while no browser held the account, then
/// the account was disposed. Its end is kept for the next init, marked replayed.
#[tokio::test]
async fn a_chase_that_ended_with_no_browser_is_kept_past_the_dispose() {
    LocalSet::new()
        .run_until(async {
            let mut algos = Algos::start().await;
            algos.op("chaser:start", web_chase(None));
            let store = algos
                .next("frame", |data| !active_chasers(data).is_empty())
                .await;
            let id = active_chasers(&store["data"])[0]["id"].clone();
            algos.op("chaser:terminate", id.clone());
            algos.next("chaser:complete", |_| true).await;
            let (kept, notice) = tokio::sync::oneshot::channel();
            let kept = Mutex::new(Some(kept));
            algos
                .inbox
                .send(AlgoInput::Dispose {
                    reason: "no browser for 60s".into(),
                    server_stopped: None,
                    signer_failed: false,
                    stopped: Some(Box::new(move |notice| {
                        if let Some(kept) = kept.lock().unwrap().take() {
                            let _ = kept.send(notice);
                        }
                    })),
                })
                .unwrap();
            let kept = tokio::time::timeout(Duration::from_secs(5), notice)
                .await
                .unwrap()
                .unwrap();
            let [end] = kept.ends.as_slice() else {
                panic!("one kept chase end: {kept:?}");
            };
            let end: Value = serde_json::from_str(end).unwrap();
            assert_eq!(end["d"]["op"], "chaser:complete");
            let event = first(&end["d"]["data"]);
            assert_eq!(event["id"], id);
            assert_eq!(event["replayed"], true);
        })
        .await;
}

/// Mobile is DELEGATED, whose algo host has no signing link. The chase ended while
/// the phone was suspended, holding no socket; the woken app's socket must hear it.
#[tokio::test]
async fn a_chase_that_ended_while_the_device_was_away_is_replayed_to_its_next_socket() {
    LocalSet::new()
        .run_until(async {
            let mut algos = Algos::start().await;
            let (asleep, _) = algos.socket();
            algos.join(asleep, "phone");
            let id = algos
                .chase_ended(|algos| {
                    algos.leave(1);
                    algos.leave(asleep);
                })
                .await;
            assert_eq!(algos.sockets.ends(asleep), 0, "no socket held the account");
            let (woken, _) = algos.socket();
            algos.join(woken, "phone");
            let end = algos.next("chaser:complete", |_| true).await;
            let event = first(&end["data"]);
            assert_eq!(event["id"], id);
            assert_eq!(event["replayed"], true);
            // That socket died before its client answered a Ping: the next is owed it too.
            algos.leave(woken);
            let (again, delivery) = algos.socket();
            algos.join(again, "phone");
            algos.settle().await;
            assert_eq!(algos.sockets.ends(again), 1);
            // Its Pong proves it arrived: the phone's later sockets are told nothing.
            pong(&delivery);
            algos.leave(again);
            let (later, _) = algos.socket();
            algos.join(later, "phone");
            algos.settle().await;
            assert_eq!(algos.sockets.ends(later), 0, "{:?}", algos.sockets.sent);
        })
        .await;
}

/// A desktop tab heard the chase end live; the phone, asleep past its resume
/// grace, held no socket. The tab's proof must not cost the phone its replay.
#[tokio::test]
async fn a_tab_hearing_a_chase_end_leaves_it_owed_to_the_sleeping_phone() {
    LocalSet::new()
        .run_until(async {
            let mut algos = Algos::start().await;
            algos.leave(1);
            let (tab, tab_delivery) = algos.socket();
            algos.join(tab, "tab");
            let (asleep, _) = algos.socket();
            algos.join(asleep, "phone");
            algos.chase_ended(|algos| algos.leave(asleep)).await;
            assert_eq!(algos.sockets.ends(tab), 1, "the tab heard it live");
            pong(&tab_delivery);
            let (woken, _) = algos.socket();
            algos.join(woken, "phone");
            algos.settle().await;
            assert_eq!(algos.sockets.ends(woken), 1, "{:?}", algos.sockets.sent);
            assert_eq!(algos.sockets.ends(tab), 1, "the tab is not told again");
        })
        .await;
}

/// A flapping tab's reconnects must not push the sleeping phone out of what the
/// account remembers, nor may the phone's own join age it out while it still holds.
#[tokio::test]
async fn a_tabs_reconnects_do_not_forget_the_sleeping_phone() {
    LocalSet::new()
        .run_until(async {
            let mut algos = Algos::start().await;
            algos.leave(1);
            let (phone, _) = algos.socket();
            algos.join(phone, "phone");
            let mut tab = None;
            for _ in 0..16 {
                if let Some((old, _)) = tab {
                    algos.leave(old);
                }
                let socket = algos.socket();
                algos.join(socket.0, "tab");
                tab = Some(socket);
            }
            let (tab, tab_delivery) = tab.unwrap();
            algos.chase_ended(|algos| algos.leave(phone)).await;
            assert_eq!(algos.sockets.ends(tab), 1, "the tab heard it live");
            pong(&tab_delivery);
            let (woken, _) = algos.socket();
            algos.join(woken, "phone");
            algos.settle().await;
            assert_eq!(algos.sockets.ends(woken), 1, "{:?}", algos.sockets.sent);
        })
        .await;
}

/// NX mints an `instanceId` per worker, so each reload is a new device. The 64th
/// evicts the phone from `Devices`, but the reloads that never proved the end stay
/// owed it and keep it for the phone: a device's debt outlives its record.
#[tokio::test]
async fn sixty_four_reloads_while_the_phone_sleeps_keep_it_owed() {
    LocalSet::new()
        .run_until(async {
            let mut algos = Algos::start().await;
            algos.leave(1);
            let (phone, _) = algos.socket();
            algos.join(phone, "phone");
            algos.leave(phone);
            let mut tab = None;
            for reload in 0..64 {
                if let Some((old, _)) = tab {
                    algos.leave(old);
                }
                let socket = algos.socket();
                algos.join(socket.0, &format!("tab-worker-{reload}"));
                tab = Some(socket);
            }
            let (tab, tab_delivery) = tab.unwrap();
            algos.chase_ended(|_| {}).await;
            assert_eq!(algos.sockets.ends(tab), 1, "the tab heard it live");
            pong(&tab_delivery);
            let (woken, _) = algos.socket();
            algos.join(woken, "phone");
            algos.settle().await;
            assert_eq!(algos.sockets.ends(woken), 1, "{:?}", algos.sockets.sent);
        })
        .await;
}

/// A client without an `instanceId` reconnecting 64 times in 30 min (one every
/// ~28 s) must not fill `KNOWN_DEVICES` with records that can never be owed again
/// and evict the sleeping phone; once that client proves, nothing would keep the end.
#[tokio::test]
async fn a_bare_clients_reconnects_do_not_forget_the_sleeping_phone() {
    LocalSet::new()
        .run_until(async {
            let mut algos = Algos::start().await;
            algos.leave(1);
            let (phone, _) = algos.socket();
            algos.join(phone, "phone");
            algos.leave(phone);
            let mut bare = None;
            for _ in 0..64 {
                if let Some((old, _)) = bare {
                    algos.leave(old);
                }
                let socket = algos.socket();
                algos.join_bare(socket.0);
                bare = Some(socket);
            }
            let (bare, bare_delivery) = bare.unwrap();
            algos.chase_ended(|_| {}).await;
            assert_eq!(algos.sockets.ends(bare), 1, "the bare client heard it live");
            pong(&bare_delivery);
            let (woken, _) = algos.socket();
            algos.join(woken, "phone");
            algos.settle().await;
            assert_eq!(algos.sockets.ends(woken), 1, "{:?}", algos.sockets.sent);
        })
        .await;
}

/// A bare client heard the end live and died before its Pong. A tab that proved it
/// rejoins first: the bare client's debt must survive for its next socket.
#[tokio::test]
async fn a_bare_clients_debt_survives_a_proved_tab_rejoining_first() {
    LocalSet::new()
        .run_until(async {
            let mut algos = Algos::start().await;
            algos.leave(1);
            let (tab, tab_delivery) = algos.socket();
            algos.join(tab, "tab");
            let (bare, _) = algos.socket();
            algos.join_bare(bare);
            algos.chase_ended(|_| {}).await;
            assert_eq!(algos.sockets.ends(bare), 1, "the bare client heard it live");
            pong(&tab_delivery);
            algos.leave(bare);
            algos.leave(tab);
            let (tab_again, _) = algos.socket();
            algos.join(tab_again, "tab");
            algos.settle().await;
            assert_eq!(algos.sockets.ends(tab_again), 0, "the tab proved it");
            let (bare_again, _) = algos.socket();
            algos.join_bare(bare_again);
            algos.settle().await;
            assert_eq!(
                algos.sockets.ends(bare_again),
                1,
                "{:?}",
                algos.sockets.sent
            );
        })
        .await;
}

/// a bare client heard the end live and died before its
/// Pong while the phone slept. The phone wakes first and proves its own replay:
/// that proof must not also settle the bare client's debt.
#[tokio::test]
async fn a_bare_clients_debt_survives_the_sleeping_phone_waking_first() {
    LocalSet::new()
        .run_until(async {
            let mut algos = Algos::start().await;
            algos.leave(1);
            let (phone, _) = algos.socket();
            algos.join(phone, "phone");
            algos.leave(phone);
            let (bare, _) = algos.socket();
            algos.join_bare(bare);
            algos.chase_ended(|_| {}).await;
            assert_eq!(algos.sockets.ends(bare), 1, "the bare client heard it live");
            algos.leave(bare);
            let (woken, woken_delivery) = algos.socket();
            algos.join(woken, "phone");
            algos.settle().await;
            assert_eq!(algos.sockets.ends(woken), 1, "the phone is replayed it");
            pong(&woken_delivery);
            let (bare_again, _) = algos.socket();
            algos.join_bare(bare_again);
            algos.settle().await;
            assert_eq!(
                algos.sockets.ends(bare_again),
                1,
                "{:?}",
                algos.sockets.sent
            );
        })
        .await;
}

/// two bare clients heard the end live and both died
/// before their Pongs. The first to come back proving it must leave the other owed.
#[tokio::test]
async fn two_gone_bare_clients_are_each_owed_their_end() {
    LocalSet::new()
        .run_until(async {
            let mut algos = Algos::start().await;
            algos.leave(1);
            let (first_bare, _) = algos.socket();
            algos.join_bare(first_bare);
            let (second_bare, _) = algos.socket();
            algos.join_bare(second_bare);
            algos.chase_ended(|_| {}).await;
            assert_eq!(algos.sockets.ends(first_bare), 1);
            assert_eq!(algos.sockets.ends(second_bare), 1);
            algos.leave(first_bare);
            algos.leave(second_bare);
            let (first_again, first_delivery) = algos.socket();
            algos.join_bare(first_again);
            algos.settle().await;
            assert_eq!(algos.sockets.ends(first_again), 1);
            pong(&first_delivery);
            let (second_again, _) = algos.socket();
            algos.join_bare(second_again);
            algos.settle().await;
            assert_eq!(
                algos.sockets.ends(second_again),
                1,
                "{:?}",
                algos.sockets.sent
            );
        })
        .await;
}

/// the bare client's debt was kept for anyone after a
/// proved tab rejoined; the bare socket next sent it dies before its Pong. Its
/// debt must carry on to the following socket.
#[tokio::test]
async fn a_handed_debt_survives_its_joiner_dying_before_its_pong() {
    LocalSet::new()
        .run_until(async {
            let mut algos = Algos::start().await;
            algos.leave(1);
            let (tab, tab_delivery) = algos.socket();
            algos.join(tab, "tab");
            let (bare, _) = algos.socket();
            algos.join_bare(bare);
            algos.chase_ended(|_| {}).await;
            pong(&tab_delivery);
            algos.leave(bare);
            algos.leave(tab);
            let (tab_again, _) = algos.socket();
            algos.join(tab_again, "tab");
            algos.settle().await;
            assert_eq!(algos.sockets.ends(tab_again), 0, "the tab proved it");
            let (dies, _) = algos.socket();
            algos.join_bare(dies);
            algos.settle().await;
            assert_eq!(algos.sockets.ends(dies), 1);
            algos.leave(dies);
            let (tab_third, _) = algos.socket();
            algos.join(tab_third, "tab");
            algos.settle().await;
            assert_eq!(algos.sockets.ends(tab_third), 0, "the tab proved it");
            let (bare_last, _) = algos.socket();
            algos.join_bare(bare_last);
            algos.settle().await;
            assert_eq!(algos.sockets.ends(bare_last), 1, "{:?}", algos.sockets.sent);
        })
        .await;
}

/// A gone bare client's debt cannot be paid by any one bare join, since bare
/// clients cannot be told apart: a later device is replayed it too, a duplicate.
#[tokio::test]
async fn a_gone_bare_clients_debt_still_reaches_later_devices_as_a_duplicate() {
    LocalSet::new()
        .run_until(async {
            let mut algos = Algos::start().await;
            algos.leave(1);
            let (tab, tab_delivery) = algos.socket();
            algos.join(tab, "tab");
            let (bare, _) = algos.socket();
            algos.join_bare(bare);
            algos.chase_ended(|_| {}).await;
            pong(&tab_delivery);
            algos.leave(bare);
            algos.leave(tab);
            let (tab_again, _) = algos.socket();
            algos.join(tab_again, "tab");
            let (bare_again, bare_delivery) = algos.socket();
            algos.join_bare(bare_again);
            algos.settle().await;
            assert_eq!(algos.sockets.ends(bare_again), 1);
            pong(&bare_delivery);
            let (fresh, _) = algos.socket();
            algos.join(fresh, "fresh-tab");
            algos.settle().await;
            assert_eq!(algos.sockets.ends(fresh), 1, "{:?}", algos.sockets.sent);
        })
        .await;
}

/// A bare client heard the end live and died before its Pong; the proved tab
/// stays. A fresh tab (a new `instanceId`, so never that bare client) is
/// replayed it and proves it: the bare client returning must still be owed it.
#[tokio::test]
async fn a_bare_clients_debt_is_not_taken_by_a_fresh_named_tab() {
    LocalSet::new()
        .run_until(async {
            let mut algos = Algos::start().await;
            algos.leave(1);
            let (tab, tab_delivery) = algos.socket();
            algos.join(tab, "tab");
            let (bare, _) = algos.socket();
            algos.join_bare(bare);
            algos.chase_ended(|_| {}).await;
            assert_eq!(algos.sockets.ends(bare), 1, "the bare client heard it live");
            pong(&tab_delivery);
            algos.leave(bare);
            let (fresh, fresh_delivery) = algos.socket();
            algos.join(fresh, "fresh-tab");
            algos.settle().await;
            assert_eq!(algos.sockets.ends(fresh), 1, "the fresh tab is replayed it");
            pong(&fresh_delivery);
            let (bare_again, _) = algos.socket();
            algos.join_bare(bare_again);
            algos.settle().await;
            assert_eq!(
                algos.sockets.ends(bare_again),
                1,
                "{:?}",
                algos.sockets.sent
            );
        })
        .await;
}

/// the only device, a bare client, held the account and
/// dropped before the chase ended, so nobody held it. A fresh named tab (a new
/// `instanceId`, never that bare client) is replayed it and proves it: the bare
/// client reconnecting must still hear how its chase ended, as at hole (1).
#[tokio::test]
async fn review_b_an_unheld_debt_is_not_taken_from_a_gone_bare_client_by_a_fresh_tab() {
    LocalSet::new()
        .run_until(async {
            let mut algos = Algos::start().await;
            algos.leave(1);
            let (bare, _) = algos.socket();
            algos.join_bare(bare);
            algos.chase_ended(|algos| algos.leave(bare)).await;
            assert_eq!(algos.sockets.ends(bare), 0, "no socket held the account");
            let (fresh, fresh_delivery) = algos.socket();
            algos.join(fresh, "fresh-tab");
            algos.settle().await;
            assert_eq!(algos.sockets.ends(fresh), 1, "the fresh tab is replayed it");
            pong(&fresh_delivery);
            let (bare_again, _) = algos.socket();
            algos.join_bare(bare_again);
            algos.settle().await;
            assert_eq!(
                algos.sockets.ends(bare_again),
                1,
                "{:?}",
                algos.sockets.sent
            );
        })
        .await;
}

/// two bare clients heard the end live and died before
/// their Pongs while the proved tab stays. A fresh named tab proves its replay:
/// that pays neither bare debt, so each bare client is told it, and so is a third.
#[tokio::test]
async fn review_b_two_gone_bare_clients_and_a_fresh_named_tab() {
    LocalSet::new()
        .run_until(async {
            let mut algos = Algos::start().await;
            algos.leave(1);
            let (tab, tab_delivery) = algos.socket();
            algos.join(tab, "tab");
            let (first_bare, _) = algos.socket();
            algos.join_bare(first_bare);
            let (second_bare, _) = algos.socket();
            algos.join_bare(second_bare);
            algos.chase_ended(|_| {}).await;
            pong(&tab_delivery);
            algos.leave(first_bare);
            algos.leave(second_bare);
            let (fresh, fresh_delivery) = algos.socket();
            algos.join(fresh, "fresh-tab");
            algos.settle().await;
            assert_eq!(algos.sockets.ends(fresh), 1, "the fresh tab is replayed it");
            pong(&fresh_delivery);
            let (first_again, first_delivery) = algos.socket();
            algos.join_bare(first_again);
            algos.settle().await;
            assert_eq!(
                algos.sockets.ends(first_again),
                1,
                "{:?}",
                algos.sockets.sent
            );
            pong(&first_delivery);
            let (second_again, second_delivery) = algos.socket();
            algos.join_bare(second_again);
            algos.settle().await;
            assert_eq!(
                algos.sockets.ends(second_again),
                1,
                "{:?}",
                algos.sockets.sent
            );
            pong(&second_delivery);
            let (third, _) = algos.socket();
            algos.join_bare(third);
            algos.settle().await;
            assert_eq!(
                algos.sockets.ends(third),
                1,
                "bare debts hold the entry: a duplicate"
            );
        })
        .await;
}

/// The only holder, a bare client, left before the end: returning, it is told it,
/// and the entry stays to its expiry, so a later fresh tab gets a duplicate.
#[tokio::test]
async fn review_b_an_unheld_debt_reaches_a_returning_bare_client() {
    LocalSet::new()
        .run_until(async {
            let mut algos = Algos::start().await;
            algos.leave(1);
            let (bare, _) = algos.socket();
            algos.join_bare(bare);
            algos.chase_ended(|algos| algos.leave(bare)).await;
            let (bare_again, delivery) = algos.socket();
            algos.join_bare(bare_again);
            algos.settle().await;
            assert_eq!(algos.sockets.ends(bare_again), 1);
            pong(&delivery);
            let (fresh, _) = algos.socket();
            algos.join(fresh, "fresh-tab");
            algos.settle().await;
            assert_eq!(algos.sockets.ends(fresh), 1, "a bare debt holds the entry");
        })
        .await;
}

/// bare clients X and Y hold; X drops before the chase ends,
/// so its departure is a bare debt. Y hears the end live and proves it, then
/// reconnects (a new bare socket, indistinguishable from X): Y must not take X's debt.
#[tokio::test]
async fn review_b_a_proved_bare_clients_reconnect_does_not_take_a_gone_bare_clients_debt() {
    LocalSet::new()
        .run_until(async {
            let mut algos = Algos::start().await;
            algos.leave(1);
            let (gone, _) = algos.socket();
            algos.join_bare(gone);
            let (stays, stays_delivery) = algos.socket();
            algos.join_bare(stays);
            algos.chase_ended(|algos| algos.leave(gone)).await;
            assert_eq!(algos.sockets.ends(gone), 0, "it left before the end");
            assert_eq!(algos.sockets.ends(stays), 1, "it heard it live");
            pong(&stays_delivery);
            algos.leave(stays);
            let (reconnected, reconnected_delivery) = algos.socket();
            algos.join_bare(reconnected);
            algos.settle().await;
            pong(&reconnected_delivery);
            let (returned, _) = algos.socket();
            algos.join_bare(returned);
            algos.settle().await;
            assert_eq!(algos.sockets.ends(returned), 1, "{:?}", algos.sockets.sent);
        })
        .await;
}

/// 65 bare clients drop before the end, past the 64
/// departures an account remembers. Each that returns and proves pays one debt:
/// the 65th must still hear how its chase ended.
#[tokio::test]
async fn review_b_the_sixty_fifth_gone_bare_client_is_owed_its_end() {
    LocalSet::new()
        .run_until(async {
            let mut algos = Algos::start().await;
            algos.leave(1);
            let mut gone = Vec::new();
            for _ in 0..65 {
                let (bare, _) = algos.socket();
                algos.join_bare(bare);
                gone.push(bare);
            }
            algos
                .chase_ended(|algos| gone.iter().for_each(|bare| algos.leave(*bare)))
                .await;
            for client in 0..65 {
                let (returned, delivery) = algos.socket();
                algos.join_bare(returned);
                algos.settle().await;
                assert_eq!(algos.sockets.ends(returned), 1, "client {client}");
                pong(&delivery);
                algos.leave(returned);
            }
        })
        .await;
}

/// one bare client flapped twice before the end, so
/// two departures are recorded. Every bare joiner within the TTL is told it: bare
/// clients cannot be told apart, so a duplicate is the price of never losing one.
#[tokio::test]
async fn review_b_a_flapping_bare_clients_duplicate_is_bounded_by_its_departures() {
    LocalSet::new()
        .run_until(async {
            let mut algos = Algos::start().await;
            algos.leave(1);
            let (first, _) = algos.socket();
            algos.join_bare(first);
            algos.settle().await;
            algos.leave(first);
            let (second, _) = algos.socket();
            algos.join_bare(second);
            algos.chase_ended(|algos| algos.leave(second)).await;
            let mut told = Vec::new();
            for _ in 0..3 {
                let (returned, delivery) = algos.socket();
                algos.join_bare(returned);
                algos.settle().await;
                told.push(algos.sockets.ends(returned));
                pong(&delivery);
                algos.leave(returned);
            }
            assert_eq!(told, [1, 1, 1], "{:?}", algos.sockets.sent);
        })
        .await;
}

/// a named tab leaving is not a bare departure.
/// With nobody holding at the end, a fresh tab takes the unheld debt, and once
/// the tab that left proves its own, a bare joiner is told nothing.
#[tokio::test]
async fn review_b_a_named_tabs_leave_is_not_a_bare_departure() {
    LocalSet::new()
        .run_until(async {
            let mut algos = Algos::start().await;
            algos.leave(1);
            let (tab, _) = algos.socket();
            algos.join(tab, "tab");
            algos.chase_ended(|algos| algos.leave(tab)).await;
            let (fresh, fresh_delivery) = algos.socket();
            algos.join(fresh, "fresh-tab");
            algos.settle().await;
            assert_eq!(algos.sockets.ends(fresh), 1);
            pong(&fresh_delivery);
            let (tab_again, tab_delivery) = algos.socket();
            algos.join(tab_again, "tab");
            algos.settle().await;
            assert_eq!(algos.sockets.ends(tab_again), 1);
            pong(&tab_delivery);
            let (bare, _) = algos.socket();
            algos.join_bare(bare);
            algos.settle().await;
            assert_eq!(algos.sockets.ends(bare), 0, "{:?}", algos.sockets.sent);
        })
        .await;
}

/// A bare client's record is pushed out by 64 named tabs while it holds; it
/// leaves, the end comes, every tab proves it: the bare client must still hear it.
/// Both the eviction's departure and the hold while an unrecorded socket holds
/// keep it; `review_b_a_bare_socket_evicted_while_holding_still_departs` pins the
/// departure alone.
#[tokio::test]
async fn review_a_probe_an_evicted_bare_record_still_counts_its_departure() {
    LocalSet::new()
        .run_until(async {
            let mut algos = Algos::start().await;
            let (bare, _) = algos.socket();
            algos.join_bare(bare);
            let mut tabs = Vec::new();
            for tab in 0..64 {
                let (socket, delivery) = algos.socket();
                algos.join(socket, &format!("tab-{tab}"));
                tabs.push(delivery);
            }
            algos.settle().await;
            algos.leave(1);
            algos.leave(bare);
            algos.chase_ended(|_| {}).await;
            for delivery in &tabs {
                pong(delivery);
            }
            let (bare_again, _) = algos.socket();
            algos.join_bare(bare_again);
            algos.settle().await;
            assert_eq!(algos.sockets.ends(bare_again), 1);
        })
        .await;
}

/// A bare rejoin is no evidence the bare client that left came back: bare A
/// leaves, bare B joins and proves the end, and A returning still hears it.
#[tokio::test]
async fn a_bare_rejoin_does_not_consume_another_bare_clients_departure() {
    LocalSet::new()
        .run_until(async {
            let mut algos = Algos::start().await;
            algos.leave(1);
            let (first, _) = algos.socket();
            algos.join_bare(first);
            algos.settle().await;
            algos.leave(first);
            // Another join marks who holds, so A's departure is on record before B joins.
            let (tab, tab_delivery) = algos.socket();
            algos.join(tab, "tab");
            algos.settle().await;
            let (second, second_delivery) = algos.socket();
            algos.join_bare(second);
            algos.chase_ended(|_| {}).await;
            assert_eq!(algos.sockets.ends(second), 1, "it heard it live");
            pong(&second_delivery);
            pong(&tab_delivery);
            let (first_again, _) = algos.socket();
            algos.join_bare(first_again);
            algos.settle().await;
            assert_eq!(
                algos.sockets.ends(first_again),
                1,
                "{:?}",
                algos.sockets.sent
            );
        })
        .await;
}

/// Review B @ed54d3ec probe (loss): an end the tab heard live as tab1 just before an
/// NX reload re-inits its socket as tab2 still reaches tab2 and the sleeping phone.
#[tokio::test]
async fn review_b_an_end_heard_just_before_a_reload_still_reaches_tab2_and_the_phone() {
    LocalSet::new()
        .run_until(async {
            let mut algos = Algos::start().await;
            algos.leave(1);
            let (phone, _) = algos.socket();
            algos.join(phone, "phone");
            algos.leave(phone);
            let (shared, shared_delivery) = algos.socket();
            algos.join(shared, "tab1");
            algos.chase_ended(|_| {}).await;
            assert_eq!(algos.sockets.ends(shared), 1, "heard live as tab1");
            algos.reinit(shared, Some("tab1"), "tab2"); // the reload, before any Pong
            algos.settle().await;
            assert_eq!(
                algos.sockets.ends(shared),
                2,
                "replayed to tab2 on the same socket"
            );
            pong(&shared_delivery);
            let (woken, _) = algos.socket();
            algos.join(woken, "phone");
            algos.settle().await;
            assert_eq!(algos.sockets.ends(woken), 1, "{:?}", algos.sockets.sent);
        })
        .await;
}

/// Review B @ed54d3ec probe (loss): after a reload moves the socket to tab2, tab2's
/// Pong never settles the sleeping phone's debt.
#[tokio::test]
async fn review_b_after_a_reload_tab2s_proof_leaves_the_phone_owed() {
    LocalSet::new()
        .run_until(async {
            let mut algos = Algos::start().await;
            algos.leave(1);
            let (phone, _) = algos.socket();
            algos.join(phone, "phone");
            algos.leave(phone);
            let (shared, shared_delivery) = algos.socket();
            algos.join(shared, "tab1");
            algos.reinit(shared, Some("tab1"), "tab2");
            algos.chase_ended(|_| {}).await;
            assert_eq!(algos.sockets.ends(shared), 1);
            pong(&shared_delivery);
            let (woken, _) = algos.socket();
            algos.join(woken, "phone");
            algos.settle().await;
            assert_eq!(algos.sockets.ends(woken), 1, "{:?}", algos.sockets.sent);
        })
        .await;
}

/// Review B @ed54d3ec probe (COSIGNED resume): the resumed socket joins bare, then
/// its identical re-init names the phone. Its Pong proves the phone, so the phone's
/// next socket is not replayed the end again.
#[tokio::test]
async fn review_b_a_cosigned_resume_named_by_its_reinit_is_proved_by_its_pong() {
    LocalSet::new()
        .run_until(async {
            let mut algos = Algos::start().await;
            algos.leave(1);
            let (tab, tab_delivery) = algos.socket();
            algos.join(tab, "tab");
            let (asleep, _) = algos.socket();
            algos.join(asleep, "phone");
            algos.chase_ended(|algos| algos.leave(asleep)).await;
            pong(&tab_delivery);
            let (resumed, resumed_delivery) = algos.socket();
            algos.join_bare(resumed);
            algos.reinit(resumed, None, "phone");
            algos.settle().await;
            assert!(algos.sockets.ends(resumed) >= 1, "{:?}", algos.sockets.sent);
            pong(&resumed_delivery);
            algos.leave(resumed);
            let (again, _) = algos.socket();
            algos.join(again, "phone");
            algos.settle().await;
            assert_eq!(algos.sockets.ends(again), 0, "{:?}", algos.sockets.sent);
        })
        .await;
}

/// Review B @ed54d3ec (duplicate): a COSIGNED resume's bare record, emptied when its
/// re-init names the phone, is counted as a bare client leaving. Every end in the next
/// 30 min is then held to expiry, so a fresh tab is replayed one every device proved.
#[tokio::test]
async fn review_b_a_named_cosigned_resume_is_not_a_bare_departure() {
    LocalSet::new()
        .run_until(async {
            let mut algos = Algos::start().await;
            algos.leave(1);
            let (resumed, resumed_delivery) = algos.socket();
            algos.join_bare(resumed);
            algos.reinit(resumed, None, "phone");
            algos.settle().await;
            algos.chase_ended(|_| {}).await;
            assert_eq!(algos.sockets.ends(resumed), 1, "the phone heard it live");
            pong(&resumed_delivery);
            let (fresh, _) = algos.socket();
            algos.join(fresh, "fresh-tab");
            algos.settle().await;
            assert_eq!(algos.sockets.ends(fresh), 0, "{:?}", algos.sockets.sent);
        })
        .await;
}

/// Review B @ed54d3ec (duplicate): after an NX reload the retired tab1 keeps a
/// socketless record for 30 min, owed every end it can never prove, so an end tab2
/// proved is replayed to a fresh tab. Before #3868 tab1's own proof settled it.
#[tokio::test]
async fn review_b_a_reloaded_registration_is_not_owed_ends_after_its_socket_moved() {
    LocalSet::new()
        .run_until(async {
            let mut algos = Algos::start().await;
            algos.leave(1);
            let (shared, shared_delivery) = algos.socket();
            algos.join(shared, "tab1");
            algos.reinit(shared, Some("tab1"), "tab2");
            algos.chase_ended(|_| {}).await;
            assert_eq!(algos.sockets.ends(shared), 1);
            pong(&shared_delivery);
            let (fresh, _) = algos.socket();
            algos.join(fresh, "fresh-tab");
            algos.settle().await;
            assert_eq!(algos.sockets.ends(fresh), 0, "{:?}", algos.sockets.sent);
        })
        .await;
}

/// Another device took the signing seat before this join was read: the replay
/// still goes to the socket that joined, never to whoever signs.
#[tokio::test]
async fn a_join_replays_to_the_joining_socket_not_the_newest_holder() {
    LocalSet::new()
        .run_until(async {
            let mut algos = Algos::start().await;
            algos.leave(1);
            let (first_tab, _) = algos.socket();
            algos.join(first_tab, "first");
            algos.chase_ended(|_| {}).await;
            let ((joining, _), (newest, _)) = (algos.socket(), algos.socket());
            for socket in [joining, newest] {
                algos.live.lock().unwrap().push(socket);
            }
            algos.join(joining, "joining");
            algos.join(newest, "newest");
            algos.settle().await;
            let ends = (algos.sockets.ends(joining), algos.sockets.ends(newest));
            assert_eq!(ends, (1, 1), "{:?}", algos.sockets.sent);
        })
        .await;
}

#[tokio::test]
async fn with_no_browser_the_stop_notice_is_kept_instead_of_sent() {
    LocalSet::new()
        .run_until(async {
            let mut algos = Algos::start().await;
            algos.op("chaser:start", web_chase(None));
            let store = algos
                .next("frame", |data| !active_chasers(data).is_empty())
                .await;
            let id = active_chasers(&store["data"])[0]["id"].clone();
            let (kept, notice) = tokio::sync::oneshot::channel();
            let kept = Mutex::new(Some(kept));
            algos
                .inbox
                .send(AlgoInput::Dispose {
                    reason: "no browser for 60s".into(),
                    server_stopped: None,
                    signer_failed: false,
                    stopped: Some(Box::new(move |text| {
                        if let Some(kept) = kept.lock().unwrap().take() {
                            let _ = kept.send(text);
                        }
                    })),
                })
                .unwrap();
            let kept = tokio::time::timeout(Duration::from_secs(5), notice)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                kept.notices,
                [algos::Notice {
                    text: "Chase on BTCUSDT stopped: no browser for 60s. Its order may still be open. Check your open orders."
                        .into(),
                    algo: Some(algos::AlgoRef {
                        kind: "chase",
                        id: id.as_str().unwrap().to_owned(),
                    }),
                    code: None,
                }]
            );
            while let Ok(text) = algos.out.try_recv() {
                let message: Value = serde_json::from_str(&text).unwrap();
                assert_ne!(
                    message["d"]["op"], "error",
                    "nothing is sent to an absent socket"
                );
            }
        })
        .await;
}

/// The page dedupes stop notices by algo: each stopped chase and TWAP is its own
/// notice, its text unchanged, naming its kind and the id its store row had.
#[tokio::test]
async fn each_stopped_chase_and_twap_is_its_own_notice_naming_its_algo() {
    LocalSet::new()
        .run_until(async {
            let mut algos = Algos::start().await;
            algos.op("chaser:start", web_chase(None));
            algos.op("chaser:start", web_chase(None));
            algos.op("twap:start", web_twap());
            let store = algos
                .next("frame", |data| {
                    active_chasers(data).len() == 2 && active_twaps(data).len() == 1
                })
                .await;
            let chase = "Chase on BTCUSDT stopped: the server is restarting.";
            let mut expected: Vec<(Value, &str)> = active_chasers(&store["data"])
                .iter()
                .map(|row| (json!({"kind": "chase", "id": row["id"]}), chase))
                .collect();
            let twap = &active_twaps(&store["data"])[0];
            expected.push((
                json!({"kind": "twap", "id": twap["id"]}),
                "TWAP on BTCUSDT stopped: the server is restarting.",
            ));
            algos
                .inbox
                .send(AlgoInput::Dispose {
                    reason: "the server is restarting".into(),
                    server_stopped: None,
                    signer_failed: false,
                    stopped: None,
                })
                .unwrap();
            let mut notices = Vec::new();
            let _ = tokio::time::timeout(Duration::from_secs(5), async {
                while let Some(text) = algos.out.recv().await {
                    let message: Value = serde_json::from_str(&text).unwrap();
                    let d = &message["d"];
                    if d["op"] == "error"
                        && d["data"][0]
                            .as_str()
                            .is_some_and(|text| text.contains(" stopped: "))
                    {
                        notices.push(d["data"].clone());
                    }
                }
            })
            .await;
            assert_eq!(notices.len(), expected.len(), "one per algo: {notices:?}");
            for (algo, text) in expected {
                let told: Vec<&Value> = notices
                    .iter()
                    .filter(|data| data[1]["algo"] == algo)
                    .collect();
                assert_eq!(told.len(), 1, "{algo} told once: {notices:?}");
                assert_eq!(told[0][0], text);
                assert_eq!(told[0][1]["forceToast"], true);
            }
        })
        .await;
}

/// One notice per user action: a TWAP's slice chase names its TWAP on its row, and
/// a stop tells the TWAP, not the slice too.
#[tokio::test]
async fn a_twap_slice_chase_names_its_twap_and_its_stop_is_told_by_the_twap() {
    LocalSet::new()
        .run_until(async {
            let mut algos = Algos::start().await;
            algos.op("chaser:start", web_chase(None));
            let mut twap = web_twap();
            twap["useChaserOrders"] = true.into();
            algos.op("twap:start", twap);
            let store = algos
                .next("frame", |data| {
                    active_chasers(data).len() == 2 && active_twaps(data).len() == 1
                })
                .await;
            let twap_id = active_twaps(&store["data"])[0]["id"].clone();
            let chasers = active_chasers(&store["data"]);
            let (slices, own): (Vec<&Value>, Vec<&Value>) =
                chasers.iter().partition(|row| row.get("twapId").is_some());
            assert_eq!(slices.len(), 1, "{chasers:?}");
            assert_eq!(slices[0]["twapId"], twap_id);
            assert_eq!(own.len(), 1, "{chasers:?}");
            algos
                .inbox
                .send(AlgoInput::Dispose {
                    reason: "the server is restarting".into(),
                    server_stopped: None,
                    signer_failed: false,
                    stopped: None,
                })
                .unwrap();
            let mut told = Vec::new();
            let _ = tokio::time::timeout(Duration::from_secs(5), async {
                while let Some(text) = algos.out.recv().await {
                    let message: Value = serde_json::from_str(&text).unwrap();
                    let d = &message["d"];
                    if d["op"] == "error" && !d["data"][1]["algo"].is_null() {
                        told.push(d["data"][1]["algo"].clone());
                    }
                }
            })
            .await;
            assert_eq!(
                told,
                vec![
                    json!({"kind": "chase", "id": own[0]["id"]}),
                    json!({"kind": "twap", "id": twap_id}),
                ]
            );
        })
        .await;
}

#[tokio::test]
async fn router_fence_parks_a_pending_slice_and_chase_without_any_cancel_or_replay() {
    LocalSet::new()
        .run_until(async {
            let mut algos = Algos::with_held_placements(true).await;
            algos.op("twap:start", web_twap());
            algos.op("chaser:start", web_chase(None));
            tokio::time::timeout(Duration::from_secs(5), async {
                while algos.commands.lock().unwrap().len() < 2 {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
            })
            .await
            .unwrap();
            let before = algos.commands.lock().unwrap().clone();
            assert!(
                before
                    .iter()
                    .all(|command| command.starts_with("PlaceOrders")),
                "{before:?}"
            );
            let (stopped, stop) = tokio::sync::oneshot::channel();
            let stopped = Mutex::new(Some(stopped));
            algos
                .inbox
                .send(AlgoInput::RouterFence {
                    stopped: Box::new(move |kept| {
                        if let Some(sender) = stopped.lock().unwrap().take() {
                            let _ = sender.send(kept);
                        }
                    }),
                })
                .unwrap();
            let kept = tokio::time::timeout(Duration::from_secs(2), stop)
                .await
                .unwrap()
                .unwrap();
            assert!(
                kept.summary()
                    .contains("without cancelling existing orders")
            );
            let mut frames = Vec::new();
            tokio::time::timeout(Duration::from_secs(2), async {
                while let Some(text) = algos.out.recv().await {
                    frames.push(serde_json::from_str::<Value>(&text).unwrap());
                }
            })
            .await
            .unwrap();
            let notices: Vec<_> = frames
                .iter()
                .filter(|frame| frame["d"]["op"] == "error")
                .collect();
            assert_eq!(notices.len(), 1);
            assert_eq!(notices[0]["d"]["data"][1]["forceToast"], true);
            assert!(
                frames
                    .iter()
                    .any(|frame| frame["d"]["op"] == "twap:stateUpdate"
                        && frame["d"]["data"]
                            .as_object()
                            .is_some_and(|rows| !rows.is_empty()
                                && rows.values().all(|row| row["state"]["status"] == "paused"))),
                "{frames:?}"
            );
            assert!(
                frames.iter().any(|frame| frame["d"]["op"] == "frame"
                    && frame["d"]["data"]["activeChasers"] == json!([])
                    && frame["d"]["data"]["activeTWAPs"]
                        .as_array()
                        .is_some_and(|rows| !rows.is_empty()
                            && rows.iter().all(|row| row["status"] == "paused"))),
                "{frames:?}"
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
            assert_eq!(
                *algos.commands.lock().unwrap(),
                before,
                "no cancel, amend, remaining slice or continuation after park"
            );
        })
        .await;
}

/// TEAL-1577: the account's own updates are current and only the connection that brings prices is
/// gone. An opening chase and limit TWAP wait for it, however long; a reduce-only chase closes.
#[tokio::test(start_paused = true)]
async fn openings_wait_while_only_the_price_connection_is_down() {
    let _clock = clock::ClockGuard::new();
    let limit_twap = || {
        let mut twap = web_twap();
        twap["useLimitOrders"] = true.into();
        twap
    };
    let closing = json!({"symbol":"BTCUSDT","size":0.01,"side":"sell","maxAttempts":1000,
        "reduceOnly":true,"delay":0});
    let run = |op: &'static str, data: Value, waits: bool| async move {
        let link = PriceLink::default();
        let owner = Arc::new(safe_cex_exchange_server::twap_owner::Binding::new("u"));
        let algos = Algos::on(link.clone(), false, owner).await;
        link.event(HostEvent::WsOpened);
        link.hears("price");
        tokio::time::sleep(Duration::from_millis(100)).await;
        link.event(|socket| HostEvent::WsClosed(socket, 1006));
        tokio::time::sleep(Duration::from_millis(100)).await;
        let placed = || {
            let commands = algos.commands.lock().unwrap();
            let placed = commands.iter().filter(|c| c.starts_with("PlaceOrders"));
            placed.cloned().collect::<Vec<_>>()
        };
        // The closing one is followed only as long as its first order is the newest.
        let wait = Duration::from_secs(if waits { 40 } else { 1 });
        algos.op(op, data);
        tokio::time::sleep(wait).await;
        assert_eq!(placed().is_empty(), waits, "{op}");
        link.event(HostEvent::WsOpened);
        link.hears("pong");
        tokio::time::sleep(wait).await;
        assert_eq!(placed().is_empty(), waits, "{op}: no price yet");
        link.hears("price");
        // A waiting TWAP looks once a second.
        tokio::time::sleep(Duration::from_millis(1_500)).await;
        let placed = placed();
        assert_eq!(placed.len(), 1, "{op} goes on by itself, once: {placed:?}");
        for sent in ["price: Some(60000.", "amount: 0.01"] {
            assert!(placed[0].contains(sent), "{op}: {placed:?}");
        }
    };
    LocalSet::new()
        .run_until(async {
            run("chaser:start", web_chase(None), true).await;
            run("twap:start", limit_twap(), true).await;
            run("chaser:start", closing, false).await;
        })
        .await;
}
