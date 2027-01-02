//! The Rust algos (chaser, TWAP, exec) on this engine, for the LOCAL worker, as
//! the exchange server runs them natively (`hosts/server/src/algos.rs`): an
//! `AccountPort` over the engine, on a host-driven executor.
//!
//! Algo work runs only inside the `algo*` exports, which return engine actions
//! like `command`. Completions and frames that arrive between them wake algo
//! tasks; `algoDeadline` then reports work due now, so the host calls
//! `algoAdvance` as it does a timer.
use std::cell::{Cell, Ref, RefCell};
use std::collections::{BTreeSet, HashMap};
use std::rc::Rc;

use safe_cex_algo_twap::factory::TwapFactory;
use safe_cex_algos::executor::{self, Executor};
use safe_cex_algos::host_executor::HostExecutor;
use safe_cex_algos::{
    AccountPort, AlgoCx, AlgoStore, Change, CommandFuture, Registry, Scope, mpsc, oneshot,
    projection,
};
use safe_cex_chaser::ChaserBook;
use safe_cex_engine::engine::{Command, CommandId, Fill};
use safe_cex_engine::error::VenueError;
use safe_cex_engine::model::OrderType;
use safe_cex_engine::{Action, Notice};
use serde_json::Value;
use wasm_bindgen::prelude::*;

use crate::{AnyEngine, WasmEngine};

#[path = "algo_closes.rs"]
mod closes;

/// Algo command ids. The JS host numbers its own commands up from 1, so it
/// would need two billion of them in one engine's life to reach this range.
const FIRST_COMMAND_ID: CommandId = 0x8000_0000;

fn is_algo_command(id: CommandId) -> bool {
    id >= FIRST_COMMAND_ID
}

/// Bound on settling chaser cancels before the scope is disposed anyway.
const SHUTDOWN_DEADLINE_MS: u64 = 10_000;
// An unanswered TWAP cancel is reported, naming its slices, before disposal.
const _: () = assert!(safe_cex_algo_twap::CANCEL_BOUND_MS < SHUTDOWN_DEADLINE_MS);

/// Run-then-submit rounds per host call: each round's completions may queue
/// more commands; past this the rest wait for the next call.
const MAX_ROUNDS: usize = 64;

/// As the server's `PlacedSymbols`: symbols an algo placement was attempted on,
/// kept for cancel-all on `eachPlacedSymbol` venues; only the account's
/// markets, and at most this many.
const MAX_PLACED_SYMBOLS: usize = 256;

type Emits = Rc<RefCell<Vec<(String, String)>>>;

