use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::rc::Rc;

use safe_cex_algos::executor::Instant;
use safe_cex_algos::{AlgoCx, AlgoStore, Change};
use safe_cex_engine::engine::{Command, Query};
use safe_cex_engine::error::ErrorCause;
use safe_cex_engine::error::{ErrorKind, Outcome, VenueError};
use safe_cex_engine::model::{
    CancelOrderRef, Order, OrderSide, OrderStatus, PlaceOrderOpts, RejectReason,
};
use serde::Deserialize;

use crate::chase::{
    ActiveChaser, Chase, ChaserComplete, ChaserOptions, Dirty, adjust, placement_filled,
};
use crate::client_id::ClientIdMinter;

pub const KEPT_ORDER_STOP_REASON: &str = "User cancelled, kept order in book";
pub const UNCONFIRMED_ORDER_STOP_REASON: &str = "Could not confirm order placement";

const PRICE_CHECK_MIN_INTERVAL_MS: u64 = 50;
/// After a send whose outcome is unknown.
const LOST_PLACEMENT_CHECKS_MS: [u64; 4] = [1_000, 2_000, 4_000, 8_000];
/// A stop's cancel goes on through a network or signing outage this long: past
/// the 60 s a reconnect can take, up to a laptop waking from a short sleep.
const CANCEL_RETRY_BOUND_MS: u64 = 600_000;
const CANCEL_RETRY_MIN_MS: u64 = 1_000;
const CANCEL_RETRY_MAX_MS: u64 = 10_000;
/// A cancel or fills read sent into a link that died with no answer can hang
/// for minutes; past this a cancel is tried again and fills count as unread.
/// Longer than a hosted sign's 15 s, so an offline signer is reported as that.
pub const ANSWER_BOUND_MS: u64 = 16_000;
/// A chase with no ticker change this long says so: it cannot re-quote without one.
const NO_MARKET_DATA_MS: u64 = 30_000;
/// How long live updates may be missing before a chase that opens says it waits (TEAL-1517).
#[cfg(not(target_arch = "wasm32"))]
const NO_ACCOUNT_UPDATES_S: u32 = 30;
/// A venue drops a post-only order this soon after it lands. What goes later, somebody cancelled.
#[cfg(not(target_arch = "wasm32"))]
const DROPPED_ON_LANDING_MS: u128 = 3_000;
/// How often a chase with no order out asks whether the price is current again.
#[cfg(not(target_arch = "wasm32"))]
const PRICE_POLL_MS: u64 = 250;
/// A fills read that failed for a passing reason waits this long, then twice as long.
const FILLS_RETRY_MIN_MS: u64 = 1_000;
/// Ended chases remembered for `progress`, more than can wait on a slice timeout at once.
const ENDED_KEPT: usize = 256;
/// How an order whose cancel was retried ended.
enum Settled {
    Filled(f64),
    /// Cancelled, after filling this much.
    Cancelled(f64),
    FillsUnread,
}

/// Opens the warning that a stop's cancel is being retried.
const RETRYING: &str = "Chaser stopped, but ";
/// Open the message that ends a stop's cancel, retried or not.
// Retained notices can use the previous wording until every client reconnects.
const SETTLED: [&str; 3] = [
    "Chaser stopped: ",
    "Chaser could not cancel ",
    "Chase couldn’t confirm cancellation of ",
];

/// The order a stop's retrying warning names, for a host that keeps warnings.
pub fn retrying_order(message: &str) -> Option<&str> {
    message.strip_prefix(RETRYING)?;
    named_orders(message).into_iter().next()
}

/// The orders a message ending a stop's cancel names: a kept retrying
/// warning for one of them is superseded.
pub fn settled_orders(message: &str) -> Vec<&str> {
    if SETTLED.iter().any(|prefix| message.starts_with(prefix)) {
        named_orders(message)
    } else {
        Vec::new()
    }
}

fn named_orders(message: &str) -> Vec<&str> {
    let Some((_, rest)) = message.split_once(" order ") else {
        return Vec::new();
    };
    // "o1 is ...", "o1: ..." or a list "o1, o2: ...".
    let mut ids = Vec::new();
    for word in rest.split(' ') {
        match word.strip_suffix(',') {
            Some(id) => ids.push(id),
            None => {
                ids.push(word.trim_end_matches(':'));
                break;
            }
        }
    }
    ids.retain(|id| !id.is_empty());
    ids
}

/// Close All walks positions only, so it never reaches a stranded chase order.
const CANCEL_WAY_OUT: &str = "Cancel it from your open orders.";
/// Each chase runs its own supervisor, price checks and REST reconciles.
pub const MAX_CHASES_PER_ACCOUNT: usize = 50;
const MISSING_ORDER_CONFIRMATIONS: u32 = 2;
/// Freeze cancel+replace while partial fills land: a cancel racing an
/// in-flight fill makes the replacement overfill the target.
const HOLD_STEADY_AFTER_PARTIAL_FILL_MS: u128 = 1000;
const SETTLE_AFTER_PLACEMENT_MS: u64 = 1000;
/// Venues whose order rows lag or vanish, so fills are tracked by event and
/// reconciled over REST before any replacement.
const FILL_TRACKED_VENUES: [&str; 3] = ["hyperliquid", "grvt", "bybitdemo"];
/// Their engines mark a row cancelled on "unknown order" (-2011), which a filled
/// order also answers, so only the venue's fills tell. An order id read here
/// takes no time bound: the order id alone selects the rows.
fn cancel_answer_hides_fills(venue: &str) -> bool {
    venue.starts_with("binance") || venue == "asterdex"
}
/// Venues whose engines plan a symbol-routed cancel of an order they hold no row for,
/// naming only that id (Phemex refuses one in hedge mode, its position side unknown).
/// Elsewhere it goes by id: Paradex cancels that; OKX refuses it unsent, so the
/// order is reported, never cancelled.
pub fn cancels_lost_rows_by_symbol(venue: &str) -> bool {
    venue.starts_with("bybit")
        || venue.starts_with("hyperliquid")
        || venue.starts_with("bitget")
        || venue.starts_with("binance")
        || matches!(
            venue,
            "hyrotrader" | "txflow" | "krakenspot" | "polymarket" | "grvt" | "phemex"
        )
}
/// Venues whose order amounts are lots; their fills read in base units.
fn amounts_in_lots(venue: &str) -> bool {
    matches!(venue, "kucoin" | "mexc" | "blofin" | "okx" | "bitrue")
}
/// How long a row may trail its cancel's answer (Phemex acks `Init`) before fills are read.
const ROW_CLOSE_WAIT_MS: u64 = 1_000;
const ROW_CLOSE_POLL_MS: u64 = 100;
/// The most orders one message names; a long chase can hold hundreds.
const UNREAD_ORDERS_NAMED: usize = 10;
/// Fills are read from this long before the chase started, for clock skew.
const FILLS_FROM_MARGIN_MS: f64 = 60_000.0;

/// Progress of one chase, for TWAP slices.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Progress {
    pub remaining_size: f64,
    pub stopped: bool,
    /// Finished: nothing of this chase is still working.
    pub ended: bool,
    /// A placement or cancellation has not proved whether an order remains open, or a finished
    /// chase could not read how much of one filled: its remaining size must not be placed.
    pub order_may_be_open: bool,
    /// It stopped because the account's setup refuses every order.
    pub account_refused: bool,
}

/// The chases of one account: the TS `ChaserOrderManager`.
pub struct ChaserBook {
    cx: AlgoCx,
    chases: RefCell<Vec<Rc<Chase>>>,
    /// Finished chases with an order that landed after they let go, kept for a later nuke.
    left_resting: RefCell<Vec<Rc<Chase>>>,
    /// How recent chases ended, for a caller that waits on one (a TWAP slice).
    ended: RefCell<VecDeque<(String, Progress)>>,
    client_ids: ClientIdMinter,
    next_id: Cell<u64>,
}

/// Worth trying again: the request never reached a verdict from the venue.
/// A COSIGNED account's browser signs its writes: with it gone a requote cannot be placed.
pub const SIGNER_OFFLINE_STOP_REASON: &str =
    "Stopped: the browser that signs for this account went offline";

fn signer_offline(error: &VenueError) -> bool {
    error.message.contains("Signing provider is unavailable")
}

fn fills_read_retryable(error: &VenueError) -> bool {
    matches!(
        error.kind,
        Some(ErrorKind::Network | ErrorKind::Timeout | ErrorKind::RateLimited)
    )
}

/// A placement refusal a re-priced retry only repeats, as (stop reason, message text):
/// a refused key, or an order no price fixes (a reduce-only size above the position,
/// an unaffordable or malformed order, an unsupported type), or one never resent on its own.
fn settled_refusal(error: &VenueError) -> Option<(&'static str, &'static str)> {
    if error.cause_code == Some(ErrorCause::ProxyAuthorization) {
        return Some(("The order was not sent", "the order was not sent"));
    }
    match error.kind? {
        ErrorKind::AuthInvalid | ErrorKind::AuthPermission => Some((
            "The venue refused this account's key",
            "the venue refused this account's key",
        )),
        ErrorKind::InvalidInput | ErrorKind::InsufficientBalance | ErrorKind::Unsupported => {
            Some(("The venue refused the order", "the venue refused the order"))
        }
        // The engine's one reduce-only refusal is `Rejected` like a post-only cross, but
        // repricing cannot make it reduce anything, so it settles the chase too. A batch
        // wrapper prefixes it ("Failed to place batch orders: …"), so match the ending.
        ErrorKind::Rejected
            if error
                .message
                .ends_with(safe_cex_engine::error::REDUCE_ONLY_REFUSED) =>
        {
            Some(("The venue refused the order", "the venue refused the order"))
        }
        _ => None,
    }
}

/// A venue's refusal of an order it had already answered (TEAL-1287). It names no kind, and no new
/// price fixes it; a post-only one has a kind and is priced again.
#[cfg(feature = "late-decisions")]
fn late_refusal(venue: &str, error: &VenueError) -> bool {
    safe_cex_algos::decisions::decides_after_answer(venue)
        && error.outcome == Some(Outcome::Rejected)
        && error.kind.is_none()
}

fn post_only_reject(order: &Order) -> bool {
    order.status == OrderStatus::Canceled
        && order.extra.as_ref().and_then(|extra| extra.reject_reason)
            == Some(RejectReason::PostOnly)
}

#[cfg(any(not(target_arch = "wasm32"), feature = "phemex-trading-capacity"))]
fn phemex_capacity_refusal(error: &VenueError) -> bool {
    error.cause_code == Some(ErrorCause::PhemexTradingCapacity)
        && error.kind == Some(ErrorKind::RateLimited)
        && error.outcome == Some(Outcome::NotSent)
}

fn cancel_retryable(error: &VenueError) -> bool {
    #[cfg(any(not(target_arch = "wasm32"), feature = "phemex-trading-capacity"))]
    if phemex_capacity_refusal(error) {
        return false;
    }
    matches!(
        error.kind,
        Some(
            ErrorKind::Network
                | ErrorKind::Timeout
                | ErrorKind::VenueUnavailable
                | ErrorKind::RateLimited
        )
    ) || signer_offline(error)
}

/// The venue itself answered. An engine refusing an id before sending, as it does
/// for a row a snapshot dropped, says nothing about whether the order is open.
/// `OrderGone` is the venue's own proof the order ended, even on a NotSent row (TEAL-1262).
fn venue_answered(error: &VenueError) -> bool {
    use safe_cex_engine::write_plan::ElementResult;
    if error.cause_code == Some(safe_cex_engine::error::ErrorCause::OrderGone) {
        return true;
    }
    error.outcome != Some(Outcome::NotSent)
        && !error.elements.as_ref().is_some_and(|rows| {
            rows.iter()
                .any(|row| matches!(row.result, ElementResult::NotSent { .. }))
        })
}

