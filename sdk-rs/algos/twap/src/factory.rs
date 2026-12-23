//! Runs one account's [`TwapBook`] on the shared algo runtime: `twap:*` ops
//! arrive through [`AlgoFactory`], timers run as one driver task, and effects
//! become engine commands, chaser calls and wire replies.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;

use safe_cex_algos::{AlgoCx, AlgoFactory};
use safe_cex_chaser::{ChaserBook, ChaserOptions, ClientIdMinter, cancels_lost_rows_by_symbol};
use safe_cex_engine::engine::Command;
use safe_cex_engine::error::{Outcome, VenueError};
use safe_cex_engine::model::{
    CancelOrderRef, OrderSide as EngineSide, OrderStatus, OrderType, PlaceOrderOpts,
};
use serde_json::{Value, json};
use tokio::sync::Notify;

use crate::{
    ChaserProgress, ChaserRequest, LimitSlice, OrderKind, OrderSide, SliceFailure, TickerQuote,
    TwapBook, TwapEffect, TwapEnv, TwapMarketView, TwapOptions, TwapOrderRequest, TwapOwner,
};

/// The account's chaser runtime, as TWAP slices use it.
pub trait TwapChasers {
    /// An `Err` refuses child admission before dispatch and is logged to the client.
    fn start_with_id(&self, cx: &AlgoCx, request: &ChaserRequest) -> Result<(), String>;
    fn progress(&self, chaser_id: &str) -> Option<ChaserProgress>;
    /// Stop further writes after an uncertain TWAP outcome; current and late orders stay.
    fn halt(&self, cx: &AlgoCx, chaser_id: &str);
    /// Stop the chaser and cancel its open order.
    fn remove(&self, cx: &AlgoCx, chaser_id: &str);
}

pub const TWAP_OPS: &[&str] = &[
    "twap:start",
    "twap:amend",
    "twap:resume",
    "twap:pause",
    "twap:stop",
    "twap:cleanup",
    "twap:state",
];

/// One account's TWAPs, bound to the account's context: the timer driver and
/// placements outlive the socket that sent an op. Before disposing the account
/// scope, the server calls [`TwapFactory::terminate_all`].
///
/// Clones share one book: box one into the `Registry` and hand another to a
/// typed caller such as the exec `twap` command.
#[derive(Clone)]
pub struct TwapFactory {
    inner: Rc<Inner>,
    captured_owner: Option<TwapOwner>,
}

type OwnerProvider = Rc<dyn Fn() -> TwapOwner>;

struct Inner {
    /// The account's context, never a socket's.
    cx: AlgoCx,
    book: RefCell<TwapBook>,
    chasers: Rc<dyn TwapChasers>,
    env: RefCell<CxEnv>,
    rescheduled: Notify,
    driver_started: Cell<bool>,
    client_ids: ClientIdMinter,
    /// Slice placements awaiting their answer, each of which may yet land, and
    /// slice cancels awaiting theirs: disposal waits for both.
    placing: Cell<usize>,
    placed: Notify,
    /// The TWAPs a disposal or nuke ended, each with that shutdown's own window: their
    /// slice cancels, even for a slice that lands later, expire when it closes,
    /// [`crate::CANCEL_BOUND_MS`] in. A TWAP started afterwards is in no window.
    shutdown: RefCell<HashMap<String, Rc<ShutdownWindow>>>,
    /// The last hosted nuke's window: a disposal closes it with its own.
    #[cfg(not(target_arch = "wasm32"))]
    nuke_window: RefCell<Option<Rc<ShutdownWindow>>>,
    owner_provider: RefCell<Option<OwnerProvider>>,
}

fn start_owner_change_error(dispatched: bool) -> VenueError {
    if dispatched {
        VenueError::new("The account connection changed while the TWAP was starting. Check your open orders before restarting it.")
            .outcome(Outcome::Unknown)
    } else {
        VenueError::new("The TWAP couldn’t start because the account connection changed")
            .outcome(Outcome::NotSent)
    }
}

impl TwapFactory {
    /// New TWAPs only; persisted restores require [`Self::with_owner`].
    pub fn new(account_name: &str, account_cx: AlgoCx, chasers: Rc<dyn TwapChasers>) -> Self {
        Self::from_book(TwapBook::new(account_name), account_cx, chasers)
    }

    /// The host supplies its authenticated owner/session, independently of restore data.
    pub fn with_owner(
        account_name: &str,
        owner: TwapOwner,
        account_cx: AlgoCx,
        chasers: Rc<dyn TwapChasers>,
    ) -> Self {
        Self::from_book(
            TwapBook::with_owner(account_name, owner),
            account_cx,
            chasers,
        )
    }

    /// Interim WASM compatibility for hosts not yet supplying an authenticated owner.
    pub fn with_legacy_restore(
        account_name: &str,
        account_cx: AlgoCx,
        chasers: Rc<dyn TwapChasers>,
    ) -> Self {
        Self::from_book(
            TwapBook::with_legacy_restore(account_name),
            account_cx,
            chasers,
        )
    }

    fn from_book(book: TwapBook, account_cx: AlgoCx, chasers: Rc<dyn TwapChasers>) -> Self {
        Self {
            captured_owner: None,
            inner: Rc::new(Inner {
                cx: account_cx,
                book: RefCell::new(book),
                chasers,
                env: RefCell::new(CxEnv::seeded()),
                rescheduled: Notify::new(),
                driver_started: Cell::new(false),
                client_ids: ClientIdMinter::default(),
                placing: Cell::new(0),
                placed: Notify::new(),
                shutdown: RefCell::new(HashMap::new()),
                #[cfg(not(target_arch = "wasm32"))]
                nuke_window: RefCell::new(None),
                owner_provider: RefCell::new(None),
            }),
        }
    }

    /// A shared host supplies its current authenticated binding, independent of queued data.
    pub fn guard_owner(self, owner: OwnerProvider) -> Self {
        self.inner.owner_provider.replace(Some(owner));
        self
    }