/// Who may restore persisted TWAP rows into this engine.
pub(crate) enum TwapRestore {
    /// No owner hook: the pre-ownership account-name restore.
    Legacy,
    /// The host's authenticated owner.
    Bound(safe_cex_algo_twap::TwapOwner),
    /// The host has an owner hook but no current owner: algos run, every restore is refused.
    Unavailable,
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct BoundTwapOwner {
    owner_id: String,
    generation: u64,
}

struct Port {
    store: RefCell<AlgoStore>,
    subscribers: RefCell<Vec<mpsc::UnboundedSender<Change>>>,
    next: Cell<CommandId>,
    pending: RefCell<HashMap<CommandId, oneshot::Sender<Result<String, VenueError>>>>,
    /// Commands algos sent since the engine last took them.
    queued: RefCell<Vec<Command>>,
    closes: RefCell<closes::HeldCloses>,
    emits: Emits,
    capabilities: safe_cex_engine::Capabilities,
    store_inputs: Rc<RefCell<safe_cex_store_frames::Inputs>>,
    placed: RefCell<BTreeSet<String>>,
    /// Orders the algos watch themselves; their exchange cancels are logged, never shown.
    managed: RefCell<safe_cex_engine::exchange_cancel::ManagedOrders>,
    #[cfg(feature = "paradex")]
    decisions: Rc<safe_cex_algos::decisions::Decisions>,
}

impl AccountPort for Port {
    fn store(&self) -> Ref<'_, AlgoStore> {
        self.store.borrow()
    }
    fn subscribe(&self) -> mpsc::UnboundedReceiver<Change> {
        let (tx, rx) = mpsc::unbounded_channel();
        self.subscribers.borrow_mut().push(tx);
        rx
    }
    fn next_command_id(&self) -> CommandId {
        let id = self
            .next
            .get()
            .checked_add(1)
            .unwrap_or(FIRST_COMMAND_ID)
            .max(FIRST_COMMAND_ID);
        self.next.set(id);
        id
    }
    fn manages(&self, command: &Command) {
        self.managed.borrow_mut().manage(0, command);
    }
    fn command(&self, command: Command) -> CommandFuture {
        let id = command.completion_id();
        if id.is_some_and(|id| !is_algo_command(id)) {
            let mut error = VenueError::new("algo command id outside the algo range; not sent");
            error.outcome = Some(safe_cex_engine::Outcome::NotSent);
            return Box::pin(std::future::ready(Err(error)));
        }
        if let Command::PlaceOrders { orders, .. } = &command {
            self.record_placed(orders.iter().map(|order| order.symbol.as_str()));
        }
        let (tx, rx) = oneshot::channel();
        if let Some(id) = id {
            self.pending.borrow_mut().insert(id, tx);
        }
        if self.capabilities.fresh_positions {
            self.closes.borrow_mut().note(&command);
        }
        self.queued.borrow_mut().push(command);
        Box::pin(async move {
            match id {
                Some(_) => rx.await.unwrap_or_else(|_| {
                    let mut error = VenueError::new("account stopped");
                    error.outcome = Some(safe_cex_engine::Outcome::Unknown);
                    Err(error)
                }),
                None => Ok("null".into()),
            }
        })
    }
    #[cfg(feature = "paradex")]
    fn place(&self, command: Command) -> CommandFuture {
        let legs = safe_cex_algos::decisions::Legs::of(&command);
        let sent = self.command(command);
        if !safe_cex_algos::decisions::decides_after_answer(&self.store.borrow().venue) {
            return sent;
        }
        let decisions = self.decisions.clone();
        Box::pin(async move { decisions.decided(sent, legs).await })
    }
    fn emit(&self, op: &str, data: String) {
        self.emits.borrow_mut().push((op.to_owned(), data));
    }
    fn capabilities(&self) -> safe_cex_engine::Capabilities {
        self.capabilities
    }
}

impl Port {
    fn record_placed<'a>(&self, symbols: impl IntoIterator<Item = &'a str>) {
        let store = self.store.borrow();
        let mut placed = self.placed.borrow_mut();
        for symbol in symbols {
            if placed.len() < MAX_PLACED_SYMBOLS && store.markets.contains_key(symbol) {
                placed.insert(symbol.to_owned());
            }
        }
    }

    /// One engine read applied to the algo store; subscribers hear of it when
    /// it carries fills or changed what they watch.
    /// Engines without a store (host test doubles) have nothing to project.
    #[cfg_attr(not(feature = "ticker-interest"), allow(unused_variables))]
    fn refresh(&self, engine: &dyn AnyEngine, now_ms: f64, fills: Vec<Fill>) {
        #[cfg(feature = "paradex")]
        self.decisions
            .note_fills(fills.iter().map(|fill| fill.order_id.as_str()));
        let Some(store) = engine.store() else { return };
        let since = self.store.borrow().engine_read;
        #[cfg_attr(not(feature = "ticker-interest"), allow(unused_mut))]
        let mut snapshot = projection::project(
            store,
            &|market, kind| engine.order_minimum(market, kind),
            since,
        );
        // Read whole every time: a price grows old without a write, so no revision tells.
        #[cfg(feature = "ticker-interest")]
        {
            snapshot.stale_tickers = engine.stale_tickers(now_ms);
        }
        let change = projection::apply(&mut self.store.borrow_mut(), snapshot, fills, false);
        let algo_store = self.store.borrow();
        self.placed
            .borrow_mut()
            .retain(|symbol| algo_store.markets.contains_key(symbol));
        drop(algo_store);
        if change.orders
            || change.orders_read
            || change.positions
            || change.tickers
            || !change.fills.is_empty()
        {
            self.subscribers
                .borrow_mut()
                .retain(|tx| tx.send(change.clone()).is_ok());
        }
    }

    /// What the closes the engine held back need before the next commands go out: its answer if a
    /// read ended, a new read if one is owed.
    fn read_for_closes(&self, engine: &mut dyn AnyEngine, now_ms: f64) {
        let answer = self.closes.borrow_mut().take_answer();
        if let Some((asked_at, body)) = answer {
            engine.positions_read(asked_at, &body);
        }
        if !self.closes.borrow().owes_read() {
            return;
        }
        let command = self.next_command_id();
        self.closes.borrow_mut().reading(command, now_ms);
        let action = safe_cex_engine::engine::VenueAction::ReadPositions;
        let read = Command::Venue { command, action };
        if (engine.handle_command(now_ms, read, Some(closes::READ_MS))).is_err() {
            self.settle(command, Err(VenueError::new("positions read not accepted")));
        }
    }

    fn settle(&self, command: CommandId, result: Result<String, VenueError>) {
        let mut again = Vec::new();
        let ended = (self.closes.borrow_mut()).ended(command, result, &mut again);
        // One whose algo was stopped while it waited is not sent again.
        again.retain(|close| {
            let pending = self.pending.borrow();
            let waiter = close.completion_id().and_then(|id| pending.get(&id));
            waiter.is_some_and(|waiter| !waiter.is_closed())
        });
        // The refusal ended the algo's watch over its order; the one sent again needs it.
        for close in &again {
            self.manages(close);
        }
        self.queued.borrow_mut().append(&mut again);
        let Some(result) = ended else {
            return;
        };
        if let Some(waiter) = self.pending.borrow_mut().remove(&command) {
            let _ = waiter.send(result);
        }
    }
}