/// The venue's own answer says the order is no longer open: filled, cancelled or unknown to it.
fn venue_says_gone(error: &VenueError) -> bool {
    venue_answered(error)
        && [
            "already canceled",
            "already filled",
            "never placed",
            "not exist",
            "Order not found",
        ]
        .iter()
        .any(|phrase| error.message.contains(phrase))
}

/// The engine asked the venue how an order its cancel found gone ended (TEAL-1262): it
/// filled, or that stayed unknown. Either way its fills are read before any replacement.
fn found_gone(error: &VenueError) -> bool {
    use safe_cex_engine::error::{ErrorCause, GONE_ORDER_TEXT};
    error.cause_code == Some(ErrorCause::OrderGone) || error.message.contains(GONE_ORDER_TEXT)
}

fn has_unknown_outcome(error: &VenueError) -> bool {
    use safe_cex_engine::write_plan::ElementResult;
    error.outcome == Some(Outcome::Unknown)
        || error.elements.as_ref().is_some_and(|rows| {
            rows.iter().any(|row| match &row.result {
                ElementResult::Unknown { .. } => true,
                ElementResult::NotSent { error: Some(error) } => has_unknown_outcome(error),
                _ => false,
            })
        })
}

fn stop_twap_unknown_cancel(chase: &Chase, error: &VenueError) -> bool {
    if chase.options.twap_id.is_none() || !has_unknown_outcome(error) {
        return false;
    }
    // Retain uncertainty for TWAP. A capacity stop still owns its sibling orders.
    chase.note_order_may_be_open();
    #[cfg(any(not(target_arch = "wasm32"), feature = "phemex-trading-capacity"))]
    let keep_cleaning = chase.has_capacity_refused_cancel();
    #[cfg(not(any(not(target_arch = "wasm32"), feature = "phemex-trading-capacity")))]
    let keep_cleaning = false;
    if !keep_cleaning {
        chase.release_orders();
    }
    chase.mark_complete(
        "We couldn’t confirm this change. Check your open orders before trying again.",
    );
    true
}

impl ChaserBook {
    pub fn new(cx: AlgoCx) -> Rc<Self> {
        Rc::new(Self {
            cx,
            chases: RefCell::new(Vec::new()),
            left_resting: RefCell::new(Vec::new()),
            ended: RefCell::new(VecDeque::new()),
            client_ids: ClientIdMinter::default(),
            next_id: Cell::new(0),
        })
    }

    fn new_id(&self) -> String {
        let sequence = self.next_id.get() + 1;
        self.next_id.set(sequence);
        format!("{:x}{sequence:x}", self.cx.now_ms() as u64)
    }

    /// Start a chase with a fresh id.
    pub fn start(self: &Rc<Self>, options: ChaserOptions) -> Result<String, String> {
        let id = self.new_id();
        self.start_with_id(id.clone(), options)?;
        Ok(id)
    }

    /// Start a chase under a caller-chosen id (TWAP slices).
    pub fn start_with_id(
        self: &Rc<Self>,
        id: String,
        options: ChaserOptions,
    ) -> Result<(), String> {
        if !(options.size.is_finite() && options.size > 0.0) {
            return Err(format!(
                "Chase for {} was not started: size must be positive",
                options.symbol
            ));
        }
        // Also every chase a TWAP slice starts: both enter here.
        #[cfg(feature = "options")]
        if self.cx.port.store().is_option(&options.symbol) {
            return Err(safe_cex_algos::option_refusal("Chase", &options.symbol));
        }
        if self.chases.borrow().len() >= MAX_CHASES_PER_ACCOUNT {
            return Err(format!(
                "Chase for {} was not started: {MAX_CHASES_PER_ACCOUNT} chases are already active on this account",
                options.symbol
            ));
        }
        if self.chases.borrow().iter().any(|chase| chase.id == id) {
            return Err(format!("Chase {id} already exists"));
        }
        let chase = Rc::new(Chase::new(
            id,
            options,
            &self.cx.port.store(),
            self.cx.scope.child(),
            self.cx.scope.child(),
            self.cx.now_ms(),
        ));
        self.chases.borrow_mut().push(chase.clone());
        #[cfg(not(target_arch = "wasm32"))]
        self.cx.port.emit(
            "algo:start",
            serde_json::to_string(&chase.active()).expect("chaser row serializes"),
        );
        self.spawn_end_watch(&chase);
        let book = self.clone();
        chase.scope.clone().spawn(async move {
            book.clone().run(chase.clone()).await;
            chase.scope.dispose();
        });
        Ok(())
    }

    pub fn progress(&self, id: &str) -> Option<Progress> {
        self.find(id)
            .map(|chase| Progress {
                remaining_size: chase.remaining(),
                stopped: chase.is_stopped(),
                ended: false,
                order_may_be_open: chase.order_may_be_open(),
                account_refused: chase.account_refused(),
            })
            .or_else(|| {
                let ended = self.ended.borrow();
                ended
                    .iter()
                    .find(|(ended, _)| ended == id)
                    .map(|(_, progress)| *progress)
            })
    }