    /// Carry the current binding through a typed caller's deferred work.
    pub fn capture_owner(&self) -> Self {
        Self {
            inner: self.inner.clone(),
            captured_owner: self
                .captured_owner
                .clone()
                .or_else(|| self.inner.owner_snapshot()),
        }
    }

    fn owner_is_current(&self) -> bool {
        self.captured_owner
            .as_ref()
            .is_none_or(|owner| self.inner.owner_snapshot().as_ref() == Some(owner))
    }

    /// Preserve identity-based label remapping with the host's trusted generation.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn new_with_owner(
        account_name: &str,
        account_cx: AlgoCx,
        chasers: Rc<dyn TwapChasers>,
        owner: TwapOwner,
    ) -> Self {
        Self::from_book(
            TwapBook::new_with_owner(account_name, owner),
            account_cx,
            chasers,
        )
    }

    /// Stop every TWAP (`twap:stop` each) and send the final state; nothing is
    /// spawned. Chase slices are the chaser book's: await `ChaserBook::shutdown`
    /// before disposing the account scope.
    pub fn terminate_all(&self) {
        let window = Rc::new(ShutdownWindow::default());
        #[cfg(not(target_arch = "wasm32"))]
        let nuke = self.inner.nuke_window.borrow_mut().take();
        let closes = safe_cex_algos::executor::sleep_from_now(crate::CANCEL_BOUND_MS);
        self.inner.cx.spawn({
            let window = window.clone();
            async move {
                closes.await;
                window.close();
                #[cfg(not(target_arch = "wasm32"))]
                if let Some(nuke) = nuke {
                    nuke.close();
                }
            }
        });
        self.terminate_in(window);
    }

    /// Ends every TWAP; their slice cancels, late ones included, follow `window`.
    fn terminate_in(&self, window: Rc<ShutdownWindow>) {
        let ids = self.inner.book.borrow().entry_ids();
        let mut shutdown = self.inner.shutdown.borrow_mut();
        shutdown.retain(|id, _| ids.contains(id));
        for id in ids {
            shutdown.insert(id, window.clone());
        }
        drop(shutdown);
        let effects = self.inner.book.borrow_mut().terminate_all();
        Inner::run(&self.inner, &self.inner.cx, effects);
        self.inner.rescheduled.notify_one();
    }

    /// A nuke's first step: stop every running TWAP so it places no further
    /// slice, and return the ids it stopped. Its chase slices stop with the
    /// chaser book's `stop_for_nuke`; then await [`Self::placements_settled`].
    pub fn stop_for_nuke(&self) -> Vec<String> {
        let stopped = self.inner.book.borrow().running_ids();
        self.terminate_all();
        stopped
    }

    /// `stop_for_nuke` for a hosted nuke: every slice cancel goes through `cleanup`, which
    /// bounds it, so a slice that lands late still gets its cancel and its answer.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn stop_for_hosted_nuke(
        &self,
        cleanup: Rc<safe_cex_algos::cleanup::NukeCleanup>,
    ) -> Vec<String> {
        let stopped = self.inner.book.borrow().running_ids();
        let window = Rc::new(ShutdownWindow {
            cleanup: Some(cleanup),
            reducing: self.inner.book.borrow().reduce_only_ids(),
            ..ShutdownWindow::default()
        });
        *self.inner.nuke_window.borrow_mut() = Some(window.clone());
        self.terminate_in(window);
        stopped
    }

    /// Until no slice placement is on the wire, so a sweep sees what landed.
    pub async fn placements_settled(&self) {
        while self.inner.placing.get() > 0 {
            self.inner.placed.notified().await;
        }
    }

    /// A stopped row can still have a slice on the wire; hosts must await it.
    pub fn pending_placements(&self) -> usize {
        self.inner.placing.get()
    }

    /// Start a TWAP for a typed caller such as the exec `twap` command, with
    /// the same validation and effects as `twap:start`. Returns the new id.
    pub fn start(&self, options: TwapOptions) -> Result<String, VenueError> {
        if !self.owner_is_current() {
            return Err(start_owner_change_error(false));
        }
        let cx = &self.inner.cx;
        Inner::refresh_owner(&self.inner, cx);
        if self
            .captured_owner
            .as_ref()
            .is_some_and(|owner| self.inner.book.borrow().owner.as_ref() != Some(owner))
        {
            return Err(start_owner_change_error(false));
        }
        let owner = self.inner.book.borrow().owner.clone();
        let (started, effects, chaser_dispatched) = {
            let mut env = self.inner.env.borrow_mut();
            env.now = cx.now_ms();
            let view = CxView {
                cx,
                chasers: &*self.inner.chasers,
                client_ids: &self.inner.client_ids,
                chaser_dispatched: Cell::new(false),
            };
            let (started, effects) = self
                .inner
                .book
                .borrow_mut()
                .start(options, &mut *env, &view);
            (started, effects, view.chaser_dispatched.get())
        };
        let dispatched = Inner::run(&self.inner, cx, effects) || chaser_dispatched;
        Inner::refresh_owner(&self.inner, cx);
        if started.is_ok() && self.inner.book.borrow().owner != owner {
            return Err(start_owner_change_error(dispatched));
        }
        Inner::ensure_driver(&self.inner, cx);
        started.map_err(|message| VenueError::new(message).outcome(Outcome::NotSent))
    }

    /// `twap:stop` for a typed caller; false when no running TWAP has `id`.
    /// Its chase slices keep their own lifecycle in the chaser book, as in TS.
    pub fn stop(&self, id: &str) -> bool {
        if !self.owner_is_current() {
            return false;
        }
        let (found, effects) = self.inner.book.borrow_mut().stop(id);
        Inner::run(&self.inner, &self.inner.cx, effects);
        self.inner.rescheduled.notify_one();
        found
    }

    /// The store's `activeTWAPs` for `account_name`.
    pub fn active_twaps(&self, account_name: &str) -> Vec<Value> {
        if !self.owner_is_current() {
            return Vec::new();
        }
        Inner::refresh_owner(&self.inner, &self.inner.cx);
        self.inner.book.borrow().active_twaps(account_name)
    }

    /// The TWAP that owns a direct limit order, for `extra.isFromTwap`.
    pub fn order_owner(&self, account_name: &str, order_id: &str) -> Option<String> {
        self.inner
            .book
            .borrow()
            .order_owner(account_name, order_id)
            .map(str::to_owned)
    }
}