/// What the server's settle rebuilds from a done notice: the message (or the
/// partial-batch JSON) and the outcome.
/// The kind travels too: the chaser retries a cancel only on a transport kind. So do
/// the per-element results, from which a TWAP names only the slices left uncancelled,
/// and whether a refused stop edit put the old stop back, which `be` tells.
fn completion_error(error: &VenueError) -> VenueError {
    let mut settled = VenueError::new(error.legacy_text());
    settled.kind = error.kind;
    settled.outcome = error.outcome;
    settled.cause_code = error.cause_code;
    settled.partial = error.partial.clone();
    settled.elements = error.elements.clone();
    settled.protection = error.protection;
    settled
}

/// One account's running algos.
struct Algos {
    executor: HostExecutor,
    port: Rc<Port>,
    cx: AlgoCx,
    scope: Scope,
    registry: Registry,
    book: Rc<ChaserBook>,
    twap: Rc<TwapFactory>,
    name: String,
    /// Set once `algoDispose` started the shutdown.
    disposing: bool,
    /// Set by the shutdown task once the scope is disposed.
    finished: Rc<Cell<bool>>,
}

/// Restores the thread's previous executor when algo work returns.
struct Installed(Option<Rc<dyn Executor>>);

impl Drop for Installed {
    fn drop(&mut self) {
        executor::set_current(self.0.take());
    }
}

impl Algos {
    fn install(&self) -> Installed {
        Installed(executor::set_current(Some(Rc::new(self.executor.clone()))))
    }

    /// Move the algo clock first, so an op or a disposal reads the host's time.
    #[cfg_attr(not(feature = "ticker-interest"), allow(unused_variables))]
    fn advance(&self, engine: &dyn AnyEngine, now_ms: f64, wall_ms: f64) {
        let _installed = self.install();
        // A price can have grown old since the last run, with no frame to say so.
        #[cfg(feature = "ticker-interest")]
        self.port.refresh(engine, now_ms, Vec::new());
        self.executor.advance(now_ms, wall_ms);
    }