    /// Measured placement-unit progress for a Live Activity reader.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn live_activity_rows(&self) -> Vec<serde_json::Value> {
        self.chases
            .borrow()
            .iter()
            .map(|chase| {
                let mut row = serde_json::to_value(chase.active()).expect("chaser row serializes");
                row["filled"] = serde_json::json!(chase.filled_size());
                row
            })
            .collect()
    }

    pub fn active_chasers(&self) -> Vec<ActiveChaser> {
        self.chases
            .borrow()
            .iter()
            .map(|chase| chase.active())
            .collect()
    }

    pub fn amend(&self, amendment: crate::ChaserAmendment) -> Result<(), String> {
        amendment.validate()?;
        let chase = self
            .find(&amendment.id)
            // A TWAP slice's chase belongs to its TWAP; it is edited through `twap:amend`.
            .filter(|chase| {
                chase.options.twap_id.is_none()
                    && !chase.is_stopped()
                    && !chase.scope.is_disposed()
                    && !chase.order_may_be_open()
            })
            .ok_or(
                "Chaser job is not amendable: finished, stopping, unknown, missing or a TWAP slice",
            )?;
        let mut current = chase.amendment.borrow().clone();
        if let Some(value) = amendment.update.limit_price {
            current.limit_price = Some(value);
        }
        if let Some(value) = amendment.update.offset {
            current.offset = Some(value);
        }
        if let Some(value) = amendment.update.max_attempts {
            current.max_attempts = Some(value);
        }
        if amendment.update.limit_price.is_some() || amendment.update.offset.is_some() {
            self.best_price_with(&chase, &current)?;
        }
        chase.amendment.replace(current.clone());
        // No wake/cancel/place: only the next ordinary attempt reads these settings.
        self.cx.port.emit(
            "chaser:amended",
            serde_json::json!({"id":amendment.id,"update":current}).to_string(),
        );
        Ok(())
    }

    /// User STOP: stop and cancel the resting order.
    pub fn remove(self: &Rc<Self>, id: &str) {
        if let Some(chase) = self.find(id) {
            chase.mark_complete("User cancelled");
            self.check_and_mark_if_complete(&chase);
            self.spawn_cleanup(chase);
        }
    }

    /// `chase cancel keep`: stop, leaving the resting order in the book.
    pub fn remove_keep_order(self: &Rc<Self>, id: &str) {
        let Some(chase) = self.find(id) else { return };
        chase.mark_complete(KEPT_ORDER_STOP_REASON);
        chase.take_current();
        chase.watch_scope.dispose();
        let book = self.clone();
        self.cx.spawn(async move { book.finish(chase).await });
    }

    /// Unknown halts relinquish orders; capacity stops still settle their siblings.
    pub fn halt_keep_order(self: &Rc<Self>, id: &str) {
        if let Some(chase) = self.find(id) {
            // The nuke or disposal settling it cancels what it holds and what still lands.
            if chase.taken_over() {
                return;
            }
            #[cfg(any(not(target_arch = "wasm32"), feature = "phemex-trading-capacity"))]
            if chase.has_capacity_refused_cancel() {
                if !chase.is_stopped() {
                    chase.mark_complete("Phemex was too busy to cancel the chase orders");
                }
                self.spawn_cleanup(chase);
                return;
            }
            chase.release_orders();
            // Kept until its placement answers, so a nuke still finds it. The supervisor
            // then finishes it, and `set_current` names what landed.
            if chase.is_placing() {
                chase.mark_complete(KEPT_ORDER_STOP_REASON);
                return;
            }
        }
        self.remove_keep_order(id);
    }

    /// Stop every chase; their cleanups run in the background.
    pub fn terminate_all(self: &Rc<Self>, reason: &str) {
        for chase in self.stop_all(reason) {
            self.spawn_cleanup(chase);
        }
    }

    /// Stop every chase and wait until each has cancelled its resting order.
    /// Await this before disposing the account scope: disposal aborts a chase
    /// mid-flight and would leave its order live and untracked.
    pub async fn shutdown(self: &Rc<Self>, reason: &str) {
        for chase in self.stop_all(reason) {
            self.settle_once(chase).await;
        }
    }

    /// A nuke's first step: stop every running chase, wait until each has cancelled
    /// its resting order, and return the ids it stopped. Unlike `shutdown`, the
    /// account stays up, so no disposal warning is emitted.
    pub async fn stop_for_nuke(self: &Rc<Self>, reason: &str) -> Vec<String> {
        let (chases, stopped) = self.stop_running(reason);
        for chase in chases {
            self.settle_once(chase).await;
        }
        stopped
    }

    /// `stop_for_nuke` for a hosted nuke: every cancel goes through `cleanup`, which bounds
    /// it, and all chases settle at once so a slow one never uses up another's time.
    #[cfg(not(target_arch = "wasm32"))]
    pub async fn stop_for_hosted_nuke(
        self: &Rc<Self>,
        reason: &str,
        cleanup: &Rc<safe_cex_algos::cleanup::NukeCleanup>,
    ) -> Vec<String> {
        let (chases, stopped) = self.stop_running(reason);
        for chase in &chases {
            *chase.cleanup.borrow_mut() = Some(cleanup.clone());
        }
        safe_cex_algos::cleanup::run_together(chases.into_iter().map(|chase| {
            Box::pin(self.settle_once(chase)) as std::pin::Pin<Box<dyn Future<Output = ()>>>
        }))
        .await;
        stopped
    }

    /// Every chase to settle, all now stopped, and the ids of those that were running.
    fn stop_running(&self, reason: &str) -> (Vec<Rc<Chase>>, Vec<String>) {
        let mut chases = self.chases.borrow().clone();
        for chase in self.left_resting.take() {
            chase.end_watch.dispose();
            chases.push(chase);
        }
        let mut stopped = Vec::new();
        for chase in &chases {
            chase.take_over();
            chase.reclaim_landed();
            if !chase.is_stopped() {
                chase.mark_complete(reason);
                stopped.push(chase.id.clone());
            }
        }
        (chases, stopped)
    }

    fn stop_all(&self, reason: &str) -> Vec<Rc<Chase>> {
        let chases = self.chases.borrow().clone();
        for chase in &chases {
            chase.take_over();
            if !chase.is_stopped() {
                chase.mark_complete(reason);
                self.warn(&format!(
                    "Chaser for {} was stopped because the exchange connection was disposed",
                    chase.options.symbol
                ));
            }
        }
        chases
    }

    fn find(&self, id: &str) -> Option<Rc<Chase>> {
        self.chases
            .borrow()
            .iter()
            .find(|chase| chase.id == id)
            .cloned()
    }

    fn detach(&self, chase: &Rc<Chase>) {
        self.chases
            .borrow_mut()
            .retain(|other| !Rc::ptr_eq(other, chase));
        if self.landed_rests(chase) {
            // Only a nuke during the chase's own finish names what it had let go.
            #[cfg(not(target_arch = "wasm32"))]
            chase.take_released();
            self.left_resting.borrow_mut().push(chase.clone());
        } else {
            chase.end_watch.dispose();
        }
    }

    fn landed_rests(&self, chase: &Chase) -> bool {
        let landed = chase.landed();
        landed.iter().any(|id| !self.known_closed(chase, id))
    }

    /// Whether a finished chase's landed orders have all ended, so nothing keeps it.
    fn forget_if_ended(&self, chase: &Rc<Chase>) -> bool {
        let mut left = self.left_resting.borrow_mut();
        let kept = left.iter().position(|other| Rc::ptr_eq(other, chase));
        let Some(index) = kept.filter(|_| !self.landed_rests(chase)) else {
            return false;
        };
        left.remove(index);
        true
    }

    fn store(&self) -> std::cell::Ref<'_, AlgoStore> {
        self.cx.port.store()
    }

    fn emit_json(&self, op: &str, message: &str) {
        self.cx
            .port
            .emit(op, serde_json::to_string(message).unwrap_or_default());
    }

    fn warn(&self, message: &str) {
        self.emit_json("warning", message);
    }

    fn error(&self, message: &str) {
        self.emit_json("error", message);
    }

    /// The order finished, filled or cancelled: nothing to cancel. A row seen
    /// finishing still counts after a snapshot drops it.
    fn known_closed(&self, chase: &Chase, id: &str) -> bool {
        chase.seen_ended(id)
            || self.store().order(id).is_some_and(|order| {
                matches!(order.status, OrderStatus::Closed | OrderStatus::Canceled)
            })
    }

    /// Remembers what the chase's rows show, for after a snapshot drops one: each
    /// order seen finished, and its size where rows are known to be in placement units.
    /// A lot venue's first row can be in base units, so its size is never taken (MEXC).
    fn observe_rows(&self, chase: &Chase) {
        self.adopt_venue_ids(chase, chase.landed());
        let ever = chase.ever();
        let store = self.store();
        let base_rows = safe_cex_algos::base_quantity_units(&self.cx.port.capabilities())
            && !amounts_in_lots(&store.venue);
        for order in store.orders.iter().filter(|order| ever.contains(&order.id)) {
            if matches!(order.status, OrderStatus::Closed | OrderStatus::Canceled) {
                chase.note_ended(&order.id);
            }
            let in_placement_units = base_rows
                && order
                    .extra
                    .as_ref()
                    .is_none_or(|extra| extra.filled_in_placement_units.is_none());
            if in_placement_units {
                chase.note_row_amount(&order.id, order.amount);
            } else {
                chase.forget_row_amount(&order.id);
            }
        }
    }

    /// Every orders frame until the completion is out, stop cancels included, or while the
    /// chase is in `left_resting`: a snapshot can drop a finished row before anyone looks.
    fn spawn_end_watch(self: &Rc<Self>, chase: &Rc<Chase>) {
        let mut changes = self.cx.port.subscribe();
        let book = self.clone();
        let watched = chase.clone();
        chase.end_watch.spawn(async move {
            while let Some(change) = changes.recv().await {
                if change.orders {
                    book.observe_rows(&watched);
                    if book.forget_if_ended(&watched) {
                        break;
                    }
                }
            }
        });
    }

    fn set_current(&self, chase: &Chase, ids: Vec<String>) {
        let kept = chase.set_current(ids.clone());
        if !kept {
            chase.set_landed(ids);
        }
        // A fill frame can beat the placement answer, before the chase knew the id.
        self.observe_rows(chase);
        if !kept {
            let mut open = chase.landed();
            open.retain(|id| !self.known_closed(chase, id));
            if !open.is_empty() {
                self.error(&format!(
                    "Chase stopped, but its {} order {} may still be open. {CANCEL_WAY_OUT}",
                    chase.options.symbol,
                    open.join(", ")
                ));
            }
            chase.set_landed(open);
        }
    }

    /// A stopping chase's cancel the venue refused leaves the order open: say so,
    /// rather than reporting the chase finished as if nothing were left behind.
    /// Not for an order the chase has since seen finish, while the cancel waited.
    fn cancel_failed(
        &self,
        chase: &Chase,
        symbol: &str,
        ids: &[String],
        error: &VenueError,
    ) -> bool {
        let gone = venue_says_gone(error);
        let open: Vec<&str> = ids
            .iter()
            .filter(|id| !self.known_closed(chase, id))
            .map(String::as_str)
            .collect();
        let told = !gone && !open.is_empty();
        if told {
            let message = format!(
                "Chase couldn’t confirm cancellation of {symbol} order {}: {}. {CANCEL_WAY_OUT}",
                open.join(", "),
                error.message
            );
            #[cfg(any(not(target_arch = "wasm32"), feature = "phemex-trading-capacity"))]
            if phemex_capacity_refusal(error) {
                self.warn(&message);
                return told;
            }
            self.error(&message);
        }
        told
    }

    fn log(&self, chase: &Chase, message: &str) {
        self.emit_json("log", &format!("[CHASER{}] {message}", chase.id));
    }

    fn fill_tracked(&self) -> bool {
        FILL_TRACKED_VENUES.contains(&self.store().venue.as_str())
    }

    /// A venue that answers a placement with its client id (Lighter) later shows
    /// the order under its own id; the chase follows it there.
    fn adopt_venue_ids(&self, chase: &Chase, placed: Vec<String>) {
        let adopted: Vec<(String, String)> = {
            let store = self.store();
            placed
                .into_iter()
                .filter_map(|placed| {
                    let row = store.orders.iter().find(|order| {
                        order.symbol == chase.options.symbol
                            && order.id != placed
                            && order.client_order_id.as_deref() == Some(placed.as_str())
                    })?;
                    Some((placed, row.id.clone()))
                })
                .collect()
        };
        for (placed, venue_id) in adopted {
            chase.adopt_venue_id(&placed, &venue_id);
        }
    }

    fn tracked_orders(&self, chase: &Chase) -> Vec<Order> {
        let current = chase.current();
        self.store()
            .orders
            .iter()
            .filter(|order| current.contains(&order.id))
            .cloned()
            .collect()
    }

    fn position_gone(&self, chase: &Chase) -> bool {
        let side = chase.options.reduced_side();
        !self.store().positions.iter().any(|position| {
            position.symbol == chase.options.symbol
                && position.side == side
                && position.contracts != 0.0
        })
    }

    /// Bybit Demo: position rows still arrive over REST when order frames do not.
    fn reached_target_position(&self, chase: &Chase) -> bool {
        let store = self.store();
        let Some(target) = chase.target_position_contracts else {
            return false;
        };
        if store.venue != "bybitdemo" {
            return false;
        }
        let side = chase.options.entry_side();
        let contracts = store
            .positions
            .iter()
            .find(|position| position.symbol == chase.options.symbol && position.side == side)
            .map_or(0.0, |position| position.contracts.abs());
        contracts >= target - 1e-12
    }

    fn best_price(&self, chase: &Chase) -> Result<f64, String> {
        self.best_price_with(chase, &chase.amendment.borrow())
    }

    fn best_price_with(
        &self,
        chase: &Chase,
        amendment: &crate::ChaserUpdate,
    ) -> Result<f64, String> {
        let store = self.store();
        let symbol = &chase.options.symbol;
        let (Some(market), Some(ticker)) = (store.markets.get(symbol), store.tickers.get(symbol))
        else {
            return Err("No market or ticker found".into());
        };
        let step = market.precision.price;
        let bid = if ticker.bid != 0.0 {
            ticker.bid
        } else if ticker.last != 0.0 && step != 0.0 {
            (ticker.last - step).max(0.0)
        } else {
            ticker.last
        };
        let ask = if ticker.ask != 0.0 {
            ticker.ask
        } else if ticker.last != 0.0 && step != 0.0 {
            ticker.last + step
        } else {
            ticker.last
        };
        let distance = step * f64::from(chase.min_tick_distance());
        // Stale or locked quotes: buys stay below the ask, sells above the bid.
        let raw = match chase.options.side {
            OrderSide::Buy if ask > 0.0 => (bid - distance).min(ask - step),
            OrderSide::Buy => bid - distance,
            OrderSide::Sell if bid > 0.0 => (ask + distance).max(bid + step),
            OrderSide::Sell => ask + distance,
        };
        // f64::max would turn a NaN quote into a one-tick order; refuse it.
        if !(raw.is_finite() && step.is_finite() && step > 0.0) {
            return Err("No usable quote".into());
        }
        if amendment.limit_price.is_none() && amendment.offset.is_none() {
            return Ok(adjust(raw.max(step), step));
        }
        let offset = amendment.offset.unwrap_or(0.0);
        let constrained = match chase.options.side {
            OrderSide::Buy => (raw - offset).min(amendment.limit_price.unwrap_or(f64::INFINITY)),
            OrderSide::Sell => (raw + offset).max(amendment.limit_price.unwrap_or(0.0)),
        };
        // Round outward from the market, but keep a quote already on the tick:
        // a float floor/ceil of constrained / step drops one on decimal ticks.
        let nearest = adjust(constrained, step);
        let tolerance = step * 1e-6;
        let mut price = match chase.options.side {
            OrderSide::Buy if nearest > constrained + tolerance => adjust(nearest - step, step),
            OrderSide::Sell if nearest < constrained - tolerance => adjust(nearest + step, step),
            _ => nearest,
        };
        if let Some(limit) = amendment.limit_price {
            if chase.options.side == OrderSide::Buy && price > limit {
                price = adjust(price - step, step);
            }
            if chase.options.side == OrderSide::Sell && price < limit {
                price = adjust(price + step, step);
            }
        }
        if !price.is_finite()
            || price < step
            || amendment
                .limit_price
                .is_some_and(|limit| match chase.options.side {
                    OrderSide::Buy => price > limit,
                    OrderSide::Sell => price < limit,
                })
        {
            return Err("Chaser price constraint leaves no usable quote".into());
        }
        Ok(price)
    }

    fn check_and_mark_if_complete(&self, chase: &Chase) {
        if chase.options.reduce_only() && self.position_gone(chase) {
            chase.mark_complete("Completed");
            return;
        }
        let orders = self.tracked_orders(chase);
        if !orders.is_empty()
            && orders
                .iter()
                .all(|order| order.status == OrderStatus::Closed)
        {
            chase.mark_complete("Completed");
            chase.take_current();
        }
    }

    async fn command(&self, build: impl FnOnce(u32) -> Command) -> Result<String, VenueError> {
        let id = self.cx.port.next_command_id();
        let command = build(id);
        self.cx.port.manages(&command);
        self.cx.port.command(command).await
    }

    async fn place(&self, order: PlaceOrderOpts) -> Result<String, VenueError> {
        let command = Command::PlaceOrders {
            command: self.cx.port.next_command_id(),
            orders: vec![order],
        };
        self.cx.port.manages(&command);
        self.cx.place(command).await
    }

    /// The refusal of each cancel command that failed, with its ids. A row the store
    /// lost (a stale snapshot, a reconnect) may still rest, so it goes in its own command
    /// and cannot get the listed ones refused: by symbol where the venue plans that, else by id.
    async fn cancel(
        &self,
        chase: &Chase,
        symbol: &str,
        ids: &[String],
    ) -> Vec<(Vec<String>, VenueError)> {
        #[cfg(any(not(target_arch = "wasm32"), feature = "phemex-trading-capacity"))]
        let phemex = self.store().venue == "phemex";
        #[cfg(any(not(target_arch = "wasm32"), feature = "phemex-trading-capacity"))]
        let _cancel_guard = if phemex {
            Some(chase.phemex_cancel().await)
        } else {
            None
        };
        #[cfg(not(any(not(target_arch = "wasm32"), feature = "phemex-trading-capacity")))]
        let _ = chase;
        let (listed, lost): (Vec<String>, Vec<String>) = ids
            .iter()
            .filter(|_id| {
                #[cfg(any(not(target_arch = "wasm32"), feature = "phemex-trading-capacity"))]
                if phemex {
                    return !chase.capacity_refused_cancel(_id) && !self.known_closed(chase, _id);
                }
                true
            })
            .cloned()
            .partition(|id| self.store().order(id).is_some());
        let capabilities = self.cx.port.capabilities();
        let lost_by_symbol = cancels_lost_rows_by_symbol(&self.store().venue);
        let mut refusals = Vec::new();
        for (ids, lost) in [(listed, false), (lost, true)] {
            if ids.is_empty() {
                continue;
            }
            let build = |command| {
                let orders = ids
                    .iter()
                    .map(|id| CancelOrderRef {
                        id: id.clone(),
                        symbol: symbol.into(),
                    })
                    .collect();
                if lost && lost_by_symbol {
                    Command::CancelOrdersWithSymbols {
                        command,
                        orders,
                        own_orders: true,
                    }
                } else {
                    safe_cex_algos::cancel_command(&capabilities, command, orders)
                }
            };
            #[cfg(not(target_arch = "wasm32"))]
            let cleanup = chase.cleanup.borrow().clone();
            #[cfg(not(target_arch = "wasm32"))]
            let answer = match cleanup {
                Some(cleanup) => {
                    let reduces = chase.options.reduce_only().then_some(symbol);
                    let resting = || !ids.iter().all(|id| self.known_closed(chase, id));
                    cleanup
                        .cancel(ANSWER_BOUND_MS, reduces, resting, build)
                        .await
                }
                None => self.send_cancel(build).await,
            };
            #[cfg(target_arch = "wasm32")]
            let answer = self.send_cancel(build).await;
            if let Err(error) = answer {
                #[cfg(any(not(target_arch = "wasm32"), feature = "phemex-trading-capacity"))]
                if phemex_capacity_refusal(&error) {
                    // Record this leg before awaiting the other leg of a split cancel.
                    let newly_refused: Vec<_> = ids
                        .iter()
                        .filter(|id| chase.record_capacity_refused_cancel(id))
                        .cloned()
                        .collect();
                    if self.cancel_failed(chase, symbol, &newly_refused, &error) {
                        chase.note_order_may_be_open();
                    }
                }
                refusals.push((ids, error));
            } else {
                #[cfg(any(not(target_arch = "wasm32"), feature = "phemex-trading-capacity"))]
                if chase.is_stopped() && chase.has_capacity_refused_cancel() {
                    // The answer outruns the frame that ends the row: wait for it before warning.
                    let mut waited = 0;
                    while waited < ROW_CLOSE_WAIT_MS
                        && !ids.iter().all(|id| self.known_closed(chase, id))
                    {
                        self.cx.sleep_ms(ROW_CLOSE_POLL_MS).await;
                        waited += ROW_CLOSE_POLL_MS;
                    }
                    let unconfirmed: Vec<_> = ids
                        .iter()
                        .filter(|id| !self.known_closed(chase, id))
                        .map(String::as_str)
                        .collect();
                    if !unconfirmed.is_empty() {
                        chase.note_order_may_be_open();
                        self.warn(&format!(
                            "{symbol} order {} may still be open. {CANCEL_WAY_OUT}",
                            unconfirmed.join(", "),
                        ));
                    }
                }
            }
        }
        refusals
    }

    async fn send_cancel(&self, build: impl FnOnce(u32) -> Command) -> Result<String, VenueError> {
        // A cancel that got no answer in time is a timeout, tried again like a lost link.
        safe_cex_algos::executor::timeout(ANSWER_BOUND_MS, self.command(build))
            .await
            .unwrap_or_else(|_| {
                Err(VenueError::new(format!(
                    "The cancel got no answer in {} s",
                    ANSWER_BOUND_MS / 1000
                ))
                .kind(ErrorKind::Timeout)
                .outcome(Outcome::Unknown))
            })
    }

    async fn cancel_one(&self, chase: &Chase, symbol: &str, id: &str) -> Result<(), VenueError> {
        match self.cancel(chase, symbol, &[id.to_owned()]).await.pop() {
            Some((_, error)) => Err(error),
            None => Ok(()),
        }
    }

    /// The venue's fills for `ids`, applied; a fill the account had not shown
    /// is told, since no fill event announced it.
    async fn confirm_fills(&self, chase: &Chase, ids: &[String]) -> Result<(), String> {
        if ids.is_empty() {
            return Ok(());
        }
        for (id, filled) in self.filled_quantities(chase, ids).await? {
            if filled > chase.filled_by(&id) {
                chase.set_filled_amount(&id, filled);
                self.warn(&format!(
                    "Chaser for {}: order {id} filled {filled}; its fill was missed and found at the venue",
                    chase.options.symbol
                ));
            }
        }
        Ok(())
    }

    fn position_contracts(&self, chase: &Chase) -> f64 {
        self.store()
            .positions
            .iter()
            .filter(|position| position.symbol == chase.options.symbol)
            .map(|position| position.contracts.abs())
            .sum()
    }

    async fn run(self: Rc<Self>, chase: Rc<Chase>) {
        let changes = self.cx.port.subscribe();
        self.log(
            &chase,
            &format!("processInstance starting for {}", chase.options.symbol),
        );
        let ids = self.try_place_orders(&chase).await;
        self.set_current(&chase, ids);
        self.observe_ended(&chase);
        if chase.current().is_empty() {
            if !chase.is_stopped() {
                self.warn(&format!(
                    "Chaser for {} could not start - no order was placed",
                    chase.options.symbol
                ));
                chase.mark_complete("No order placed");
            }
            self.cleanup(chase).await;
            return;
        }
        if chase.is_stopped() {
            self.cleanup(chase).await;
            return;
        }
        self.spawn_watcher(&chase, changes);
        self.cx.sleep_ms(SETTLE_AFTER_PLACEMENT_MS).await;
        let mut last_check: Option<Instant> = None;
        loop {
            if chase.is_stopped() {
                break;
            }
            chase.wake.notified().await;
            if chase.is_stopped() {
                break;
            }
            let dirty = chase.take_dirty();
            // Ticker-only storms are rate limited to one trailing check; order
            // and position changes are checked at once.
            if !dirty.orders
                && !dirty.positions
                && let Some(at) = last_check
            {
                let elapsed = at.elapsed().as_millis() as u64;
                if elapsed < PRICE_CHECK_MIN_INTERVAL_MS {
                    safe_cex_algos::executor::sleep_ms(PRICE_CHECK_MIN_INTERVAL_MS - elapsed).await;
                    chase.take_dirty();
                }
            }
            last_check = Some(Instant::now());
            self.run_price_check(&chase).await;
        }
        self.cleanup(chase).await;
    }

    /// Applies fill state the moment a change arrives, even during a
    /// cancel/replace pass, and confirms a vanished order across two frames.
    fn spawn_watcher(
        self: &Rc<Self>,
        chase: &Rc<Chase>,
        mut changes: tokio::sync::mpsc::UnboundedReceiver<Change>,
    ) {
        self.spawn_market_data_watch(chase);
        #[cfg(not(target_arch = "wasm32"))]
        self.spawn_account_updates_watch(chase);
        let book = self.clone();
        let chase = chase.clone();
        let fill_tracked = self.fill_tracked();
        chase.watch_scope.clone().spawn(async move {
            let mut seen = false;
            let mut missing = 0;
            let mut placements = chase.placements();
            chase.position_seen.set(Some(book.position_contracts(&chase)));
            while let Some(change) = changes.recv().await {
                if chase.is_stopped() {
                    chase.wake.notify_one();
                    return;
                }
                if change.tickers {
                    chase.tickers_seen.set(chase.tickers_seen.get() + 1);
                }
                if change.resync {
                    chase.needs_reconcile.set(true);
                }
                if fill_tracked {
                    let ever = chase.ever();
                    for fill in change
                        .fills
                        .iter()
                        .filter(|fill| fill.symbol == chase.options.symbol)
                    {
                        if ever.contains(&fill.order_id) {
                            chase.add_fill_amount(&fill.order_id, fill.id.as_deref(), fill.amount);
                        } else {
                            chase.hold_early_fill(&fill.order_id, fill.id.as_deref(), fill.amount);
                        }
                    }
                }
                if change.positions || change.resync {
                    let contracts = book.position_contracts(&chase);
                    if chase.position_seen.replace(Some(contracts)) != Some(contracts) {
                        chase.verify_fills.set(true);
                    }
                }
                // Fills that already completed the chase keep their reason: a filled order's row goes too.
                if change.orders && !chase.is_stopped() {
                    book.adopt_venue_ids(&chase, chase.current());
                    book.apply_replaced_fills(&chase);
                    if chase.placements() != placements {
                        placements = chase.placements();
                        seen = false;
                        missing = 0;
                    }
                    let orders = book.tracked_orders(&chase);
                    if orders.is_empty() {
                        if seen && !chase.pending_update() {
                            missing += 1;
                            if missing >= MISSING_ORDER_CONFIRMATIONS {
                                chase.mark_complete("Tracked orders disappeared from store");
                                book.warn(&format!(
                                    "Chaser for {} stopped: its order left the order book (filled or cancelled externally); any resting remainder was cancelled",
                                    chase.options.symbol
                                ));
                                return;
                            }
                        }
                    } else {
                        seen = true;
                        missing = 0;
                        book.apply_order_fill_state(&chase, &orders);
                    }
                }
                if chase.is_stopped() {
                    chase.wake.notify_one();
                    return;
                }
                chase.mark_dirty(Dirty { orders: change.orders, positions: change.positions, tickers: change.tickers });
            }
        });
    }

    /// The chase opens, and the quote it would price an order from may be old (TEAL-1577).
    #[cfg(not(target_arch = "wasm32"))]
    fn waits_for_price(&self, chase: &Chase) -> bool {
        let sells = chase.options.side == OrderSide::Sell;
        !chase.options.reduce_only()
            && (self.store()).opens_on_old_price(&chase.options.symbol, sells)
    }

    /// Nothing may be placed now; the chase is looked at again once it may.
    #[cfg(not(target_arch = "wasm32"))]
    fn holds_back(&self, chase: &Chase) -> bool {
        let holds = chase.waits_for_updates.get() || self.waits_for_price(chase);
        if holds {
            chase.held_back.set(true);
        }
        holds
    }

    /// Nobody would hear of a fill while the account's live updates are missing, so a chase that
    /// opens stops moving its order until they are back. An old price stops it at once
    /// (`waits_for_price`), and is told here too.
    #[cfg(not(target_arch = "wasm32"))]
    fn spawn_account_updates_watch(self: &Rc<Self>, chase: &Rc<Chase>) {
        if chase.options.reduce_only() {
            return;
        }
        let book = self.clone();
        let watched = chase.clone();
        chase.watch_scope.clone().spawn(async move {
            let symbol = &watched.options.symbol;
            let sells = watched.options.side == OrderSide::Sell;
            let mut missing = 0;
            let mut back = "";
            loop {
                book.cx.sleep_ms(1_000).await;
                if watched.is_stopped() {
                    return;
                }
                let missing_account = book.store().opens_without_updates(symbol, sells);
                if missing_account || book.waits_for_price(&watched) {
                    missing += 1;
                    if missing == NO_ACCOUNT_UPDATES_S {
                        watched.waits_for_updates.set(true);
                        let (lacks, once) = if missing_account {
                            back = "live updates are back";
                            ("no live updates from the exchange", "they are back")
                        } else {
                            back = "its price is current again";
                            ("no current price from the exchange", "there is one")
                        };
                        let resting = if watched.current().is_empty() {
                            ""
                        } else {
                            " Its order may still be open and can fill."
                        };
                        book.warn(&format!(
                            "Chase on {symbol} is paused: {lacks} for {NO_ACCOUNT_UPDATES_S} seconds.{resting} The chase goes on by itself once {once}."
                        ));
                    }
                    continue;
                }
                missing = 0;
                if watched.waits_for_updates.replace(false) {
                    book.warn(&format!("Chase on {symbol} goes on: {back}."));
                    watched.verify_fills.set(true);
                    watched.held_back.set(true);
                }
                // The price may come back unchanged, and then no ticker change wakes it.
                if watched.held_back.replace(false) {
                    watched.mark_dirty(Dirty {
                        orders: true,
                        positions: true,
                        tickers: false,
                    });
                }
            }
        });
    }

    /// A resting chase re-quotes only on a ticker change, so a dead feed would leave
    /// it sitting in silence. Told once per silence.
    fn spawn_market_data_watch(self: &Rc<Self>, chase: &Rc<Chase>) {
        let book = self.clone();
        let watched = chase.clone();
        chase.watch_scope.clone().spawn(async move {
            let mut told = false;
            loop {
                let seen = watched.tickers_seen.get();
                book.cx.sleep_ms(NO_MARKET_DATA_MS).await;
                if watched.is_stopped() {
                    return;
                }
                #[cfg(not(target_arch = "wasm32"))]
                if book.waits_for_price(&watched) {
                    continue; // the account updates watch tells that one
                }
                if watched.tickers_seen.get() != seen {
                    told = false;
                } else if !told {
                    told = true;
                    book.warn(&format!(
                        "Chaser for {} has had no market data update for {} s and re-quotes only when one arrives. \
                         If the market is not just quiet, check your connection or stop the chase.",
                        watched.options.symbol,
                        NO_MARKET_DATA_MS / 1000
                    ));
                }
            }
        });
    }

    /// A fill landing on an order already replaced still comes off what is left.
    fn apply_replaced_fills(&self, chase: &Chase) {
        let (ever, current) = (chase.ever(), chase.current());
        let store = self.store();
        for order in store
            .orders
            .iter()
            .filter(|order| ever.contains(&order.id) && !current.contains(&order.id))
        {
            chase.subtract_filled_size(order);
        }
    }

    /// A part already finished when its placement returns can drop from the store
    /// before the orders watcher reads it: its fill comes off now.
    fn observe_ended(&self, chase: &Chase) {
        let ever = chase.ever();
        let store = self.store();
        for order in store.orders.iter().filter(|order| {
            ever.contains(&order.id)
                && matches!(order.status, OrderStatus::Closed | OrderStatus::Canceled)
                && !post_only_reject(order)
        }) {
            chase.subtract_filled_size(order);
        }
    }

    /// Returns true when the chase is over (all filled or stopped).
    fn apply_order_fill_state(&self, chase: &Chase, orders: &[Order]) -> bool {
        for order in orders {
            if !post_only_reject(order) {
                chase.subtract_filled_size(order);
            }
        }
        if orders
            .iter()
            .all(|order| order.status == OrderStatus::Closed)
        {
            chase.mark_complete("Completed");
        }
        chase.is_stopped()
    }

    async fn run_price_check(&self, chase: &Rc<Chase>) {
        if chase.verify_fills.replace(false) {
            let current = chase.current();
            if let Err(error) = self.confirm_fills(chase, &current).await {
                self.log(
                    chase,
                    &format!("fills check after a position change failed: {error}"),
                );
            }
            if chase.is_stopped() {
                return;
            }
        }
        let symbol = &chase.options.symbol;
        // Unread, the last known price can still end the chase; it never moves the order.
        let _ = self.cx.fresh_price(symbol).await;
        if chase.is_stopped() {
            return;
        }
        if chase.options.terminate.is_some() {
            let last = self
                .store()
                .tickers
                .get(&chase.options.symbol)
                .map(|ticker| ticker.last);
            if let Some(price) = last.filter(|price| *price != 0.0)
                && chase.should_terminate(price)
            {
                chase.mark_complete("Terminated by length condition");
                return;
            }
        }
        if self.reached_target_position(chase) {
            chase.mark_complete("Completed");
            return;
        }
        let orders = self.tracked_orders(chase);
        if !orders.is_empty() {
            chase.set_pending_update(true);
            if let Err(message) = self.update_orders(chase, orders).await {
                if !chase.is_stopped() {
                    chase.mark_complete("Chaser store update failed");
                }
                self.error(&format!(
                    "Chaser supervisor failed during store update for {}: {message}",
                    chase.options.symbol
                ));
            }
            chase.set_pending_update(false);
        }
    }

    async fn update_orders(&self, chase: &Rc<Chase>, orders: Vec<Order>) -> Result<(), String> {
        let order_price = orders
            .iter()
            .find(|order| order.status == OrderStatus::Open)
            .map(|order| order.price);
        // Keep the existing re-quote trigger; new constraints apply only when
        // that next ordinary attempt constructs its replacement order.
        let best = self.best_price_with(chase, &crate::ChaserUpdate::default())?;
        if chase.options.reduce_only() && self.position_gone(chase) {
            chase.mark_complete("Completed");
            return Ok(());
        }
        let done = self.apply_order_fill_state(chase, &orders);
        let all_canceled = orders
            .iter()
            .all(|order| order.status == OrderStatus::Canceled);
        // An order the venue dropped as it landed is replaced, now or once a price is back. During
        // the wait nothing else looks at an order, so one cancelled later would still pass for new.
        #[cfg(not(target_arch = "wasm32"))]
        if all_canceled && !done && chase.has_fresh_order() && self.holds_back(chase) {
            if chase.dropped_on_landing(DROPPED_ON_LANDING_MS) {
                return Ok(());
            }
            chase.set_fresh_order(false);
        }
        if chase.take_fresh_order() {
            if all_canceled {
                chase.bump_tick_distance();
            }
        } else if all_canceled && !done {
            let rejected = orders.iter().any(|order| {
                order.extra.as_ref().and_then(|extra| extra.reject_reason)
                    == Some(RejectReason::PostOnly)
            });
            // Not this chase's cancel, or the row would be replaced: Cancel All or the venue.
            if !rejected {
                chase.mark_complete("Its order was cancelled outside the chase");
                self.warn(&format!(
                    "Chaser for {} stopped: its order was cancelled outside the chase",
                    chase.options.symbol
                ));
                return Ok(());
            }
        }
        if done || self.store().is_stale(&chase.options.symbol) {
            return Ok(());
        }
        if let Some(price) = order_price {
            let favorable = match chase.options.side {
                OrderSide::Buy => best < price,
                OrderSide::Sell => best > price,
            };
            if favorable {
                return Ok(());
            }
        }
        if chase
            .since_last_partial_fill_ms()
            .is_some_and(|ms| ms < HOLD_STEADY_AFTER_PARTIAL_FILL_MS)
        {
            return Ok(());
        }
        if order_price == Some(best) {
            return Ok(());
        }
        // An amended constraint can pin the replacement at the resting price;
        // cancelling it would only spend an attempt on the same quote.
        if order_price.is_some() && self.best_price(chase).ok() == order_price {
            return Ok(());
        }
        #[cfg(not(target_arch = "wasm32"))]
        if self.holds_back(chase) {
            return Ok(());
        }
        chase.increment_attempts();
        if chase.is_stopped() {
            return Ok(());
        }
        let fill_tracked = self.fill_tracked();
        let mut to_cancel: Vec<String> = orders
            .iter()
            .filter(|order| {
                order.status != OrderStatus::Closed && order.status != OrderStatus::Canceled
            })
            .map(|order| order.id.clone())
            .collect();
        // A split order's part whose row a snapshot dropped may still rest: replacing
        // around it could overfill. One whose fills cover its row's size is done.
        to_cancel.extend(chase.current().into_iter().filter(|id| {
            self.store().order(id).is_none()
                && !self.known_closed(chase, id)
                && !chase.fully_filled(id, None)
        }));
        if !to_cancel.is_empty() {
            self.log(chase, "cancelling orders");
            let refusals = self.cancel(chase, &chase.options.symbol, &to_cancel).await;
            #[cfg(any(not(target_arch = "wasm32"), feature = "phemex-trading-capacity"))]
            if refusals
                .iter()
                .any(|(_, error)| phemex_capacity_refusal(error))
            {
                if !chase.is_stopped() {
                    chase.mark_complete("Phemex was too busy to cancel the chase orders");
                }
                return Ok(());
            }
            for (ids, error) in refusals {
                if stop_twap_unknown_cancel(chase, &error) {
                    return Ok(());
                }
                // The stop's own cancel keeps trying; this chase places nothing more.
                if cancel_retryable(&error) {
                    chase.mark_complete(&if signer_offline(&error) {
                        SIGNER_OFFLINE_STOP_REASON.to_owned()
                    } else {
                        format!("Stopped: a cancel attempt failed: {}", error.message)
                    });
                    return Ok(());
                }
                let message = error.message.as_str();
                let filled_or_gone = ["already canceled", "already filled", "never placed"]
                    .iter()
                    .any(|phrase| message.contains(phrase));
                let finished_meanwhile = ids.iter().all(|id| self.known_closed(chase, id));
                if !(fill_tracked && filled_or_gone) && !found_gone(&error) && !finished_meanwhile {
                    // A lost row most often filled: the completion reads its fills and says
                    // which, filled or still open, without sending its cancel again.
                    if ids.iter().all(|id| self.store().order(id).is_none()) {
                        for id in &ids {
                            chase.note_cancel_refused(id, &chase.options.symbol, error.clone());
                            chase.drop_current(id);
                        }
                    } else {
                        self.error("The chase stopped because its orders couldn’t be cancelled. Check your open orders.");
                    }
                    chase.mark_complete("Failed to cancel orders");
                    return Ok(());
                }
                // Before any replacement, so a fill not yet applied cannot overfill.
                if finished_meanwhile {
                    self.apply_order_fill_state(chase, &self.tracked_orders(chase));
                }
            }
        }
        let resync = chase.needs_reconcile.replace(false);
        if resync && !fill_tracked {
            // Order rows carry cumulative fills and the rejoin snapshot
            // refreshes them, so REST only tops up; a venue without fill
            // lookup by order id falls back to the rows.
            match self.filled_quantities(chase, &chase.ever()).await {
                Ok(filled) => {
                    for (id, amount) in filled {
                        chase.set_filled_amount(&id, amount);
                    }
                }
                Err(error) => self.log(
                    chase,
                    &format!("resync fill reconcile unavailable: {error}"),
                ),
            }
            if chase.is_stopped() {
                return Ok(());
            }
        }
        // A cancel that found its order gone may be one that filled unseen: only the
        // venue's fills tell, and none, no replacement.
        let hides_fills = cancel_answer_hides_fills(&self.store().venue);
        if !hides_fills && !fill_tracked {
            let mut waited = 0;
            while waited < ROW_CLOSE_WAIT_MS
                && !chase.is_stopped()
                && !to_cancel.iter().all(|id| self.known_closed(chase, id))
            {
                self.cx.sleep_ms(ROW_CLOSE_POLL_MS).await;
                waited += ROW_CLOSE_POLL_MS;
            }
        }
        let unconfirmed: Vec<String> = to_cancel
            .iter()
            .filter(|id| hides_fills || !self.known_closed(chase, id))
            .cloned()
            .collect();
        if !fill_tracked && !unconfirmed.is_empty() {
            if let Err(error) = self.confirm_fills(chase, &unconfirmed).await {
                chase.mark_complete("Could not confirm the order before replacing it");
                // Its cancel succeeded: a second one could only read as a failure.
                chase.take_current();
                self.error(&format!(
                    "Chaser for {} stopped before replacing order {}: whether it filled could not be read ({error}). Check Positions and Open Orders",
                    chase.options.symbol,
                    unconfirmed.join(", ")
                ));
                return Ok(());
            }
            if chase.is_stopped() {
                return Ok(());
            }
        }
        if fill_tracked {
            // A cancel can have won behind an ambiguous answer: an unknown fill
            // would overfill, so a failed reconciliation stops the chase. After
            // a rejoin every order this chase placed is reconciled.
            let ids = if resync {
                chase.ever()
            } else {
                chase.current()
            };
            match self.filled_quantities(chase, &ids).await {
                Ok(filled) => {
                    for (id, amount) in filled {
                        chase.set_filled_amount(&id, amount);
                    }
                    chase.note_fills_read(&ids);
                    if chase.is_stopped() {
                        return Ok(());
                    }
                }
                Err(error) => {
                    // Fill updates that arrived meanwhile can prove what the read could not.
                    let unread = self.unproven(chase, &ids);
                    if chase.is_stopped() || !unread.is_empty() {
                        // Its cancel succeeded: a second one could only read as a failure.
                        chase.take_current();
                        if !chase.is_stopped() {
                            chase.mark_complete("Failed to reconcile fills after cancellation");
                            self.tell_fills_unread(chase, &unread, &error);
                        }
                        return Ok(());
                    }
                }
            }
        }
        if chase.is_stopped() {
            return Ok(());
        }
        let ids = self.try_place_orders(chase).await;
        self.set_current(chase, ids);
        self.observe_ended(chase);
        if chase.is_stopped() {
            return Ok(());
        }
        self.cx.sleep_ms(SETTLE_AFTER_PLACEMENT_MS).await;
        Ok(())
    }

    async fn filled_quantities(
        &self,
        chase: &Chase,
        ids: &[String],
    ) -> Result<Vec<(String, f64)>, String> {
        if !self.fill_tracked() {
            return self
                .bounded_fills_read(|| self.read_filled_quantities(chase, ids))
                .await;
        }
        // An order its fill updates already cover has nothing left to look up.
        let unproven = self.unproven(chase, ids);
        let mut filled = if unproven.is_empty() {
            Vec::new()
        } else {
            self.bounded_fills_read(|| self.read_filled_quantities(chase, &unproven))
                .await?
        };
        filled.extend(
            ids.iter()
                .filter(|id| !unproven.contains(id))
                .map(|id| (id.clone(), chase.filled_by(id))),
        );
        Ok(filled)
    }

    /// The orders whose own fills do not add up to their full size.
    fn unproven(&self, chase: &Chase, ids: &[String]) -> Vec<String> {
        let step = self.amount_step(chase);
        ids.iter()
            .filter(|id| !chase.fully_filled(id, step))
            .cloned()
            .collect()
    }

    /// Names the orders whose fill stays unknown. Nothing is placed after this; told once.
    fn tell_fills_unread(&self, chase: &Chase, ids: &[String], error: &str) {
        if !chase.claim_fills_unread() {
            return;
        }
        let mut named: Vec<String> = ids
            .iter()
            .rev()
            .take(UNREAD_ORDERS_NAMED)
            .map(|id| match chase.filled_by(id) {
                filled if filled > 0.0 => format!("{id} (at least {filled} filled)"),
                _ => id.clone(),
            })
            .collect();
        if ids.len() > named.len() {
            named.push(format!("{} more", ids.len() - named.len()));
        }
        self.error(&format!(
            "Chaser for {} stopped, and nothing more was placed: its fills could not be read for order {}: {error}. Check Positions and Open Orders",
            chase.options.symbol,
            named.join(", ")
        ));
    }

    /// One answer inside `ANSWER_BOUND_MS`. The order is already cancelled, so a
    /// read that failed for a passing reason can wait; a refusal ends it at once.
    async fn bounded_fills_read<T, F: std::future::Future<Output = Result<T, VenueError>>>(
        &self,
        read: impl Fn() -> F,
    ) -> Result<T, String> {
        let last_failure = RefCell::new(None);
        let attempts = async {
            let mut wait = FILLS_RETRY_MIN_MS;
            loop {
                match read().await {
                    Err(error) if fills_read_retryable(&error) => {
                        *last_failure.borrow_mut() = Some(error.message);
                        self.cx.sleep_ms(wait).await;
                        wait *= 2;
                    }
                    answer => return answer.map_err(|error| error.message),
                }
            }
        };
        safe_cex_algos::executor::timeout(ANSWER_BOUND_MS, attempts)
            .await
            .unwrap_or_else(|_| {
                let seconds = ANSWER_BOUND_MS / 1000;
                Err(match last_failure.borrow_mut().take() {
                    Some(failure) => format!("fills read kept failing for {seconds} s: {failure}"),
                    None => format!("fills read got no answer in {seconds} s"),
                })
            })
    }

    /// Every order of the chase in one read: its orders can number hundreds.
    async fn chase_fills(
        &self,
        chase: &Chase,
        ids: &[String],
    ) -> Result<Vec<(String, f64)>, String> {
        let read = || async {
            let query = Query::Fills {
                symbol: Some(chase.options.symbol.clone()),
                order_id: None,
                from_ms: Some(chase.started_ms - FILLS_FROM_MARGIN_MS),
                to_ms: None,
                limit: Some(1000),
            };
            let result = self
                .command(|command| Command::Query { command, query })
                .await?;
            let rows: Vec<Execution> = serde_json::from_str(&result)
                .map_err(|error| VenueError::new(error.to_string()))?;
            let unit = self.base_per_placement_unit(chase);
            Ok(ids
                .iter()
                .map(|id| {
                    let total: f64 = rows
                        .iter()
                        .filter(|row| &row.order_id == id)
                        .map(|row| row.qty)
                        .sum();
                    (id.clone(), total / unit)
                })
                .collect())
        };
        self.bounded_fills_read(read).await
    }

    async fn read_filled_quantities(
        &self,
        chase: &Chase,
        ids: &[String],
    ) -> Result<Vec<(String, f64)>, VenueError> {
        let mut filled = Vec::new();
        // Hyperliquid answers for every order at once; elsewhere it is one read an order.
        let together = self.store().venue == "hyperliquid";
        let asks: Vec<&[String]> = ids
            .chunks(if together { ids.len().max(1) } else { 1 })
            .collect();
        for asked in asks {
            let query = Query::Fills {
                symbol: Some(chase.options.symbol.clone()),
                order_id: Some(asked.join(",")),
                from_ms: (!cancel_answer_hides_fills(&self.store().venue))
                    .then_some(chase.started_ms - FILLS_FROM_MARGIN_MS),
                to_ms: None,
                // Hyperliquid would silently keep only the newest 500 rows under a limit.
                limit: (!together).then_some(1000),
            };
            let result = self
                .command(|command| Command::Query { command, query })
                .await?;
            let rows: Vec<Execution> = serde_json::from_str(&result)
                .map_err(|error| VenueError::new(error.to_string()))?;
            let unit = self.base_per_placement_unit(chase);
            for id in asked {
                let total: f64 = rows
                    .iter()
                    .filter(|row| &row.order_id == id)
                    .map(|row| row.qty)
                    .sum();
                filled.push((id.clone(), total / unit));
            }
        }
        Ok(filled)
    }

    /// The step, in placement units, that the venue rounds a placement to.
    /// MEXC's `precision.amount` is `(contract_size * vol_unit).max(contract_size)` in
    /// base units, so a step of one contract can hide a smaller `vol_unit`: that rounds nothing.
    fn amount_step(&self, chase: &Chase) -> Option<f64> {
        let store = self.store();
        let market = store.markets.get(&chase.options.symbol)?;
        if store.venue != "mexc" {
            return Some(market.precision.amount);
        }
        let contracts =
            market.precision.amount / market.contract_size.filter(|size| *size > 0.0)?;
        (contracts > 1.0 + 1e-9).then_some(contracts)
    }

    fn base_per_placement_unit(&self, chase: &Chase) -> f64 {
        let store = self.store();
        if !amounts_in_lots(&store.venue) {
            return 1.0;
        }
        store
            .markets
            .get(&chase.options.symbol)
            .and_then(|market| market.contract_size)
            .filter(|size| *size > 0.0)
            .unwrap_or(1.0)
    }

    /// What landed, even after a STOP: the caller makes it current for cleanup to cancel.
    async fn try_place_orders(&self, chase: &Rc<Chase>) -> Vec<String> {
        chase.set_placing(true);
        // As it was sent: a fill can land while the placement waits for a price.
        let sent = Cell::new(0.0);
        let ids = self.place_until_resting(chase, &sent).await;
        // A split order's parts are not known apart.
        if let [id] = ids.as_slice() {
            chase.note_placed(id, sent.get());
        }
        #[cfg(not(target_arch = "wasm32"))]
        chase.landed.set(Some((Instant::now(), false)));
        chase.set_placing(false);
        ids
    }

    async fn place_until_resting(&self, chase: &Rc<Chase>, sent: &Cell<f64>) -> Vec<String> {
        let max_tries = if self.store().venue == "binance" {
            20
        } else {
            10
        };
        let mut tries = 1;
        let mut last_refusal: Option<String> = None;
        loop {
            #[cfg(not(target_arch = "wasm32"))]
            while self.waits_for_price(chase) && !chase.is_stopped() {
                self.cx.sleep_ms(PRICE_POLL_MS).await;
            }
            let read = self.cx.fresh_price(&chase.options.symbol).await;
            if chase.is_stopped() {
                return Vec::new();
            }
            if let Err(error) = read {
                chase.mark_complete(&error.message);
                self.error(&format!(
                    "Chaser for {} stopped: {}",
                    chase.options.symbol, error.message
                ));
                return Vec::new();
            }
            if chase.remaining() == 0.0 {
                chase.mark_complete("No remaining size. User likely cancelled order");
                self.error("The chase stopped because no order size remains");
                return Vec::new();
            }
            if tries >= max_tries {
                self.error(&format!(
                    "Chaser failed to place orders after {max_tries} tries{}",
                    last_refusal
                        .as_deref()
                        .map_or_else(String::new, |refusal| format!(": {refusal}"))
                ));
                chase.mark_complete(&format!("Failed to place orders after {max_tries} tries"));
                self.check_and_mark_if_complete(chase);
                return Vec::new();
            }
            chase.set_fresh_order(tries == 1);
            let price = match self.best_price(chase) {
                Ok(price) => price,
                Err(message) => {
                    chase.mark_complete(&message);
                    self.error(&format!("Chaser: {message} for {}", chase.options.symbol));
                    return Vec::new();
                }
            };
            let client_order_id = self.mint_client_order_id(chase);
            let order = match place_opts(chase, price, client_order_id.clone()) {
                Ok(order) => order,
                Err(error) => {
                    chase.mark_complete("Invalid placement");
                    self.error(&format!(
                        "Chaser for {} stopped: invalid placement ({error})",
                        chase.options.symbol
                    ));
                    return Vec::new();
                }
            };
            sent.set(order.amount);
            let placed = self.place(order).await;
            // An accepted placement whose ids cannot be read may be live:
            // treat it as an unknown outcome, never as a refusal to retry.
            let (mut ids, lost) = match &placed {
                Ok(result) => match serde_json::from_str::<Vec<String>>(result) {
                    Ok(ids) => (ids, false),
                    Err(_) => (Vec::new(), true),
                },
                // A split order refused part way: the parts that landed rest.
                Err(error) => match &error.partial {
                    Some(partial) if !partial.order_ids.is_empty() => {
                        (partial.order_ids.clone(), false)
                    }
                    _ => (Vec::new(), has_unknown_outcome(error)),
                },
            };
            chase.set_placement_unknown(lost || placed.as_ref().is_err_and(has_unknown_outcome));
            if let Err(error) = &placed {
                last_refusal = Some(error.message.clone());
                #[cfg(any(not(target_arch = "wasm32"), feature = "phemex-trading-capacity"))]
                if phemex_capacity_refusal(error) && ids.is_empty() && !lost {
                    if !chase.is_stopped() {
                        chase.mark_complete(&error.message);
                        self.warn(&format!(
                            "Chaser for {} stopped: {}",
                            chase.options.symbol, error.message
                        ));
                        self.check_and_mark_if_complete(chase);
                    }
                    return Vec::new();
                }
                #[cfg(feature = "late-decisions")]
                if ids.is_empty() && !lost && late_refusal(&self.store().venue, error) {
                    self.error(&format!(
                        "Chaser for {} stopped: {}",
                        chase.options.symbol, error.message
                    ));
                    chase.mark_complete(&error.message);
                    self.check_and_mark_if_complete(chase);
                    return Vec::new();
                }
                if let Some((reason, refused)) = settled_refusal(error)
                    && ids.is_empty()
                    && !lost
                {
                    // Refused before sending (the engine's minimum order size): no venue
                    // answered, so its own text is the reason.
                    let unsent = error.outcome == Some(Outcome::NotSent)
                        && error.kind != Some(ErrorKind::AuthInvalid)
                        && error.kind != Some(ErrorKind::AuthPermission);
                    let reason = if unsent { &error.message } else { reason };
                    if unsent {
                        self.error(&format!(
                            "Chaser for {} stopped: {}",
                            chase.options.symbol, error.message
                        ));
                    } else {
                        self.error(&format!(
                            "Chaser for {} stopped: {refused}: {}",
                            chase.options.symbol, error.message
                        ));
                    }
                    if error.cause_code == Some(ErrorCause::AccountSetup) {
                        chase.set_account_refused();
                    }
                    chase.mark_complete(reason);
                    self.check_and_mark_if_complete(chase);
                    return Vec::new();
                }
            }
            let mut unconfirmed = lost;
            if let Some(client_order_id) = client_order_id.as_deref()
                && ids.is_empty()
                && (lost || placed.is_ok())
            {
                // A lost answer is looked up at 1/2/4/8 s; an empty answer once,
                // since most venues return it for an ordinary refusal.
                let delays: &[u64] = if lost {
                    &LOST_PLACEMENT_CHECKS_MS
                } else {
                    &[0]
                };
                match self
                    .find_lost_placement(chase, client_order_id, delays)
                    .await
                {
                    Some(order)
                        if !matches!(order.status, OrderStatus::Closed | OrderStatus::Canceled) =>
                    {
                        ids = vec![order.id];
                        unconfirmed = false;
                        chase.set_placement_unknown(false);
                    }
                    Some(order) => {
                        chase.set_placement_unknown(false);
                        // Filled, or a post-only reject after a partial fill:
                        // count it, then retry what is left.
                        chase.set_filled_amount(&order.id, order.placement_filled());
                        unconfirmed = false;
                        if chase.is_stopped() {
                            return Vec::new();
                        }
                    }
                    None => {}
                }
            }
            if unconfirmed {
                chase.note_order_may_be_open();
                // Not found, or no client id to look it up by: placing again
                // could double it, and it may still land.
                let message = format!(
                    "Chaser for {} stopped: could not confirm whether its order was placed — check open orders",
                    chase.options.symbol
                );
                self.error(&message);
                if !chase.is_stopped() {
                    chase.mark_complete(UNCONFIRMED_ORDER_STOP_REASON);
                }
                return Vec::new();
            }
            if chase.is_stopped() || !ids.is_empty() {
                return ids;
            }
            chase.bump_tick_distance();
            let delay = if self.store().venue == "hyperliquid" {
                500
            } else {
                100
            };
            self.cx.sleep_ms(delay).await;
            tries += 1;
        }
    }

    fn mint_client_order_id(&self, chase: &Chase) -> Option<String> {
        let store = self.store();
        let market = store.markets.get(&chase.options.symbol)?;
        // An order the venue would split cannot carry one caller id.
        if chase.remaining() > market.limits.amount.max && market.limits.amount.max > 0.0 {
            return None;
        }
        self.client_ids.mint(&store.venue)
    }

    /// Looks the order up after each delay; a failed lookup is a miss. A STOP
    /// ends the wait with one last look, so a landed order is still found.
    async fn find_lost_placement(
        &self,
        chase: &Chase,
        client_order_id: &str,
        delays_ms: &[u64],
    ) -> Option<LookedUpOrder> {
        for &delay in delays_ms {
            if chase.is_stopped() {
                return self.look_up(chase, client_order_id).await;
            }
            if delay > 0 {
                self.cx.sleep_ms(delay).await;
            }
            if let Some(order) = self.look_up(chase, client_order_id).await {
                return Some(order);
            }
        }
        None
    }

    async fn look_up(&self, chase: &Chase, client_order_id: &str) -> Option<LookedUpOrder> {
        let query = Query::OrderByClientId {
            symbol: chase.options.symbol.clone(),
            client_order_id: client_order_id.into(),
        };
        match self
            .command(|command| Command::Query { command, query })
            .await
        {
            Ok(result) => serde_json::from_str::<Lookup>(&result)
                .ok()
                .and_then(|lookup| lookup.order.filter(|_| lookup.found)),
            Err(error) => {
                self.log(
                    chase,
                    &format!("client order id lookup failed: {}", error.message),
                );
                None
            }
        }
    }

    fn spawn_cleanup(self: &Rc<Self>, chase: Rc<Chase>) {
        let book = self.clone();
        self.cx.spawn(async move { book.cleanup(chase).await });
    }

    /// A stop that keeps cancelling through a retryable failure: the row stays,
    /// stopped, until each order is settled, then `chaser:complete` once.
    async fn cleanup(&self, chase: Rc<Chase>) {
        chase.watch_scope.dispose();
        chase.wake.notify_one();
        // A hosted nuke settles the chase itself: a second cancel here would be a blind resend.
        #[cfg(not(target_arch = "wasm32"))]
        if chase.cleanup.borrow().is_some() {
            return;
        }
        // The supervisor cleans up itself once the placement answers, landed or not.
        if chase.is_placing() {
            return;
        }
        for id in chase.current() {
            self.cancel_until_settled(&chase, &id).await;
        }
        // A cancel another task still retries finishes the chase from there.
        if chase.current().is_empty() {
            self.finish(chase).await;
        }
    }

    /// The account is going away or being nuked: one bounded try each.
    async fn settle_once(&self, chase: Rc<Chase>) {
        chase.watch_scope.dispose();
        chase.wake.notify_one();
        #[cfg(any(not(target_arch = "wasm32"), feature = "phemex-trading-capacity"))]
        let teardown = (self.store().venue == "phemex").then(|| chase.begin_phemex_write());
        chase.placement_settled().await;
        #[cfg(not(target_arch = "wasm32"))]
        let cleanup = chase.cleanup.borrow().clone();
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(cleanup) = cleanup {
            let released = chase.take_released();
            for id in released.iter().filter(|id| !self.known_closed(&chase, id)) {
                cleanup.note_left_open(&self.order_symbol(&chase, id), Some(id));
            }
            // A placement the exchange never confirmed, or an order an earlier stop left open.
            if chase.placement_unknown() || (chase.order_may_be_open() && released.is_empty()) {
                cleanup.note_left_open(&chase.options.symbol, None);
            }
            let (chase, cleanup) = (&chase, &cleanup);
            safe_cex_algos::cleanup::run_together(chase.take_current().into_iter().map(|id| {
                Box::pin(async move {
                    if !self.settle_order(chase, &id).await {
                        cleanup.note_left_open(&self.order_symbol(chase, &id), Some(&id));
                    }
                }) as std::pin::Pin<Box<dyn Future<Output = ()>>>
            }))
            .await;
        }
        for id in chase.take_current() {
            self.settle_order(&chase, &id).await;
        }
        #[cfg(any(not(target_arch = "wasm32"), feature = "phemex-trading-capacity"))]
        drop(teardown);
        self.finish(chase).await;
    }

    /// Cancels one order of a stopped chase; `false` when it may still be open.
    async fn settle_order(&self, chase: &Chase, id: &str) -> bool {
        if self.known_closed(chase, id) {
            return true;
        }
        let symbol = self.order_symbol(chase, id);
        let Err(error) = self.cancel_one(chase, &symbol, id).await else {
            return true;
        };
        #[cfg(any(not(target_arch = "wasm32"), feature = "phemex-trading-capacity"))]
        if phemex_capacity_refusal(&error) {
            return self.known_closed(chase, id);
        }
        let open = self.cancel_failed(chase, &symbol, &[id.to_owned()], &error);
        if open {
            chase.note_order_may_be_open();
        }
        !open
    }

    async fn finish(&self, chase: Rc<Chase>) {
        #[cfg(any(not(target_arch = "wasm32"), feature = "phemex-trading-capacity"))]
        let _emitting = {
            let phemex = self.store().venue == "phemex";
            if phemex {
                chase.placement_settled().await;
                chase.phemex_writes_settled().await;
                // Shutdown must also wait if another task owns the final report.
                Some(chase.begin_phemex_write())
            } else {
                None
            }
        };
        // The row stays until the completion is out: the page reads a row gone
        // alone as a chase that died, and the final fills read can take seconds.
        if chase.claim_complete_emission() {
            self.emit_complete(&chase).await;
            self.detach(&chase);
        }
    }

    fn order_symbol(&self, chase: &Chase, id: &str) -> String {
        self.store().order(id).map_or_else(
            || chase.options.symbol.clone(),
            |order| order.symbol.clone(),
        )
    }

    /// One order of a stopped chase, until the venue answers or the bound passes.
    /// A nuke or disposal that took the id over ends this.
    async fn cancel_until_settled(&self, chase: &Chase, id: &str) {
        if !chase.claim_cancel(id) {
            return;
        }
        let symbol = self.order_symbol(chase, id);
        let reason = chase.stop_reason();
        let mut changes = self.cx.port.subscribe();
        let started = Instant::now();
        let mut delay = CANCEL_RETRY_MIN_MS;
        let mut retrying = false;
        // How the order ended, for the stop reason once the retry is over.
        let mut ended = None;
        while chase.current().iter().any(|current| current == id) {
            if self.known_closed(chase, id) {
                if retrying {
                    let end = self.store().order(id).map(|order| {
                        if order.status == OrderStatus::Closed {
                            Settled::Filled(placement_filled(order))
                        } else {
                            Settled::Cancelled(placement_filled(order))
                        }
                    });
                    ended = match end {
                        Some(end) => Some(self.tell_settled(chase, &symbol, id, end)),
                        // Seen finishing, its row since dropped: the venue's fills say how.
                        None => self.tell_retried_end(chase, &symbol, id, None).await,
                    };
                }
                break;
            }
            let error = match self.cancel_one(chase, &symbol, id).await {
                Ok(_) => {
                    if retrying {
                        ended = self.tell_retried_end(chase, &symbol, id, None).await;
                    }
                    break;
                }
                Err(error) => error,
            };
            #[cfg(any(not(target_arch = "wasm32"), feature = "phemex-trading-capacity"))]
            if phemex_capacity_refusal(&error) {
                break;
            }
            if stop_twap_unknown_cancel(chase, &error) {
                #[cfg(any(not(target_arch = "wasm32"), feature = "phemex-trading-capacity"))]
                if chase.has_capacity_refused_cancel() {
                    chase.note_cancel_refused(id, &symbol, error);
                }
                break;
            }
            let elapsed = started.elapsed().as_millis() as u64;
            if !cancel_retryable(&error) || elapsed >= CANCEL_RETRY_BOUND_MS {
                // A refusal is often the order already filling: completion, with its fills, says which.
                if cancel_retryable(&error) {
                    chase.note_order_may_be_open();
                    self.cancel_failed(
                        chase,
                        &symbol,
                        std::slice::from_ref(&id.to_owned()),
                        &error,
                    );
                    if retrying {
                        chase.note_outcome_told();
                    }
                } else if retrying {
                    ended = self
                        .tell_retried_end(chase, &symbol, id, Some(&error))
                        .await;
                } else {
                    chase.note_cancel_refused(id, &symbol, error);
                }
                break;
            }
            if !retrying && !self.known_closed(chase, id) {
                retrying = true;
                chase.mark_complete(&format!(
                    "{reason}; retrying the cancel of order {id}. {CANCEL_WAY_OUT}"
                ));
                self.warn(&format!(
                    "{RETRYING}{symbol} order {id} is still open: {}. It can still fill until it is cancelled. Cancellation is being retried. {CANCEL_WAY_OUT}",
                    if signer_offline(&error) {
                        "the browser that signs for this account is offline"
                    } else {
                        error.message.as_str()
                    }
                ));
            }
            // Traffic returning is the reconnect: try again at once after the minimum.
            self.cx.sleep_ms(CANCEL_RETRY_MIN_MS).await;
            let wait = delay.saturating_sub(CANCEL_RETRY_MIN_MS);
            if wait > 0 {
                let _ = safe_cex_algos::executor::timeout(wait, changes.recv()).await;
            }
            delay = (delay * 2).min(CANCEL_RETRY_MAX_MS);
        }
        chase.drop_current(id);
        if retrying {
            chase.mark_complete(&match ended {
                Some(end) => format!("{reason}; {end}"),
                None => reason,
            });
        }
    }

    /// The one final message for an order whose cancel had to be retried, and
    /// the same outcome for the stop reason.
    fn tell_settled(&self, chase: &Chase, symbol: &str, id: &str, end: Settled) -> String {
        let (message, outcome) = match end {
            Settled::Filled(filled) => (
                format!(
                    "Chaser stopped: {symbol} order {id} filled {filled} before its cancel got through"
                ),
                format!("order {id} filled {filled}"),
            ),
            Settled::Cancelled(filled) if filled > 0.0 => (
                format!("Chaser stopped: {symbol} order {id} is cancelled after filling {filled}"),
                format!("order {id} is cancelled after filling {filled}"),
            ),
            Settled::Cancelled(_) => (
                format!("Chaser stopped: {symbol} order {id} is cancelled; nothing filled"),
                format!("order {id} is cancelled, nothing filled"),
            ),
            Settled::FillsUnread => (
                format!(
                    "Chaser stopped: {symbol} order {id} is no longer open, but its fills could not be read: check Positions"
                ),
                format!("order {id} is no longer open, its fills unread"),
            ),
        };
        if matches!(end, Settled::FillsUnread) {
            // The completion's own failed read has nothing to add about it.
            chase.claim_fills_unread();
        }
        self.warn(&message);
        chase.note_outcome_told();
        outcome
    }

    /// How a stop cancel that had to wait out an outage ended. The store can
    /// lag the reconnect, and a venue may answer a cancel of a filled order as
    /// done, so the order's own fills say whether it filled first.
    async fn tell_retried_end(
        &self,
        chase: &Chase,
        symbol: &str,
        id: &str,
        refusal: Option<&VenueError>,
    ) -> Option<String> {
        let filled = self
            .filled_quantities(chase, std::slice::from_ref(&id.to_owned()))
            .await
            .ok()
            .and_then(|rows| rows.first().map(|(_, amount)| *amount));
        if let Some(filled) = filled {
            chase.set_filled_amount(id, filled);
        }
        // A refusal is settled only by the venue, the store or fills covering the order.
        if let Some(error) = refusal
            && !chase.fully_filled(id, self.amount_step(chase))
            && self.cancel_failed(chase, symbol, std::slice::from_ref(&id.to_owned()), error)
        {
            chase.note_order_may_be_open();
            chase.note_outcome_told();
            return None;
        }
        let end = match filled {
            Some(filled) if filled > 0.0 => Settled::Filled(filled),
            Some(_) => Settled::Cancelled(0.0),
            None => Settled::FillsUnread,
        };
        Some(self.tell_settled(chase, symbol, id, end))
    }

    async fn emit_complete(&self, chase: &Chase) {
        let ids = chase.ever();
        let rows: Vec<(String, f64)> = {
            let store = self.store();
            ids.iter()
                .filter_map(|id| {
                    store
                        .order(id)
                        .map(|order| (order.id.clone(), chase.row_filled(order)))
                })
                .collect()
        };
        for (id, filled) in rows {
            chase.set_filled_amount(&id, filled);
        }
        // A fill during the final cancel, or a row gone from the store, shows only at the venue.
        let mut reconciled = false;
        let mut fills_unread = false;
        if !ids.is_empty() && chase.remaining() > 0.0 {
            let read = if self.fill_tracked() {
                self.filled_quantities(chase, &ids).await
            } else {
                self.chase_fills(chase, &ids).await
            };
            match read {
                Ok(filled) => {
                    for (id, amount) in filled {
                        chase.set_filled_amount(&id, amount);
                    }
                    reconciled = true;
                }
                Err(error) => {
                    self.log(chase, &format!("final fills read failed: {error}"));
                    if self.fill_tracked() && chase.remaining() > 0.0 {
                        let mut unread = self.unproven(chase, &ids);
                        unread.retain(|id| !chase.fills_read(id));
                        if !unread.is_empty() {
                            fills_unread = true;
                            self.tell_fills_unread(chase, &unread, &error);
                        }
                    }
                }
            }
        }
        // A position that grew is no proof that this chase's own orders filled.
        let filled = if (reconciled || fills_unread) && self.fill_tracked() {
            chase.filled_size()
        } else {
            chase.filled_size().max(self.position_fill(chase))
        };
        for (id, symbol, error) in chase.take_cancel_refused() {
            let order_filled = chase.filled_by(&id);
            // A refusal ends the order only if it says so; else fills covering it, or its row.
            let ended = venue_says_gone(&error)
                || chase.fully_filled(&id, self.amount_step(chase))
                || self.known_closed(chase, &id);
            if order_filled > 0.0 && ended {
                self.warn(&format!(
                    "Chaser stopped: {symbol} order {id} filled {order_filled} before its cancel got through"
                ));
            } else if self.cancel_failed(chase, &symbol, std::slice::from_ref(&id), &error) {
                chase.note_order_may_be_open();
                if order_filled > 0.0 {
                    self.warn(&format!(
                        "Chaser stopped: {symbol} order {id} filled {order_filled}; it may still be open"
                    ));
                }
            }
        }
        let event = ChaserComplete {
            id: chase.id.clone(),
            client_id: chase.options.client_id.clone(),
            symbol: chase.options.symbol.clone(),
            side: chase.options.side,
            reduce_only: chase.options.reduce_only(),
            size: chase.options.size,
            filled,
            stop_reason: chase.stop_reason(),
            outcome_told: chase.outcome_told(),
        };
        self.cx.port.emit(
            "chaser:complete",
            serde_json::to_string(&event).unwrap_or_default(),
        );
        let mut ended = self.ended.borrow_mut();
        if ended.len() == ENDED_KEPT {
            ended.pop_front();
        }
        ended.push_back((
            chase.id.clone(),
            Progress {
                account_refused: chase.account_refused(),
                remaining_size: chase.remaining(),
                stopped: true,
                ended: true,
                order_may_be_open: chase.order_may_be_open() || fills_unread,
            },
        ));
    }

    /// What the position grew by since the chase started, as the web's fallback.
    /// Lot venues are left out: their positions and placements differ in unit.
    fn position_fill(&self, chase: &Chase) -> f64 {
        let store = self.store();
        let Some(target) = chase.target_position_contracts else {
            return 0.0;
        };
        if amounts_in_lots(&store.venue) {
            return 0.0;
        }
        let side = chase.options.entry_side();
        let contracts = store
            .positions
            .iter()
            .find(|position| position.symbol == chase.options.symbol && position.side == side)
            .map_or(0.0, |position| position.contracts.abs());
        (contracts - (target - chase.options.size)).clamp(0.0, chase.options.size)
    }
}