impl AlgoFactory for TwapFactory {
    fn ops(&self) -> &'static [&'static str] {
        TWAP_OPS
    }

    /// `_op_cx` is the sending socket's; TWAPs run on the account's context.
    fn handle(&self, op: &str, data: &str, _op_cx: &AlgoCx) -> Result<(), String> {
        let cx = &self.inner.cx;
        if op == "twap:amend" && cx.scope.is_disposed() {
            return Err("TWAP job is not amendable: its account is stopping".into());
        }
        Inner::refresh_owner(&self.inner, cx);
        let data: Value = serde_json::from_str(data).map_err(|error| format!("{op}: {error}"))?;
        // Refused as the op's error, not a logged effect, so a receipt reads notSent.
        #[cfg(feature = "options")]
        if op == "twap:start"
            && let Some(symbol) = data["activeMarket"]["symbol"].as_str()
            && cx.port.store().is_option(symbol)
        {
            return Err(safe_cex_algos::option_refusal("TWAP", symbol));
        }
        if op == "twap:amend" {
            let amendment = crate::TwapAmendment::parse(&data)?;
            let mut env = self.inner.env.borrow_mut();
            env.now = cx.now_ms();
            let view = CxView {
                cx,
                chasers: &*self.inner.chasers,
                client_ids: &self.inner.client_ids,
                chaser_dispatched: Cell::new(false),
            };
            let (result, effects) = self
                .inner
                .book
                .borrow_mut()
                .amend(amendment, &mut *env, &view);
            drop(env);
            Inner::run(&self.inner, cx, effects);
            Inner::ensure_driver(&self.inner, cx);
            return result;
        }
        let effects = {
            let mut env = self.inner.env.borrow_mut();
            env.now = cx.now_ms();
            let view = CxView {
                cx,
                chasers: &*self.inner.chasers,
                client_ids: &self.inner.client_ids,
                chaser_dispatched: Cell::new(false),
            };
            self.inner
                .book
                .borrow_mut()
                .handle(op, &data, &mut *env, &view)
        };
        Inner::run(&self.inner, cx, effects);
        Inner::ensure_driver(&self.inner, cx);
        Ok(())
    }
}

impl Inner {
    fn owner_snapshot(&self) -> Option<TwapOwner> {
        self.owner_provider.borrow().as_ref().map(|owner| owner())
    }

    fn refresh_owner(inner: &Rc<Self>, cx: &AlgoCx) -> bool {
        let Some(owner) = inner.owner_snapshot() else {
            return false;
        };
        let had_rows = inner.book.borrow().ids().next().is_some();
        let resting = inner.book.borrow().resting_slices();
        if !inner.book.borrow_mut().rebind_owner(Some(owner)) {
            return false;
        }
        if had_rows {
            // Another owner's writes are not ours to make: name its slices instead.
            let mut message = "TWAPs stopped because the account connection changed".to_owned();
            for (symbol, side, slices) in &resting {
                message.push_str(&format!(
                    ". TWAP {symbol}'s limit orders are still open: {}",
                    crate::describe_slices(*side, slices)
                ));
            }
            report(cx, &message);
        }
        cx.port.emit("twap:stateUpdate", "{}".into());
        inner.rescheduled.notify_one();
        true
    }

    fn remainder_settled(
        inner: &Rc<Self>,
        cx: &AlgoCx,
        twap_id: &str,
        index: usize,
        outcome: Result<Vec<String>, VenueError>,
    ) {
        let effects = inner
            .book
            .borrow_mut()
            .remainder_settled(twap_id, index, outcome);
        Self::run(inner, cx, effects);
        inner.rescheduled.notify_one();
    }

    fn ensure_driver(inner: &Rc<Self>, cx: &AlgoCx) {
        if inner.driver_started.replace(true) {
            // A restore after the driver started may hold slices that already ended.
            Self::observe_slices(inner, cx);
            inner.rescheduled.notify_one();
            return;
        }
        // Subscribed now, before any slice can fill, so no order frame is missed; a
        // restored TWAP's slices may already show ended.
        let mut changes = cx.port.subscribe();
        Self::observe_slices(inner, cx);
        let (watcher, watch_cx) = (inner.clone(), cx.clone());
        cx.spawn(async move {
            while let Some(change) = changes.recv().await {
                if change.orders || !change.fills.is_empty() {
                    Self::observe_slices(&watcher, &watch_cx);
                }
            }
        });
        let (inner, cx) = (inner.clone(), cx.clone());
        cx.clone().spawn(async move {
            loop {
                let due_at = inner.book.borrow().wake_at();
                match due_at {
                    None => inner.rescheduled.notified().await,
                    Some(due_at) => {
                        let wait = (due_at - cx.now_ms()).max(0.0);
                        let woken = safe_cex_algos::executor::timeout(
                            wait.ceil() as u64,
                            inner.rescheduled.notified(),
                        )
                        .await;
                        if woken.is_err() {
                            Self::wake(&inner, &cx, due_at);
                        }
                    }
                }
            }
        });
    }