    /// Builds the registry exactly as the server's `run`.
    #[allow(clippy::too_many_arguments)]
    fn start(
        name: String,
        venue: String,
        engine: &dyn AnyEngine,
        emits: Emits,
        now_ms: f64,
        wall_ms: f64,
        restore: TwapRestore,
        store_inputs: Rc<RefCell<safe_cex_store_frames::Inputs>>,
    ) -> Self {
        let executor = HostExecutor::new(now_ms, wall_ms);
        let _installed = Installed(executor::set_current(Some(Rc::new(executor.clone()))));
        let port = Rc::new(Port {
            store: RefCell::new(AlgoStore {
                venue,
                ..AlgoStore::default()
            }),
            subscribers: RefCell::default(),
            next: Cell::new(FIRST_COMMAND_ID - 1),
            pending: RefCell::default(),
            queued: RefCell::default(),
            closes: RefCell::default(),
            emits,
            capabilities: engine.capabilities(),
            store_inputs,
            placed: RefCell::default(),
            managed: RefCell::default(),
            #[cfg(feature = "paradex")]
            decisions: Default::default(),
        });
        port.refresh(engine, now_ms, Vec::new());
        let scope = Scope::new();
        let cx = AlgoCx::new(port.clone(), scope.clone());
        if port.capabilities.balance_info || port.capabilities.account_tier {
            let sync = port.clone();
            cx.spawn(async move {
                let mut payload = None;
                let mut tier = None;
                let mut ticks = 0u32;
                loop {
                    if sync.store().loaded.is_some_and(|loaded| loaded.balance) {
                        for (enabled, action, target) in [
                            (
                                sync.capabilities.balance_info,
                                safe_cex_engine::engine::VenueAction::FetchBalanceInfo,
                                &mut payload,
                            ),
                            (
                                sync.capabilities.account_tier && ticks.is_multiple_of(7),
                                safe_cex_engine::engine::VenueAction::FetchAccountTier,
                                &mut tier,
                            ),
                        ] {
                            if enabled {
                                let command = Command::Venue {
                                    command: sync.next_command_id(),
                                    action,
                                };
                                if let Ok(text) = sync.command(command).await
                                    && let Ok(value) = serde_json::from_str::<Value>(&text)
                                    && !value.is_null()
                                {
                                    *target = Some(value);
                                }
                            }
                        }
                        if payload.is_some() || tier.is_some() {
                            let mut info = payload.clone().unwrap_or_else(|| serde_json::json!({}));
                            if let Some(tier) = &tier {
                                if !info.is_object() {
                                    info = serde_json::json!({});
                                }
                                info["lighterAccountLimits"] =
                                    serde_json::json!({"user_tier_name":tier});
                            }
                            sync.store_inputs.borrow_mut().balance_info(&info);
                        }
                    }
                    ticks = ticks.wrapping_add(1);
                    executor::sleep_ms(2_000).await;
                }
            });
        }
        let chasers = safe_cex_chaser::ChaserFactory::new(cx.clone());
        let book = chasers.book();
        let twap = Rc::new(match restore {
            TwapRestore::Bound(owner) => {
                TwapFactory::with_owner(&name, owner, cx.clone(), Rc::new(book.clone()))
            }
            TwapRestore::Legacy => {
                TwapFactory::with_legacy_restore(&name, cx.clone(), Rc::new(book.clone()))
            }
            TwapRestore::Unavailable => TwapFactory::new(&name, cx.clone(), Rc::new(book.clone())),
        });
        #[cfg_attr(not(feature = "algos-exec"), allow(unused_mut))]
        let mut factories: Vec<Box<dyn safe_cex_algos::AlgoFactory>> =
            vec![Box::new(chasers), Box::new(twap.clone())];
        // Exec's chase/TWAP handoff shares this account's book and TWAP
        // schedule, under the host's account name, never one from the payload.
        #[cfg(feature = "algos-exec")]
        {
            let sweep = port.clone();
            factories.push(Box::new(Rc::new(
                safe_cex_exec::native::ExecFactory::with_algos(
                    name.clone(),
                    book.clone(),
                    (*twap).clone(),
                )
                .with_cancel_all(Rc::new(move || {
                    use safe_cex_engine::CancelAll;
                    use safe_cex_exec::native::CancelAllScope;
                    match sweep.capabilities.cancel_all {
                        CancelAll::Native => CancelAllScope::Native,
                        CancelAll::EachOpenSymbol | CancelAll::EachPlacedSymbol => {
                            CancelAllScope::Symbols(sweep.placed.borrow().iter().cloned().collect())
                        }
                    }
                })),
            )));
        }
        let registry = Registry::new(factories);
        let mut algos = Self {
            executor,
            port,
            cx,
            scope,
            registry,
            book,
            twap,
            name,
            disposing: false,
            finished: Rc::default(),
        };
        algos.publish();
        algos
    }