/// One row of a fills read.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Execution {
    order_id: String,
    qty: f64,
}

/// The `ClientOrderLookup` answer: `{found: true, order}` or `{found: false, definitive}`.
#[derive(Deserialize)]
struct Lookup {
    found: bool,
    #[serde(default)]
    order: Option<LookedUpOrder>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct LookedUpOrder {
    id: String,
    status: OrderStatus,
    filled: f64,
    #[serde(default)]
    extra: Option<LookedUpExtra>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct LookedUpExtra {
    #[serde(default)]
    filled_in_placement_units: Option<f64>,
}

impl LookedUpOrder {
    fn placement_filled(&self) -> f64 {
        match self
            .extra
            .as_ref()
            .and_then(|extra| extra.filled_in_placement_units)
        {
            Some(fill) if fill.is_finite() && fill >= 0.0 => fill,
            _ => self.filled,
        }
    }
}

fn place_opts(
    chase: &Chase,
    price: f64,
    client_order_id: Option<String>,
) -> Result<PlaceOrderOpts, String> {
    let amount = chase.remaining();
    if !(price.is_finite() && price > 0.0 && amount.is_finite() && amount > 0.0) {
        return Err(format!("price {price}, amount {amount}"));
    }
    let value = serde_json::json!({
        "symbol": chase.options.symbol,
        "type": "limit",
        "side": chase.options.side,
        "amount": amount,
        "price": price,
        "reduceOnly": chase.options.reduce_only(),
        "timeInForce": "PostOnly",
    });
    let mut order: PlaceOrderOpts =
        serde_json::from_value(value).map_err(|error| error.to_string())?;
    order.client_order_id = client_order_id;
    Ok(order)
}