    /// A frame applied: forget every slice order the store now shows filled or cancelled.
    /// Status, not summed fills: fill amounts are not in slice units on every venue, and
    /// a wrong sum would leave a live slice unmanaged. A snapshot may later drop the row.
    fn observe_slices(inner: &Rc<Self>, cx: &AlgoCx) {
        let ended: Vec<String> = {
            let store = cx.port.store();
            inner
                .book
                .borrow()
                .limit_order_ids()
                .into_iter()
                .filter(|id| store.order(id).is_some_and(ended))
                .collect()
        };
        if ended.is_empty() {
            return;
        }
        let effects = inner
            .book
            .borrow_mut()
            .forget_ended_orders(|id| ended.iter().any(|ended| ended == id));
        Self::run(inner, cx, effects);
    }

    /// The timer for `due_at` fired, so the book sees at least that time.
    fn wake(inner: &Rc<Self>, cx: &AlgoCx, due_at: f64) {
        if Self::refresh_owner(inner, cx) {
            return;
        }
        let effects = {
            let mut env = inner.env.borrow_mut();
            env.now = cx.now_ms().max(due_at);
            let view = CxView {
                cx,
                chasers: &*inner.chasers,
                client_ids: &inner.client_ids,
                chaser_dispatched: Cell::new(false),
            };
            inner.book.borrow_mut().wake(&mut *env, &view)
        };
        Self::run(inner, cx, effects);
    }

    fn run(inner: &Rc<Self>, cx: &AlgoCx, effects: Vec<TwapEffect>) -> bool {
        let mut dispatched = false;
        // Compared, not only refreshed: a nested run may have seen and reported the change.
        let owner = inner.owner_snapshot();
        let mut refused = Vec::new();
        let mut effects = effects.into_iter();
        while let Some(effect) = effects.next() {
            if Self::refresh_owner(inner, cx) | (inner.owner_snapshot() != owner) {
                // Not ours to cancel under the new owner: name the slices instead.
                for effect in std::iter::once(effect).chain(effects) {
                    if let TwapEffect::CancelSlices {
                        symbol,
                        side,
                        slices,
                        ..
                    } = effect
                    {
                        report(
                            cx,
                            &format!(
                                "TWAP {symbol}’s limit orders are still open: {}.",
                                crate::describe_slices(side, &slices)
                            ),
                        );
                    }
                }
                Self::settle_refused(inner, cx, refused);
                return dispatched;
            }
            match effect {
                TwapEffect::Outcome { twap_id, error } => {
                    let elements = error.elements.as_deref().map(|elements| &elements[..]);
                    let unknown = elements.map_or(
                        0,
                        |rows: &[safe_cex_engine::write_plan::ElementOutcome]| {
                            rows.iter()
                                .filter(|row| {
                                    matches!(
                                        row.result,
                                        safe_cex_engine::write_plan::ElementResult::Unknown { .. }
                                    )
                                })
                                .count()
                        },
                    );
                    cx.port.emit(
                        "twap:outcome",
                        json!({ "id": twap_id, "error": error }).to_string(),
                    );
                    cx.port.emit("telemetry", json!({ "kind": "twap.unknown_outcome", "twapId": twap_id, "outcome": "unknown", "unknown": unknown, "error": error }).to_string());
                }
                TwapEffect::HaltChaser { chaser_id } => inner.chasers.halt(cx, &chaser_id),
                TwapEffect::PlaceOrder {
                    twap_id,
                    settle_token,
                    element_index,
                    request,
                } => {
                    dispatched |= Self::place(
                        inner,
                        cx,
                        twap_id,
                        settle_token,
                        element_index,
                        &request,
                        &mut refused,
                    );
                }
                TwapEffect::RemoveChaser { chaser_id, .. } => inner.chasers.remove(cx, &chaser_id),
                TwapEffect::CancelSlices {
                    twap_id,
                    symbol,
                    side,
                    slices,
                } => Self::cancel_slices(inner, cx, &twap_id, &symbol, side, slices),
                TwapEffect::Log { message } => report(cx, &message),
                TwapEffect::StateUpdate { data } => {
                    cx.port.emit("twap:stateUpdate", data.to_string())
                }
                TwapEffect::Diagnostic { message } => eprintln!("[TWAP] {message}"),
                TwapEffect::Ended {
                    twap_id,
                    end,
                    orders_executed,
                    orders_count,
                } => cx.port.emit(
                    "twap:complete",
                    json!({
                        "id": twap_id,
                        "end": end,
                        "ordersExecuted": orders_executed,
                        "ordersCount": orders_count,
                    })
                    .to_string(),
                ),
            }
        }
        Self::settle_refused(inner, cx, refused);
        dispatched
    }

    /// Settled once the batch has emitted everything: a settlement inside it would be
    /// followed by the batch's older running snapshot, republishing a finished TWAP.
    fn settle_refused(inner: &Rc<Self>, cx: &AlgoCx, refused: Vec<RefusedPlacement>) {
        for refusal in refused {
            let failure = VenueError::new(refusal.message).outcome(Outcome::NotSent);
            match refusal.settle_token {
                Some(token) => Self::settled(inner, cx, &refusal.twap_id, token, Err(failure)),
                None => Self::remainder_settled(
                    inner,
                    cx,
                    &refusal.twap_id,
                    refusal.element_index,
                    Err(failure),
                ),
            }
        }
    }

    fn place(
        inner: &Rc<Self>,
        cx: &AlgoCx,
        twap_id: String,
        settle_token: Option<u64>,
        element_index: usize,
        request: &TwapOrderRequest,
        refused: &mut Vec<RefusedPlacement>,
    ) -> bool {
        // A limit slice was quoted from the stored price; an old one is read again first.
        #[cfg(feature = "ticker-interest")]
        if request.price.is_some() && cx.port.store().is_stale(&request.symbol) {
            Self::place_requoted(inner, cx, twap_id, settle_token, element_index, request);
            return true;
        }
        Self::send(
            inner,
            cx,
            twap_id,
            settle_token,
            element_index,
            request,
            refused,
        )
    }