    /// The next native account frame carries the complete algo rows.
    fn publish(&mut self) {
        self.port.store_inputs.borrow_mut().algos(
            &self.book.active_chasers(),
            &self.twap.active_twaps(&self.name),
        );
    }

    fn dispatch(&mut self, op: &str, data: &str) -> Option<()> {
        let dispatched = {
            let _installed = self.install();
            self.registry.dispatch(op, data, &self.cx)?
        };
        if let Err(error) = dispatched {
            self.port.emit("error", Value::String(error).to_string());
        }
        self.publish();
        Some(())
    }

    /// Completions for algo commands settle their waiters; the JS host never
    /// sees them. Everything else passes through in order.
    fn route(algos: Option<&Self>, actions: Vec<Action>) -> Vec<Action> {
        actions
            .into_iter()
            .filter_map(|action| match action {
                Action::Notice(Notice::CommandDone { command, result })
                    if is_algo_command(command) =>
                {
                    if let Some(algos) = algos {
                        algos.port.managed.borrow_mut().settled(0, command, || {
                            safe_cex_engine::exchange_cancel::result_ids(&result)
                        });
                        algos.port.settle(command, Ok(result));
                    }
                    None
                }
                Action::Notice(Notice::CommandFailed { command, error })
                    if is_algo_command(command) =>
                {
                    if let Some(algos) = algos {
                        algos.port.managed.borrow_mut().settled(0, command, || {
                            let partial = error.partial.as_ref();
                            partial
                                .map(|partial| partial.order_ids.clone())
                                .unwrap_or_default()
                        });
                        algos.port.settle(command, Err(completion_error(&error)));
                    }
                    None
                }
                Action::Notice(Notice::CommandProgress { command, receipts })
                    if is_algo_command(command) =>
                {
                    if let Some(algos) = algos {
                        algos
                            .port
                            .managed
                            .borrow_mut()
                            .progress(0, command, &receipts);
                    }
                    None
                }
                Action::Notice(Notice::CommandError { command, .. })
                    if is_algo_command(command) =>
                {
                    None
                }
                Action::Notice(Notice::Event(mut event)) => {
                    if let Some(algos) = algos {
                        algos.port.managed.borrow().quiet(&mut event);
                        #[cfg(feature = "paradex")]
                        algos
                            .port
                            .decisions
                            .note(event.code, &event.message, |name| {
                                let (_, value) =
                                    event.fields.iter().find(|(key, _)| *key == name)?;
                                Some(value.as_str().unwrap_or("set").to_owned())
                            });
                    }
                    Some(Action::Notice(Notice::Event(event)))
                }
                other => Some(other),
            })
            .collect()
    }

    /// Advance the clock, run every task, hand queued commands to the engine,
    /// and repeat while completions wake more work. Returns the engine's actions.
    fn run(&mut self, engine: &mut dyn AnyEngine, now_ms: f64, wall_ms: f64) -> Vec<Action> {
        let mut out = Vec::new();
        {
            let _installed = self.install();
            self.port.refresh(engine, now_ms, Vec::new());
            self.executor.advance(now_ms, wall_ms);
            for _ in 0..MAX_ROUNDS {
                let reads = self.port.closes.borrow().owes_read();
                self.port.read_for_closes(engine, now_ms);
                let queued = std::mem::take(&mut *self.port.queued.borrow_mut());
                if queued.is_empty() && !reads && !self.executor.has_ready_tasks() {
                    break;
                }
                for command in queued {
                    let id = command.completion_id();
                    if engine.handle_command(now_ms, command, None).is_err()
                        && let Some(id) = id
                    {
                        let mut error = VenueError::new("engine refused the algo command");
                        error.outcome = Some(safe_cex_engine::Outcome::NotSent);
                        self.port.settle(id, Err(error));
                    }
                }
                out.extend(Self::route(Some(self), engine.drain()));
                self.port.refresh(engine, now_ms, Vec::new());
                self.executor.run_until_stalled();
            }
        }
        if !self.finished.get() {
            self.publish();
        }
        out
    }

    /// A nuke's first step, the account staying up: stop every TWAP so it starts
    /// no slice, then every chase, and once their cancels settle (bounded as
    /// disposal is) emit `algos:stopped` `{stoppedChasers, stoppedTwaps, settled}`.
    fn stop_all(&mut self, reason: String) {
        let _installed = self.install();
        let stopped_twaps = self.twap.stop_for_nuke();
        let twap = self.twap.clone();
        let running: Vec<String> = self
            .book
            .active_chasers()
            .into_iter()
            .filter(|chase| !chase.is_stopped)
            .map(|chase| chase.id)
            .collect();
        let (book, port) = (self.book.clone(), self.port.clone());
        // In the scope: disposal aborts it, and the JS host then answers the wait.
        self.cx.spawn(async move {
            let settling = async {
                let stopped = book.stop_for_nuke(&reason).await;
                twap.placements_settled().await;
                stopped
            };
            let (stopped_chasers, settled) =
                match executor::timeout(SHUTDOWN_DEADLINE_MS, settling).await {
                    Ok(stopped) => (stopped, true),
                    Err(_) => (running, false),
                };
            port.emit(
                "algos:stopped",
                serde_json::json!({
                    "stoppedChasers": stopped_chasers,
                    "stoppedTwaps": stopped_twaps,
                    "settled": settled,
                    "placedSymbols": port.placed.borrow().iter().collect::<Vec<_>>(),
                })
                .to_string(),
            );
        });
    }

    /// The disposal contract: stop TWAPs, let chaser cancels settle (bounded),
    /// then dispose the scope. The JS host disposes the engine after that.
    fn dispose(&mut self, reason: String) {
        if self.disposing {
            return;
        }
        self.disposing = true;
        let _installed = self.install();
        if !self.book.active_chasers().is_empty() || !self.twap.active_twaps(&self.name).is_empty()
        {
            self.port.emit(
                "error",
                Value::String(format!("Chases and TWAPs stopped: {reason}")).to_string(),
            );
        }
        self.twap.terminate_all();
        let (book, twap, scope, port, finished) = (
            self.book.clone(),
            self.twap.clone(),
            self.scope.clone(),
            self.port.clone(),
            self.finished.clone(),
        );
        // Outside the scope: this task is what disposes it.
        drop(executor::spawn(async move {
            // The TWAPs' last slice placements and their limit-slice cancels too.
            let settling = async {
                book.shutdown(&reason).await;
                twap.placements_settled().await;
            };
            if executor::timeout(SHUTDOWN_DEADLINE_MS, settling)
                .await
                .is_err()
            {
                port.emit(
                    "warning",
                    Value::from(
                        "Chaser shutdown passed its deadline; cancels may be unsettled and orders may rest",
                    )
                    .to_string(),
                );
            }
            scope.dispose();
            finished.set(true);
        }));
    }
}

/// The engine's algo state: absent until `algoStart`, gone once disposed.
#[derive(Default)]
pub(crate) struct AlgoHost {
    venue: String,
    running: Option<Algos>,
    /// Shared with the port, so emits made while shutting down outlive it.
    emits: Emits,
}

impl AlgoHost {
    pub(crate) fn new(venue: &str) -> Self {
        Self {
            venue: venue.to_owned(),
            ..Self::default()
        }
    }

    pub(crate) fn route(&self, actions: Vec<Action>) -> Vec<Action> {
        Algos::route(self.running.as_ref(), actions)
    }

    /// A frame the host took: its fills and the store reach algo subscribers.
    pub(crate) fn frame(&self, engine: &dyn AnyEngine, now_ms: f64, fills: Vec<Fill>) {
        if let Some(algos) = &self.running {
            algos.port.refresh(engine, now_ms, fills);
        }
    }

    pub(crate) fn is_running(&self) -> bool {
        self.running.is_some()
    }

    /// Runs algo work, then drops algos whose shutdown has finished.
    fn run(&mut self, engine: &mut dyn AnyEngine, now_ms: f64, wall_ms: f64) -> String {
        let Some(algos) = &mut self.running else {
            return String::new();
        };
        let actions = algos.run(engine, now_ms, wall_ms);
        if algos.finished.get() {
            self.running = None;
        }
        crate::encode(&actions)
    }