    #[cfg(feature = "ticker-interest")]
    fn place_requoted(
        inner: &Rc<Self>,
        cx: &AlgoCx,
        twap_id: String,
        settle_token: Option<u64>,
        element_index: usize,
        request: &TwapOrderRequest,
    ) {
        let owner = inner.owner_snapshot();
        inner.placing.set(inner.placing.get() + 1);
        let (inner, cx, mut request) = (inner.clone(), cx.clone(), request.clone());
        cx.clone().spawn(async move {
            let quoted = Self::requote(&inner, &cx, &twap_id, settle_token, &mut request).await;
            let mut refused = Vec::new();
            if owner != inner.owner_snapshot() {
                Self::refresh_owner(&inner, &cx);
            } else if let Err(message) = quoted {
                refused.push(RefusedPlacement {
                    twap_id,
                    settle_token,
                    element_index,
                    message,
                });
            } else {
                Self::send(
                    &inner,
                    &cx,
                    twap_id,
                    settle_token,
                    element_index,
                    &request,
                    &mut refused,
                );
            }
            inner.placing.set(inner.placing.get() - 1);
            inner.placed.notify_waiters();
            Self::settle_refused(&inner, &cx, refused);
        });
    }

    /// Reads the slice's old price and quotes it again. An error is why it is not sent.
    #[cfg(feature = "ticker-interest")]
    async fn requote(
        inner: &Rc<Self>,
        cx: &AlgoCx,
        twap_id: &str,
        settle_token: Option<u64>,
        request: &mut TwapOrderRequest,
    ) -> Result<(), String> {
        let owner = inner.owner_snapshot();
        loop {
            let read = cx.fresh_price(&request.symbol).await;
            read.map_err(|error| error.message)?;
            // Paused meanwhile: the slice waits for the resume, and is then quoted again.
            let paused = || inner.book.borrow().is_paused(twap_id);
            if !paused() {
                break;
            }
            while paused() {
                if owner != inner.owner_snapshot() {
                    return Err("The TWAP stopped before this slice was sent".into());
                }
                cx.sleep_ms(PAUSE_POLL_MS).await;
            }
        }
        let quote = crate::instance::slice_quote(ticker_quote(cx, &request.symbol), request.side);
        request.price = Some(quote.ok_or("The current price isn’t available")?);
        if let (Some(token), Some(price)) = (settle_token, request.price) {
            // The new price is published first, so a restore names what was really sent.
            let requoted = inner.book.borrow_mut().requoted(twap_id, token, price);
            let effects = requoted.ok_or("The TWAP stopped before this slice was sent")?;
            Self::run(inner, cx, effects);
        }
        Ok(())
    }

    fn send(
        inner: &Rc<Self>,
        cx: &AlgoCx,
        twap_id: String,
        settle_token: Option<u64>,
        element_index: usize,
        request: &TwapOrderRequest,
        refused: &mut Vec<RefusedPlacement>,
    ) -> bool {
        let command = match place_command(cx, request) {
            Ok(command) => command,
            Err(message) => {
                refused.push(RefusedPlacement {
                    twap_id,
                    settle_token,
                    element_index,
                    message,
                });
                return false;
            }
        };
        let owner = inner.owner_snapshot();
        let future = cx.port.command(command);
        inner.placing.set(inner.placing.get() + 1);
        let (inner, task_cx, request) = (inner.clone(), cx.clone(), request.clone());
        cx.spawn(async move {
            let outcome = placement_outcome(future.await);
            inner.placing.set(inner.placing.get() - 1);
            inner.placed.notify_waiters();
            if owner != inner.owner_snapshot() {
                Self::refresh_owner(&inner, &task_cx);
                report_orphaned_limit(&task_cx, &request, &outcome);
                return;
            }
            #[cfg(not(target_arch = "wasm32"))]
            inner.note_unconfirmed_slice(&twap_id, &request, &outcome);
            #[cfg(not(target_arch = "wasm32"))]
            if let Ok(ids) = &outcome {
                task_cx.port.emit(
                    "algo:orders",
                    json!({"id": twap_id, "orderIds": ids}).to_string(),
                );
            }
            match (settle_token, outcome) {
                (Some(token), outcome) => Self::settled(&inner, &task_cx, &twap_id, token, outcome),
                (None, outcome) => {
                    Self::remainder_settled(&inner, &task_cx, &twap_id, element_index, outcome)
                }
            }
        });
        true
    }

    /// A limit slice a hosted nuke waited for, whose placement the exchange never confirmed.
    #[cfg(not(target_arch = "wasm32"))]
    fn note_unconfirmed_slice(
        &self,
        twap_id: &str,
        request: &TwapOrderRequest,
        outcome: &Result<Vec<String>, SliceFailure>,
    ) {
        let shutdown = self.shutdown.borrow();
        let cleanup = shutdown
            .get(twap_id)
            .and_then(|window| window.cleanup.as_ref());
        if let (Some(cleanup), OrderKind::Limit, Err(failure)) = (cleanup, request.kind, outcome)
            && !crate::known_refusal(failure)
        {
            // An ID the failure did name gets its own cancel.
            cleanup.note_left_open(&request.symbol, None);
        }
    }