    #[cfg(test)]
    fn executor(&self) -> Option<HostExecutor> {
        self.running.as_ref().map(|algos| algos.executor.clone())
    }
}

/// An algo reply as the worker posts it: `{op, data}` with `data` verbatim.
fn emit_json(op: &str, data: &str) -> Value {
    let data = serde_json::from_str(data).unwrap_or_else(|_| Value::String(data.to_owned()));
    serde_json::json!({ "op": op, "data": data })
}

impl WasmEngine {
    fn start_algos(
        &mut self,
        account_name: &str,
        now_ms: f64,
        wall_ms: f64,
        restore: TwapRestore,
    ) -> Result<(), JsError> {
        if self.algos.running.is_some() {
            return Err(JsError::new("algos are already running"));
        }
        self.store_frames
            .inputs
            .borrow_mut()
            .configure(account_name, &self.algos.venue);
        let algos = Algos::start(
            account_name.to_owned(),
            self.algos.venue.clone(),
            &*self.inner,
            self.algos.emits.clone(),
            now_ms,
            wall_ms,
            restore,
            self.store_frames.inputs.clone(),
        );
        self.algos.running = Some(algos);
        Ok(())
    }
}

#[wasm_bindgen]
impl WasmEngine {
    /// Compatibility entry point for hosts without an authenticated TWAP owner.
    #[wasm_bindgen(js_name = algoStart)]
    pub fn algo_start(
        &mut self,
        account_name: &str,
        now_ms: f64,
        wall_ms: f64,
    ) -> Result<(), JsError> {
        self.start_algos(account_name, now_ms, wall_ms, TwapRestore::Legacy)
    }

    /// Bound restore authority supplied by the host, never by a saved row.
    #[wasm_bindgen(js_name = algoStartOwned)]
    pub fn algo_start_owned(
        &mut self,
        account_name: &str,
        twap_owner_json: &str,
        now_ms: f64,
        wall_ms: f64,
    ) -> Result<(), JsError> {
        let owner: BoundTwapOwner = serde_json::from_str(twap_owner_json)
            .map_err(|_| JsError::new("Invalid TWAP owner or generation"))?;
        if owner.owner_id.is_empty() || owner.generation > 9_007_199_254_740_991 {
            return Err(JsError::new("Invalid TWAP owner or generation"));
        }
        self.start_algos(
            account_name,
            now_ms,
            wall_ms,
            TwapRestore::Bound(safe_cex_algo_twap::TwapOwner {
                owner_id: owner.owner_id,
                generation: owner.generation,
            }),
        )
    }

    /// The host has an owner hook but no current owner yet: start algos so the
    /// account trades, and refuse every TWAP restore visibly until it has one.
    #[wasm_bindgen(js_name = algoStartUnowned)]
    pub fn algo_start_unowned(
        &mut self,
        account_name: &str,
        now_ms: f64,
        wall_ms: f64,
    ) -> Result<(), JsError> {
        self.start_algos(account_name, now_ms, wall_ms, TwapRestore::Unavailable)
    }

    /// One algo op (`chaser:start`, `twap:stop`, `exec`, ...); returns the
    /// engine actions its work produced, as `command` does.
    #[wasm_bindgen(js_name = algoOp)]
    pub fn algo_op(
        &mut self,
        op: &str,
        data_json: &str,
        now_ms: f64,
        wall_ms: f64,
    ) -> Result<String, JsError> {
        let Some(algos) = &mut self.algos.running else {
            return Err(JsError::new("algos are not running"));
        };
        if algos.disposing {
            return Err(JsError::new("algos are stopping"));
        }
        algos.advance(&*self.inner, now_ms, wall_ms);
        algos
            .dispatch(op, data_json)
            .ok_or_else(|| JsError::new("unhandled op"))?;
        Ok(self.algos.run(&mut *self.inner, now_ms, wall_ms))
    }

    /// Run due algo work: timers up to `now_ms`, and tasks completions or
    /// frames woke. Returns the engine actions, as `command` does.
    #[wasm_bindgen(js_name = algoAdvance)]
    pub fn algo_advance(&mut self, now_ms: f64, wall_ms: f64) -> String {
        self.algos.run(&mut *self.inner, now_ms, wall_ms)
    }

    /// When `algoAdvance` is next due: the earliest algo timer, or the current
    /// algo clock when woken work waits. `undefined` when nothing is pending.
    #[wasm_bindgen(js_name = algoDeadline)]
    pub fn algo_deadline(&self) -> Option<f64> {
        let algos = self.algos.running.as_ref()?;
        if algos.executor.has_ready_tasks()
            || !algos.port.queued.borrow().is_empty()
            || algos.port.closes.borrow().owes_read()
        {
            return Some(algos.executor.monotonic_ms());
        }
        algos.executor.next_deadline()
    }

    /// Algo replies since the last call, as a JSON array of `{op, data}`.
    #[wasm_bindgen(js_name = algoEmits)]
    pub fn algo_emits(&mut self) -> String {
        let emits = std::mem::take(&mut *self.algos.emits.borrow_mut());
        let out: Vec<Value> = emits.iter().map(|(op, data)| emit_json(op, data)).collect();
        Value::Array(out).to_string()
    }

    /// Stop every algo: TWAPs at once, chases once their cancels settle (at
    /// most 10 s on the algo clock). Keep calling `algoAdvance` at
    /// `algoDeadline` until `algoRunning` is false, then dispose the engine.
    #[wasm_bindgen(js_name = algoDispose)]
    pub fn algo_dispose(&mut self, now_ms: f64, wall_ms: f64, reason: Option<String>) -> String {
        let Some(algos) = &mut self.algos.running else {
            return String::new();
        };
        algos.advance(&*self.inner, now_ms, wall_ms);
        algos.dispose(reason.unwrap_or_else(|| "account disposed".to_owned()));
        self.algos.run(&mut *self.inner, now_ms, wall_ms)
    }

    /// Stop every TWAP and chase, leaving the algos running for new ops (a
    /// nuke's first step). Emits `algos:stopped` once chase cancels settle, at
    /// most 10 s on the algo clock; keep advancing at `algoDeadline` until then.
    #[wasm_bindgen(js_name = algoStopAll)]
    pub fn algo_stop_all(
        &mut self,
        now_ms: f64,
        wall_ms: f64,
        reason: Option<String>,
    ) -> Result<String, JsError> {
        let Some(algos) = &mut self.algos.running else {
            return Err(JsError::new("algos are not running"));
        };
        if algos.disposing {
            return Err(JsError::new("algos are stopping"));
        }
        algos.advance(&*self.inner, now_ms, wall_ms);
        algos.stop_all(reason.unwrap_or_else(|| "Stopped by nuke".to_owned()));
        Ok(self.algos.run(&mut *self.inner, now_ms, wall_ms))
    }

    /// `[step, minimum, contracts]` for each of `slices` orders of `symbol` now, in order units, as a
    /// TWAP start is gated on it (`OrderMinimum::required`); `contracts` is 1 where those units are
    /// contracts, else 0; `undefined` for an unknown market. A
    /// `frameFed` engine has no venue rows, so its minimum may be lower than the venue's.
    #[wasm_bindgen(js_name = sliceMinimum)]
    pub fn slice_minimum(
        &self,
        symbol: &str,
        market_order: bool,
        reduce_only: bool,
        slices: u32,
    ) -> Option<Vec<f64>> {
        let store = self.inner.store()?;
        let market = store.market(symbol)?;
        let kind = if market_order {
            OrderType::Market
        } else {
            OrderType::Limit
        };
        let minimum = self.inner.order_minimum(market, kind);
        let price = store.ticker(symbol).map_or(0.0, |ticker| ticker.last);
        Some(vec![
            minimum.step,
            minimum.required(market, price, reduce_only, slices),
            f64::from(u8::from(minimum.contracts)),
        ])
    }

    /// Algos are running or still shutting down.
    #[wasm_bindgen(js_name = algoRunning)]
    pub fn algo_running(&self) -> bool {
        self.algos.is_running()
    }
}

#[cfg(test)]
#[path = "algo_tests.rs"]
mod tests;