    /// Cancel every slice not known to have ended. Rows the store lists go in one cancel in
    /// the venue's form; a lost row goes alone, by symbol, because a by-id cancel naming it
    /// is refused whole (Binance, Bybit, Hyperliquid, OKX) and would strand the rest. No
    /// refusal proves an order gone (a venue's not-found code is `Satisfied(Cancel)` and
    /// succeeds), so every order left uncancelled is told, per element. Bounded; never resent.
    fn cancel_slices(
        inner: &Rc<Self>,
        cx: &AlgoCx,
        twap_id: &str,
        symbol: &str,
        side: OrderSide,
        slices: Vec<LimitSlice>,
    ) {
        let (mut listed, mut lost) = (Vec::new(), Vec::new());
        {
            let store = cx.port.store();
            for slice in &slices {
                for id in &slice.order_ids {
                    let row = LimitSlice {
                        order_ids: vec![id.clone()],
                        ..slice.clone()
                    };
                    match store.order(id) {
                        Some(order) if ended(order) => {}
                        Some(_) => listed.push(row),
                        None => lost.push(row),
                    }
                }
            }
        }
        let capabilities = cx.port.capabilities();
        let lost_by_symbol = cancels_lost_rows_by_symbol(&cx.port.store().venue);
        for (sent, is_lost) in [(listed, false), (lost, true)] {
            if sent.is_empty() {
                continue;
            }
            let by_symbol = is_lost && lost_by_symbol;
            let orders: Vec<CancelOrderRef> = sent
                .iter()
                .flat_map(|slice| &slice.order_ids)
                .map(|id| CancelOrderRef {
                    id: id.clone(),
                    symbol: symbol.to_owned(),
                })
                .collect();
            let build = move |command, orders| {
                if by_symbol {
                    Command::CancelOrdersWithSymbols {
                        command,
                        orders,
                        own_orders: true,
                    }
                } else {
                    safe_cex_algos::cancel_command(&capabilities, command, orders)
                }
            };
            let shutdown = inner.shutdown.borrow().get(twap_id).cloned();
            #[cfg(not(target_arch = "wasm32"))]
            let cleanup = shutdown.as_ref().and_then(|window| window.cleanup.clone());
            let batch = CancelBatch {
                symbol: symbol.to_owned(),
                side,
                slices: sent,
                lost: is_lost,
                #[cfg(not(target_arch = "wasm32"))]
                cleanup: cleanup.clone(),
            };
            #[cfg(not(target_arch = "wasm32"))]
            if let Some(cleanup) = cleanup {
                let reduces = shutdown
                    .as_ref()
                    .is_some_and(|window| window.reducing.contains(twap_id))
                    .then(|| symbol.to_owned());
                let port = cx.port.clone();
                let answer = before_closing(shutdown, async move {
                    let resting = || {
                        let store = port.store();
                        !orders
                            .iter()
                            .all(|order| store.order(&order.id).is_some_and(ended))
                    };
                    let build = |command| build(command, orders.clone());
                    cleanup
                        .cancel(crate::CANCEL_BOUND_MS, reduces.as_deref(), resting, build)
                        .await
                });
                Self::send_cancel(inner, cx, batch, answer);
                continue;
            }
            let cancel = cx.port.command(build(cx.port.next_command_id(), orders));
            let answer = before_closing(shutdown, cancel);
            Self::send_cancel(inner, cx, batch, async {
                safe_cex_algos::executor::timeout(crate::CANCEL_BOUND_MS, answer)
                    .await
                    .ok()
                    .flatten()
            });
        }
    }

    /// A lost row's refusal is unconfirmed, never a definite failure: only the venue saw it.
    fn send_cancel(
        inner: &Rc<Self>,
        cx: &AlgoCx,
        batch: CancelBatch,
        answer: impl Future<Output = Option<Result<String, VenueError>>> + 'static,
    ) {
        inner.placing.set(inner.placing.get() + 1);
        let (inner, task_cx) = (inner.clone(), cx.clone());
        cx.spawn(async move {
            let CancelBatch {
                symbol,
                side,
                slices: sent,
                lost,
                #[cfg(not(target_arch = "wasm32"))]
                cleanup,
            } = batch;
            let result = answer.await.unwrap_or_else(|| {
                Err(VenueError::new("The cancel got no answer").outcome(Outcome::Unknown))
            });
            inner.placing.set(inner.placing.get() - 1);
            inner.placed.notify_waiters();
            let Err(error) = result else {
                return;
            };
            let (mut refused, mut unknown) = uncancelled(&error, sent);
            // Seen ending while its cancel was out: nothing is left to tell.
            {
                let store = task_cx.port.store();
                let open = |slice: &LimitSlice| !store.order(&slice.order_ids[0]).is_some_and(ended);
                refused.retain(open);
                unknown.retain(open);
            }
            #[cfg(not(target_arch = "wasm32"))]
            if let Some(cleanup) = cleanup {
                for id in refused.iter().chain(&unknown).flat_map(|slice| &slice.order_ids) {
                    cleanup.note_left_open(&symbol, Some(id));
                }
            }
            if lost {
                unknown.append(&mut refused);
            }
            if !refused.is_empty() {
                report(
                    &task_cx,
                    &format!(
                        "TWAP {symbol} couldn’t cancel its limit orders: {}. {}",
                        crate::describe_slices(side, &refused),
                        error.message
                    ),
                );
            }
            if !unknown.is_empty() {
                report(
                    &task_cx,
                    &format!(
                        "We couldn’t confirm TWAP {symbol}’s limit orders were cancelled: {}. Check your open orders before trying again.",
                        crate::describe_slices(side, &unknown)
                    ),
                );
            }
        });
    }

    fn settled(
        inner: &Rc<Self>,
        cx: &AlgoCx,
        twap_id: &str,
        token: u64,
        outcome: Result<Vec<String>, SliceFailure>,
    ) {
        let effects = {
            let mut env = inner.env.borrow_mut();
            env.now = cx.now_ms();
            inner
                .book
                .borrow_mut()
                .placement_settled(twap_id, token, outcome, &mut *env)
        };
        Self::run(inner, cx, effects);
        // Its fill frame may have come before this answer, while the id was unknown.
        Self::observe_slices(inner, cx);
        inner.rescheduled.notify_one();
    }
}

/// Limit slices going out in one cancel.
struct CancelBatch {
    symbol: String,
    side: OrderSide,
    slices: Vec<LimitSlice>,
    /// The store has no row for them.
    lost: bool,
    #[cfg(not(target_arch = "wasm32"))]
    cleanup: Option<Rc<safe_cex_algos::cleanup::NukeCleanup>>,
}

/// A placement refused before sending, settled notSent after its effect batch.
struct RefusedPlacement {
    twap_id: String,
    settle_token: Option<u64>,
    element_index: usize,
    message: String,
}

/// Preserve fully known refusals and their native partial-placement facts.
/// Unreadable identities or unresolved outcomes remain execution uncertainty.
pub fn placement_outcome(result: Result<String, VenueError>) -> Result<Vec<String>, SliceFailure> {
    match result {
        Ok(result) => serde_json::from_str::<Vec<String>>(&result)
            .map_err(|_| crate::unknown_outcome(VenueError::new("unreadable order identities"))),
        Err(error) if crate::known_refusal(&error) => Err(error),
        Err(error) => Err(crate::unknown_outcome(error)),
    }
}

fn place_command(cx: &AlgoCx, request: &TwapOrderRequest) -> Result<Command, String> {
    // Every slice and remainder: an option list loaded after start or restore
    // still stops a market or limit slice from going out (a notSent refusal).
    #[cfg(feature = "options")]
    if cx.port.store().is_option(&request.symbol) {
        return Err(safe_cex_algos::option_refusal("TWAP", &request.symbol));
    }
    let mut opts = json!({
        "symbol": request.symbol,
        "type": match request.kind {
            OrderKind::Limit => "limit",
            OrderKind::Market => "market",
        },
        "side": request.side,
        "amount": request.amount,
        "price": request.price,
        "reduceOnly": request.reduce_only,
    });
    // The engine refuses a null caller id; an absent one mints its own.
    if let Some(id) = &request.client_order_id {
        opts["clientOrderId"] = json!(id);
    }
    let opts: PlaceOrderOpts = serde_json::from_value(opts).map_err(|error| error.to_string())?;
    Ok(Command::PlaceOrders {
        command: cx.port.next_command_id(),
        orders: vec![opts],
    })
}

fn ticker_quote(cx: &AlgoCx, symbol: &str) -> Option<TickerQuote> {
    let store = cx.port.store();
    store.tickers.get(symbol).map(|ticker| TickerQuote {
        bid: Some(ticker.bid),
        ask: Some(ticker.ask),
        last: Some(ticker.last),
    })
}

struct CxView<'a> {
    cx: &'a AlgoCx,
    chasers: &'a dyn TwapChasers,
    client_ids: &'a ClientIdMinter,
    chaser_dispatched: Cell<bool>,
}

impl TwapMarketView for CxView<'_> {
    fn ticker(&self, symbol: &str) -> Option<TickerQuote> {
        ticker_quote(self.cx, symbol)
    }

    fn chaser(&self, chaser_id: &str) -> Option<ChaserProgress> {
        self.chasers.progress(chaser_id)
    }

    fn start_chaser(&self, request: &ChaserRequest) -> Result<(), String> {
        self.chasers.start_with_id(self.cx, request)?;
        self.chaser_dispatched.set(true);
        Ok(())
    }

    #[cfg(feature = "options")]
    fn is_option(&self, symbol: &str) -> bool {
        self.cx.port.store().is_option(symbol)
    }

    fn amount_rules(
        &self,
        symbol: &str,
        kind: OrderKind,
        reduce_only: bool,
        slices: u32,
    ) -> Option<(f64, f64)> {
        let store = self.cx.port.store();
        let market = store.markets.get(symbol)?;
        // The venue's own minimum, in order units: OKX, BloFin and MEXC count
        // contracts, and Binance holds market orders to MARKET_LOT_SIZE.
        let kind = match kind {
            OrderKind::Limit => OrderType::Limit,
            OrderKind::Market => OrderType::Market,
        };
        let minimum = store.order_minimums.get(symbol).map_or_else(
            || safe_cex_engine::order_minimum::OrderMinimum::of_market(market),
            |minimums| minimums.of_kind(kind),
        );
        let price = store.tickers.get(symbol).map_or(0.0, |ticker| ticker.last);
        Some((
            minimum.step,
            minimum.required(market, price, reduce_only, slices),
        ))
    }

    /// As the chaser's: only the account's markets, never an order the venue would split.
    fn client_order_id(&self, request: &TwapOrderRequest) -> Option<String> {
        let store = self.cx.port.store();
        let market = store.markets.get(&request.symbol)?;
        let max = market.limits.amount.max;
        if max > 0.0 && request.amount > max {
            return None;
        }
        self.client_ids.mint(&store.venue)
    }
}

/// `Date.now()`, `Math.random()` and `nanoid()` for the server.
struct CxEnv {
    now: f64,
    state: u64,
}

/// How often a slice whose TWAP was paused during its price read looks for the resume.
#[cfg(feature = "ticker-interest")]
const PAUSE_POLL_MS: u64 = 250;

const NANOID_ALPHABET: &[u8] = b"useandom-26T198340PX75pxJACKVERYMINDBUSHWOLF_GQZbfghjklqvwyzrict";

impl CxEnv {
    fn seeded() -> Self {
        use std::hash::{BuildHasher, RandomState};
        Self {
            now: 0.0,
            state: RandomState::new().hash_one(0u8) | 1,
        }
    }

    /// xorshift64*: sizing jitter and ids, not secrets.
    fn next(&mut self) -> u64 {
        self.state ^= self.state >> 12;
        self.state ^= self.state << 25;
        self.state ^= self.state >> 27;
        self.state.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
}

impl TwapEnv for CxEnv {
    fn now_ms(&self) -> f64 {
        self.now
    }

    fn random_unit(&mut self) -> f64 {
        (self.next() >> 11) as f64 / (1u64 << 53) as f64
    }

    fn new_id(&mut self) -> String {
        (0..21)
            .map(|_| NANOID_ALPHABET[(self.next() >> 58) as usize] as char)
            .collect()
    }
}

/// The account's chaser book, shared with the `chaser:*` ops: pass
/// `ChaserFactory::book()` and register that same `ChaserFactory`.
impl TwapChasers for Rc<ChaserBook> {
    fn halt(&self, _cx: &AlgoCx, id: &str) {
        ChaserBook::halt_keep_order(self, id);
    }

    fn start_with_id(&self, _cx: &AlgoCx, request: &ChaserRequest) -> Result<(), String> {
        // TS slices pass no origin, account or terminate rule, and the chaser
        // ignores `delay`.
        let options = ChaserOptions {
            symbol: request.symbol.clone(),
            size: request.size,
            side: match request.side {
                OrderSide::Buy => EngineSide::Buy,
                OrderSide::Sell => EngineSide::Sell,
            },
            max_attempts: f64::from(request.max_attempts),
            reduce_only: Some(request.reduce_only),
            origin: None,
            account_name: None,
            terminate: None,
            client_id: None,
            twap_id: Some(request.twap_id.clone()),
        };
        ChaserBook::start_with_id(self, request.id.clone(), options)
    }

    fn progress(&self, chaser_id: &str) -> Option<ChaserProgress> {
        ChaserBook::progress(self, chaser_id).map(|progress| ChaserProgress {
            remaining_size: progress.remaining_size,
            stopped: progress.stopped,
            ended: progress.ended,
            order_may_be_open: progress.order_may_be_open,
        })
    }

    fn remove(&self, _cx: &AlgoCx, chaser_id: &str) {
        ChaserBook::remove(self, chaser_id);
    }
}

/// `answer`, or `None` once its TWAP's shutdown window closes first.
async fn before_closing<T>(
    shutdown: Option<Rc<ShutdownWindow>>,
    answer: impl Future<Output = T>,
) -> Option<T> {
    let closed = async {
        match shutdown {
            Some(window) => window.closed().await,
            None => std::future::pending().await,
        }
    };
    let (mut answer, mut closed) = (std::pin::pin!(answer), std::pin::pin!(closed));
    std::future::poll_fn(|poll_cx| {
        if let std::task::Poll::Ready(result) = answer.as_mut().poll(poll_cx) {
            return std::task::Poll::Ready(Some(result));
        }
        closed.as_mut().poll(poll_cx).map(|()| None)
    })
    .await
}

/// Disposal's or a nuke's window for slice cancels to answer before the host disposes.
#[derive(Default)]
struct ShutdownWindow {
    /// A hosted nuke's cancels, bounded there; its window closes only with a disposal's.
    #[cfg(not(target_arch = "wasm32"))]
    cleanup: Option<Rc<safe_cex_algos::cleanup::NukeCleanup>>,
    /// The nuked TWAPs that could only reduce a position.
    #[cfg(not(target_arch = "wasm32"))]
    reducing: std::collections::HashSet<String>,
    closed: Cell<bool>,
    closing: Notify,
}

impl ShutdownWindow {
    fn close(&self) {
        self.closed.set(true);
        self.closing.notify_waiters();
    }

    async fn closed(&self) {
        while !self.closed.get() {
            self.closing.notified().await;
        }
    }
}

/// Filled or cancelled: a slice order nothing is left to do for.
fn ended(order: &safe_cex_engine::model::Order) -> bool {
    matches!(order.status, OrderStatus::Closed | OrderStatus::Canceled)
}

/// The orders, one per slice row in the order sent, that a failed cancel did not
/// cancel: refused, or not known either way. An element row decides its own order;
/// without one the aggregate does.
fn uncancelled(error: &VenueError, sent: Vec<LimitSlice>) -> (Vec<LimitSlice>, Vec<LimitSlice>) {
    use safe_cex_engine::write_plan::ElementResult;
    let rows = error.elements.as_deref();
    let (mut refused, mut unknown) = (Vec::new(), Vec::new());
    for (index, slice) in sent.into_iter().enumerate() {
        let row = rows.and_then(|rows| rows.iter().find(|row| row.element.index == index));
        match row.map(|row| &row.result) {
            Some(ElementResult::Placed { .. } | ElementResult::Applied { .. }) => {}
            Some(ElementResult::NotSent { error: Some(error) })
                if crate::has_unknown_outcome(error) =>
            {
                unknown.push(slice)
            }
            Some(ElementResult::NotSent { .. }) => refused.push(slice),
            Some(ElementResult::Unknown { .. }) => unknown.push(slice),
            None if crate::known_refusal(error) => refused.push(slice),
            None => unknown.push(slice),
        }
    }
    (refused, unknown)
}

/// A limit slice that answered after the account connection changed belongs to no
/// TWAP and may not be cancelled under the new owner: name it, or say it is unknown.
fn report_orphaned_limit(
    cx: &AlgoCx,
    request: &TwapOrderRequest,
    outcome: &Result<Vec<String>, SliceFailure>,
) {
    let (OrderKind::Limit, Some(price)) = (request.kind, request.price) else {
        return;
    };
    let ids = match outcome {
        Ok(ids) => ids.clone(),
        Err(failure) => crate::retained_order_ids(failure),
    };
    let symbol = &request.symbol;
    let unresolved = outcome
        .as_ref()
        .is_err_and(|failure| !crate::known_refusal(failure));
    let message = if !ids.is_empty() {
        let slice = LimitSlice {
            order_ids: ids,
            price,
            size: request.amount,
        };
        let rest = if unresolved {
            " The rest of it couldn’t be confirmed. Check your open orders before trying again."
        } else {
            ""
        };
        format!(
            "TWAP {symbol}’s limit order placed as the account connection changed is still open: {}.{rest}",
            crate::describe_slices(request.side, &[slice])
        )
    } else if unresolved {
        format!(
            "We couldn’t confirm whether TWAP {symbol}’s {} {} limit order at {price} was placed as the account connection changed. Check your open orders before trying again.",
            match request.side {
                OrderSide::Buy => "buy",
                OrderSide::Sell => "sell",
            },
            request.amount
        )
    } else {
        return;
    };
    report(cx, &message);
}

/// A TWAP error the user must see: the `error` op is what the web toasts.
/// TS used `log` (`LogSeverity.Error`), which reaches only the exchange log.
fn report(cx: &AlgoCx, message: &str) {
    cx.port.emit("error", json!(message).to_string());
}
