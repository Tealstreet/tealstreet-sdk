//! TEAL-835 (`REALTIME_EVENTS_v1` §14–15 in the monorepo): a DELEGATED resident's Auto SL
//! maintainer. It runs `safe-cex-enforced-risk`'s `host::maintainer`, the policy the web page runs,
//! natively over the algo host's account port, on the book a store-only host reads
//! (`cli_gate::read_store_book`, the CLI gate's).
//!
//! It is the account's writer only while every gate holds: the box runs with
//! `TEALSTREET_RESIDENT_AUTO_STOP` on (the default), a client delivered the account's policy, the account is
//! DELEGATED, and no live client maintains it. A client whose init carries `autoStopStandsDown`
//! (TEAL-838) does not count: it stops its own maintainer while it hears `resident`. Any other
//! client stays the writer, and the resident yields the moment one attaches (§15.1).

use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::pin::Pin;
use std::rc::Rc;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use futures_util::stream::FuturesUnordered;
use futures_util::{FutureExt, StreamExt};
use safe_cex_algos::{
    AccountPort, AlgoStore, Change, CommandFuture, amend_command, cancel_command, executor,
};
use safe_cex_enforced_risk::auto_stop_trigger;
use safe_cex_enforced_risk::cli_gate::read_store_book;
use safe_cex_enforced_risk::host::client_order_id::{
    is_auto_stop_client_order_id, tag_auto_stop_client_order_id,
};
use safe_cex_enforced_risk::host::closed_trade::{SideAsk, SidePosition, TradesView, lists_live};
use safe_cex_enforced_risk::host::maintainer::{
    Action, AmountLimits, Connection, CorePricing, Event, MAX_UNSEEN_REPLACEMENTS,
    MOVE_DEADLINE_MS, MaintainerState, OrdersRead, PassContext, PassStep, SendResult, SidePass,
    StoreView, WHOLE_PENDING_MS, both_lists_current, side_open,
};
use safe_cex_enforced_risk::host::messages::RuntimeMessage;
use safe_cex_enforced_risk::host::state::{
    AutoStopState, HostPosition, ScopedStop, is_loss_stop_for, limits_loss, pairs_by_replacement,
    puts_stops_back, shared_order_id_of, stop_row_id, stop_takes_full_slot,
};
use safe_cex_enforced_risk::host::telemetry::{
    AutoStopRecord, FailureFields, RecordBody, WindowEnd,
};
use safe_cex_enforced_risk::landed_fills::LandedFills;
use safe_cex_enforced_risk::port::{
    StoreExtras, balance_slice, get_margin_currency, lacks_margin_row, market_of, order_of,
    position_of, read_trade, ticker_last,
};
use safe_cex_enforced_risk::settings::{
    AccountPolicy, MaxLoss, PlannedStops, resolve_enforced_risk_account,
    with_enforced_risk_defaults,
};
use safe_cex_enforced_risk::types::{Book, Market, Order, OrderSide, PositionSide};
use safe_cex_enforced_risk::venues::enforces_reduce_only;
use safe_cex_engine::VenueAction;
use safe_cex_engine::engine::{Command, CommandId, Fill};
use safe_cex_engine::error::{ErrorKind, Outcome, Protection, VenueError};
use safe_cex_engine::model::OrdersReadCover;
use safe_cex_engine::model::{self as engine, CancelOrderRef, PlaceOrderOpts};
use safe_cex_exec::native::{FreshRead, parse_fresh_read};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tealstreet_events::v1::{
    AUTO_STOP_ORDERS_UNCONFIRMED, AccountBody, PositionSide as EventPositionSide,
    RiskAutoStopFailedT0, RiskAutoStopFailedT1, RiskAutoStopPausedT0, RiskAutoStopResumedT0,
    StopCover, T1,
};
use tokio::sync::mpsc;

use crate::event_link::Page;

/// Confirms on the native account that the resident's order view is still current (TEAL-935).
pub(crate) type OrderViewCheck = Box<dyn Fn() -> Pin<Box<dyn Future<Output = bool>>>>;

/// Memory-key lifetime (`m` = `lifetime\0k`): one per resident maintainer.
const LIFETIME: &str = "resident";
/// How often the writer is looked at again with nothing else to wake the maintainer: a client
/// leaving sends no input.
const IDLE_CHECK: Duration = Duration::from_secs(5);

/// How long a positions read is awaited (TEAL-1071): past the next ask its answer counts for nothing.
const READ_ANSWER: Duration = Duration::from_secs(15);
/// How long a write's answer is awaited, signer held. The algo port settles the account's own
/// pre-dispatch refusals; a write the account never answers would otherwise keep a return to
/// COSIGNED busy for good. Past it the write may still rest: its side stays held (`Unresolved`).
const WRITE_ANSWER: Duration = Duration::from_secs(60);
/// After a client that maintained Auto SL stops writing, the resident waits this long before its
/// first write, so a placement the page had in flight shows first (the web's takeover settle).
const TAKEOVER_SETTLE: Duration = Duration::from_secs(2);
/// How long the resident still says it places the stops while it waits for a current list, or for
/// the outcome of a placement: a shorter gap never flips the maintainer (TEAL-1248).
const COVER_KEPT_MS: f64 = 8_000.0;
/// A read after a takeover not answered for this long is logged, once.
const LATE_TAKEOVER_READ_MS: f64 = 60_000.0;
/// The `rechecks` key of the look for stops of its own with no position behind them (`cancel_orphans`).
const ORPHAN_RECHECK: &str = "orphans";
const ORPHAN_LOOK_MS: f64 = 1_000.0;
/// How long a refused cancel of one waits before the next, twice as long each time.
const ORPHAN_RETRY_MS: f64 = 2_000.0;
const ORPHAN_RETRY_MAX_MS: f64 = 60_000.0;
/// The `rechecks` key that wakes the resident when its takeover settle ends; no venue key is empty.
const TAKEOVER_RECHECK: &str = "";
/// The `rechecks` key that wakes the resident when its wait on an out-of-date order list ends.
const STALE_ORDERS_RECHECK: &str = "stale-orders";
/// The `rechecks` key that wakes the resident to plan again a side whose hold ended mid-round.
const REPLAN_RECHECK: &str = "\u{1}";
/// The `rechecks` key that wakes the resident to ask for the orders of a side whose stop was lost.
const LOST_RECHECK: &str = "lost-stop";
/// How long an orders list asked for a lost stop is waited for before it is asked again.
const LOST_REASK_MS: f64 = 30_000.0;
/// The `rechecks` key that wakes the resident once a first stop's price was read again (TEAL-1577).
const PRICE_RECHECK: &str = "price";
/// A stop that waits this long to move for want of a current price is told, once.
const PRICE_WAIT_TOLD_MS: f64 = 30_000.0;
/// Looks at such a stop are a second apart; past this, another wait has begun.
const PRICE_WAIT_OVER_MS: f64 = 10_000.0;
/// How long a first stop waits for its price to be read again.
const PRICE_READ: Duration = Duration::from_secs(2);
/// A first stop goes at the best older price for this long after such a read, whatever it brought.
const PRICE_READ_KEPT_MS: f64 = 10_000.0;
/// The `rechecks` key of the next look for filled parts without a stop (TEAL-1292).
const COVER_RECHECK: &str = "\u{2}";
/// How long until that look when the last one could not be answered or acted on.
const COVER_RETRY_MS: f64 = 5_000.0;
const COVER_UNCONFIRMED: &str = "A separate stop for the filled part of an order wasn’t confirmed, so it may still be open. Check your open orders.";

/// `VenueAction::FilledPartsDue`'s answer.
#[derive(serde::Deserialize)]
struct FilledParts {
    due: Vec<FilledPart>,
    next: Option<f64>,
}
#[derive(serde::Deserialize)]
struct FilledPart {
    id: String,
    /// It failed before, and the trader was told.
    again: bool,
}

/// The `rechecks` key of a failed move's retry on venue key `k`, apart from the side's other recheck
/// so that neither delays nor drops the other.
fn retry_key(k: &str) -> String {
    format!("retry\u{0}{k}")
}

/// The `rechecks` key of the check on a stop still past its max loss on venue key `k` (TEAL-1080).
fn past_loss_key(k: &str) -> String {
    format!("past-loss\u{0}{k}")
}

/// The `rechecks` key of the look for a placed stop no list has shown on side `key` (TEAL-1087).
fn unlisted_key(key: &str) -> String {
    format!("unlisted\u{0}{key}")
}

/// How far apart the two order lists are that settle a move of unknown outcome, and how often one is asked for.
const FAILED_MOVE_READS_MS: f64 = 2_000.0;
/// For this long after the move; then the pause doubles up to `FAILED_MOVE_SLOWEST_MS`.
const FAILED_MOVE_FAST_MS: f64 = 30_000.0;
const FAILED_MOVE_SLOWEST_MS: f64 = 60_000.0;
const MOVE_READS_KEPT: usize = 4;
/// Numbers of the reads a failed move asks for, apart from the maintainer's own.
const MOVE_READS_FROM: u64 = 1 << 40;

/// The `rechecks` key of the look for a replaced stop that still rests on side `key` (TEAL-1122).
fn both_rest_key(key: &str) -> String {
    format!("both-rest\u{0}{key}")
}

/// The maintainer's warnings a trader must hear with the app closed, where reduce-only is not enforced: a stop
/// they speak of can open a position, or part of the position has none.
const TOLD_WARNINGS: [&str; 7] = [
    "trade.enforced-risk-runtime-auto-place-refused",
    "trade.enforced-risk-runtime-auto-move-failed",
    "trade.enforced-risk-runtime-auto-part-uncovered",
    "trade.enforced-risk-runtime-auto-stop-too-large",
    "trade.enforced-risk-runtime-auto-leftover-stop",
    "trade.enforced-risk-runtime-auto-leftover-stop-manual",
    "trade.enforced-risk-runtime-auto-stop-past",
];

/// The account's policy as a client delivers it (§14), under the router's revision. Each member is
/// the stored settings value.
#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Delivery {
    pub revision: u64,
    /// `trade.enforcedRiskMode`.
    #[serde(default)]
    pub mode: Value,
    /// `trade.enforcedRiskPlannedStops`.
    #[serde(default)]
    pub planned_stops: PlannedStops,
    /// `trade.enforcedRiskAutoStopFrozen`.
    #[serde(default)]
    pub frozen: Value,
    /// `trade.enforcedRiskAutoStopExcluded`.
    #[serde(default)]
    pub excluded: Value,
    /// The Auto SL ownership record (TEAL-648).
    #[serde(default)]
    pub owned: Value,
    /// The client sent no records, so it is no policy to act on: without the exclusions the
    /// resident would manage positions the trader keeps out of Auto SL.
    #[serde(skip)]
    pub mode_only: bool,
    /// `mode_only` because the client could not send its records: the ones held may be out of date.
    #[serde(skip)]
    pub unsendable: bool,
    /// The key the account's pages know it by between devices (`envelope::RiskPolicy::lease`).
    #[serde(skip)]
    pub lease: Option<String>,
    /// Held until the resident applied it (`Running::risk_policy_in_transit`).
    #[serde(skip)]
    pub transit: Option<Arc<()>>,
}

/// Who holds the account live, as the resident reads it (TEAL-838).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Presence {
    /// Any client holds it live: they hear the holds record and the writer.
    pub live: bool,
    /// A live client maintains Auto SL itself (it did not say it stands down): the resident yields.
    pub writing: bool,
    /// Holds ever recorded for a client that maintains (`Holding::maintaining_holds`).
    pub maintaining_holds: u64,
}

/// Who maintains the account's Auto SL stops (§15.1 `autoStopWriter`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Writer {
    Resident,
    Client,
}

/// An orders read a first stop waits on.
struct AskedRead {
    symbol: String,
    /// Asks not answered yet, each marked so the port settles its pre-dispatch refusal.
    asks: Vec<(CommandFuture, Mark)>,
    /// Why the latest answered ask was refused.
    refused: Option<String>,
}

/// What the algo host tells the maintainer.
pub enum Input {
    Deliver(Box<Delivery>),
    /// A socket joined: holders changed.
    Joined,
    /// A holder left (released, or parked on a socket close): the next round re-reads the
    /// writer, so a takeover and its settle start now, not at the next idle round.
    Left,
    /// Whole orders a client or an algo is sending (`watch_whole_orders`), by their watch's key.
    WholeOrdersSent(u64, Vec<SentWholeOrder>),
    WholeOrdersAnswered(u64, WholeOrdersAnswer),
    /// The account is being disposed: write nothing more.
    Stop,
}

/// An order on its way that changes whose whole stop rests on a side (TS sendTraderFullStops and
/// createStopLossOrder): the trader's own whole stop, which takes the slot from the resident's, or
/// a take profit on a venue whose engine places a resting whole stop again beside it (WOO, BloFin).
#[derive(Clone, Debug, PartialEq)]
pub struct SentWholeOrder {
    pub symbol: String,
    /// The position side it closes.
    pub side: PositionSide,
    pub amount: f64,
    pub close: bool,
    /// The trader's stop; else a take profit.
    pub stop: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub enum WholeOrdersAnswer {
    /// The ids the placement's answer named.
    Placed(Vec<String>),
    /// Proven to have done nothing (TS: not mayHaveTakenEffect).
    NoEffect,
    Unknown,
}

/// Tells the resident how the whole orders it was told of ended; a drop says nobody knows.
pub struct WholeOrdersWatch {
    key: u64,
    tell: Box<dyn Fn(Input) + Send>,
    answer: WholeOrdersAnswer,
}

impl WholeOrdersWatch {
    /// `ids` is a placement's JSON answer.
    pub fn answered(mut self, ids: &Value) {
        let ids = ids.as_array().into_iter().flatten();
        self.answer =
            WholeOrdersAnswer::Placed(ids.filter_map(Value::as_str).map(str::to_owned).collect());
    }

    pub fn had_no_effect(mut self) {
        self.answer = WholeOrdersAnswer::NoEffect;
    }
}

impl Drop for WholeOrdersWatch {
    fn drop(&mut self) {
        let answer = std::mem::replace(&mut self.answer, WholeOrdersAnswer::Unknown);
        (self.tell)(Input::WholeOrdersAnswered(self.key, answer));
    }
}

/// Called before `orders` go out on `venue`, by anyone but the resident.
pub fn watch_whole_orders(
    venue: &str,
    orders: &[PlaceOrderOpts],
    tell: impl Fn(Input) + Send + 'static,
) -> Option<WholeOrdersWatch> {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let sent: Vec<SentWholeOrder> = orders
        .iter()
        .filter_map(|order| {
            let close = order.close == Some(true);
            let stop = match order.kind {
                engine::OrderType::TakeProfit if pairs_by_replacement(venue) => false,
                engine::OrderType::StopLoss
                    if stop_takes_full_slot(venue, order.amount, close)
                        && !is_auto_stop_client_order_id(order.client_order_id.as_deref()) =>
                {
                    true
                }
                _ => return None,
            };
            Some(SentWholeOrder {
                symbol: order.symbol.clone(),
                side: guarded(order.side),
                amount: order.amount,
                close,
                stop,
            })
        })
        .collect();
    if sent.is_empty() {
        return None;
    }
    let key = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    tell(Input::WholeOrdersSent(key, sent));
    Some(WholeOrdersWatch {
        key,
        tell: Box::new(tell),
        answer: WholeOrdersAnswer::Unknown,
    })
}

/// What a round or a step has yet to note in the policy's state, in the order it was heard.
enum WholeOrdersNote {
    /// With the rows the store showed when it was heard.
    Sent(u64, Vec<SentWholeOrder>, Vec<Rc<Order>>, f64),
    Answered(u64, WholeOrdersAnswer, f64),
}

/// The resident's stops that whole orders in flight found, for their answer.
#[derive(Default)]
struct WholeOrdersInFlight {
    /// Those a take profit will have placed again.
    paired: Vec<Rc<Order>>,
    /// Those a trader's stop took the slot from, handed back if it is refused.
    taken: Vec<(String, String, PositionSide, f64)>,
}

/// What the account lends its maintainer.
#[derive(Clone)]
pub struct Gate {
    /// Whether this account may still write as the resident: it is DELEGATED now (a Cosigned
    /// choice moves it off the resident, §15.2) and not yet retired by the registry.
    pub may_write: Arc<dyn Fn() -> bool + Send + Sync>,
    /// Admits one write of the round on the given policy revision: rechecks that the account is
    /// still the registry's published one, `may_write`, that no live client writes, that no
    /// newer revision was delivered and that no maintaining client was held since the settle check
    /// read the given `Presence::maintaining_holds` (#4464 review J2), holds the resident signer
    /// and runs `enqueue`, in one step
    /// under the account's holders lock, so a client attaching, a delivery or retirement lands
    /// wholly before the write is queued or after it. The hold lasts until the write settles, so a
    /// return to COSIGNED waits for it rather than the browser signing it. None: not admitted,
    /// and `enqueue` did not run.
    pub admit: Arc<Admit>,
    /// The newest policy revision delivered to the account (`Account::deliver_risk_policy`),
    /// published before the algo host reads it: a round on an older one yields to it.
    pub delivered: Arc<dyn Fn() -> u64 + Send + Sync>,
    /// The send authority a write admitted on the given policy revision goes out under
    /// (TEAL-872..874). The engine reads it before each signature and IO handoff of the command,
    /// so a write already queued is refused `notSent` once the account is no longer its, once a
    /// client holds it live, once a maintaining client was held since the settle check's count
    /// (the second argument, the one admission is given), once a newer revision was delivered or
    /// once the resident key cannot sign. None: nothing may be sent.
    pub authority: Arc<Authority>,
    /// The account's held placements, kept by the registry so a rebuilt account's resident
    /// (new settings, a replacement) inherits them on the same box; a restart or a move restores
    /// them from the ownership record (TEAL-875, `resident_held_record`).
    pub holds: Holds,
}

/// Placements the store has not confirmed, by `symbol\0side` (`side_key`): that side is not
/// maintained, so nothing is placed, moved or cancelled on it.
pub type Holds = Arc<std::sync::Mutex<HeldSides>>;

#[path = "resident_held_record.rs"]
mod held_record;
pub use held_record::HeldSides;

/// Admits one write, running its `enqueue` (see `Gate::admit`).
pub type Admit = dyn Fn(u64, u64, &mut dyn FnMut()) -> Option<WriteHold> + Send + Sync;

/// Keeps a command marked as the resident's on the algo port while it lives (`Resident::mark`).
pub type Mark = Box<dyn std::any::Any>;

/// A write's send authority (see `Gate::authority`).
pub type Authority = dyn Fn(u64, u64) -> Option<safe_cex_algos::CommandAuthority> + Send + Sync;

/// An authority that admits every send, for tests that do not fence one.
#[cfg(test)]
pub(crate) fn authorizing() -> Arc<Authority> {
    Arc::new(|_, _| {
        Some(Arc::new(|| {
            Some(Box::new(()) as safe_cex_algos::AuthorityGuard)
        }))
    })
}

/// Keeps the account's signer on the resident key while it lives.
pub type WriteHold = Box<dyn std::any::Any>;

/// The box flag, read once per process (`Config::from_env` refuses a malformed value at startup).
pub fn enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| crate::config::resident_auto_stop_from_env().unwrap_or(false))
}

/// A venue error's typed fields for Auto SL telemetry (TEAL-631): closed values and the venue's code.
fn failure_fields(error: &VenueError) -> FailureFields {
    let closed = |value: serde_json::Result<Value>| {
        value
            .ok()
            .and_then(|value| value.as_str().map(str::to_owned))
    };
    FailureFields {
        outcome: error
            .outcome
            .and_then(|outcome| closed(serde_json::to_value(outcome))),
        kind: error.kind.map(|kind| kind.as_str().to_owned()),
        code: error
            .cause_code
            .and_then(|cause| closed(serde_json::to_value(cause))),
        // as the venue sent it: the BloFin hold compares it, and the crate's `WriteError::of`
        // keeps only a short, plain one in a record
        venue_code: error.venue_code.clone(),
        unprotected: error.protection == Some(Protection::Unprotected),
    }
}

/// TS mayHaveTakenEffect: a refusal the venue or the engine proved, with no order it kept, did
/// nothing; anything else may rest.
fn may_have_taken_effect(error: &VenueError) -> bool {
    if error
        .partial
        .as_ref()
        .is_some_and(|partial| !partial.order_ids.is_empty())
    {
        return true;
    }
    !matches!(error.outcome, Some(Outcome::NotSent | Outcome::Rejected))
}

// `risk.autoStop.failed` reasons (TEAL-984), closed in the events crate: the engine proved the
// stop unsent, the venue refused it, or its answer leaves it unknown (its side held, the stop
// perhaps resting).
use tealstreet_events::v1::{
    AUTO_STOP_NOT_SENT as NOT_SENT, AUTO_STOP_UNCONFIRMED as UNCONFIRMED,
    AUTO_STOP_VENUE_REJECTED as VENUE_REJECTED,
};

fn failure_reason(error: &VenueError) -> &'static str {
    if may_have_taken_effect(error) {
        UNCONFIRMED
    } else if error.outcome == Some(Outcome::NotSent) {
        NOT_SENT
    } else {
        VENUE_REJECTED
    }
}

/// The position a stop of this side protects.
fn event_side(long: bool) -> EventPositionSide {
    if long {
        EventPositionSide::Long
    } else {
        EventPositionSide::Short
    }
}

fn position_side(stop: engine::OrderSide) -> EventPositionSide {
    match stop {
        engine::OrderSide::Sell => EventPositionSide::Long,
        engine::OrderSide::Buy => EventPositionSide::Short,
    }
}

/// The policy copy the resident keeps: the highest revision delivered, with every delivery's ownership.
struct Policy {
    revision: u64,
    state: AutoStopState,
    planned: PlannedStops,
}

impl Policy {
    fn of(delivery: &Delivery, account: &str) -> Self {
        let mut state = AutoStopState::new(
            with_enforced_risk_defaults(&delivery.mode),
            &Value::Null,
            &delivery.frozen,
            &delivery.excluded,
        )
        .resident();
        state.merge_stored_owned(&delivery.owned, account);
        Policy {
            revision: delivery.revision,
            state,
            planned: delivery.planned_stops.clone(),
        }
    }

    /// Ownership copies merge independently of policy revisions. A newer revision also replaces
    /// the policy, planned stops, exclusions and frozen max loss: only a client that holds the
    /// account delivers, so its freeze is the one for the trade now open.
    /// One at the same revision brings the exclusions and planned stops alone: saving those never
    /// raises the revision.
    fn take(&mut self, delivery: &Delivery, account: &str) {
        self.state.merge_stored_owned(&delivery.owned, account);
        if delivery.revision < self.revision {
            return;
        }
        if delivery.revision == self.revision {
            self.state.set_auto_stop_excluded(&delivery.excluded);
            self.planned = delivery.planned_stops.clone();
            return;
        }
        self.revision = delivery.revision;
        self.state.mode = with_enforced_risk_defaults(&delivery.mode);
        self.state.set_frozen_max_loss(&delivery.frozen);
        self.state.set_auto_stop_excluded(&delivery.excluded);
        self.planned = delivery.planned_stops.clone();
    }
}

/// One read of the store in the crate's types (TS `exchange.store`), with one symbol's market and
/// book.
struct Snapshot {
    venue: String,
    orders: Vec<Rc<Order>>,
    positions: Vec<HostPosition>,
    native: BTreeMap<String, f64>,
    positions_loaded: bool,
    balance_loaded: bool,
    positions_requested_at: Option<f64>,
    positions_undated: u64,
    orders_loaded: bool,
    /// Read, stale or not, where `orders_loaded` also asks for the venue's coverage.
    orders_list_read: bool,
    orders_stale: bool,
    positions_stale: bool,
    account_orders_read_at: Option<f64>,
    orders_read_covers: Vec<OrdersReadCover>,
    market: Option<Market>,
    amount_limits: AmountLimits,
    book: Option<Book>,
}

/// What the store says of the account's balance.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BalanceRead {
    Read,
    Unread,
    /// Loaded as NaN or infinity: no reading either (TEAL-1058).
    NotFinite,
}

impl BalanceRead {
    fn of(store: &AlgoStore) -> Self {
        match &store.balance {
            Some(balance) if store.loaded.is_some_and(|loaded| loaded.balance) => {
                if (balance.total + balance.upnl).is_finite() {
                    BalanceRead::Read
                } else {
                    BalanceRead::NotFinite
                }
            }
            _ => BalanceRead::Unread,
        }
    }
}

/// How the account's balance reads, and that of the currencies its trades are priced from
/// (NX `unreadMarkets`): one bad currency holds back only its own markets (TEAL-1091).
#[derive(Clone, Debug, PartialEq, Eq)]
struct BalanceReads {
    account: BalanceRead,
    /// Margin currencies no finite number, of the managed markets with a position or an opening
    /// order whose max loss is a share of the balance. Looked at only once a balance is loaded.
    not_finite: BTreeSet<String>,
    /// Of the same markets, and those whose max loss was saved with no currency (TEAL-1162), the ones
    /// with nothing to price from: a coin the venue lists no row for yet (`lacks_margin_row`), or no
    /// row of their own beside a total that is no finite number.
    missing: BTreeSet<String>,
    /// Of the same markets, those with no row of their own that are priced from the account's total.
    from_total: BTreeSet<String>,
}

impl BalanceReads {
    fn of(store: &AlgoStore, account: &str, policy: Option<&Policy>) -> Self {
        let mut reads = BalanceReads {
            account: BalanceRead::of(store),
            not_finite: BTreeSet::new(),
            missing: BTreeSet::new(),
            from_total: BTreeSet::new(),
        };
        let Some(state) = policy.map(|policy| &policy.state) else {
            return reads;
        };
        let by_balance = matches!(
            resolve_enforced_risk_account(&state.mode, account),
            AccountPolicy::Enforced(enforced)
                if matches!(enforced.max_loss, MaxLoss::PercentOfAdjustedBalance { .. })
        );
        if reads.account == BalanceRead::Unread {
            return reads;
        }
        // read on every balance change while a currency is bad, so without the option symbols a venue may list
        let extras = StoreExtras {
            currency_balances: store.currency_balances.clone(),
            ..StoreExtras::default()
        };
        let held = store.positions.iter().filter(|p| p.contracts != 0.0);
        let opening = store.orders.iter().filter(|o| !o.reduce_only);
        let symbols: BTreeSet<&str> = held
            .map(|p| p.symbol.as_str())
            .chain(opening.map(|o| o.symbol.as_str()))
            .collect();
        for symbol in symbols {
            let Some(listed) = store.markets.get(symbol) else {
                continue;
            };
            let market = market_of(listed, store.option_symbols.contains(symbol));
            if !state.auto_stop_active(account, Some(&market), &store.venue) {
                continue;
            }
            // a fixed max loss needs no balance, but one saved without its currency is only read beside its coin's
            if !by_balance
                && !(state.saved_without_currency(account, symbol)
                    && lacks_margin_row(&extras, &market))
            {
                continue;
            }
            let slice = balance_slice(store.balance.as_ref(), &extras, &market);
            let total_bad = reads.account == BalanceRead::NotFinite;
            let own_row = has_margin_row(&extras, &market);
            let currencies = if lacks_margin_row(&extras, &market) || (total_bad && !own_row) {
                &mut reads.missing
            } else if slice.is_some_and(|slice| !(slice.total + slice.upnl).is_finite()) {
                &mut reads.not_finite
            } else if !own_row {
                &mut reads.from_total
            } else {
                continue;
            };
            currencies.insert(get_margin_currency(Some(&market), "").to_owned());
        }
        reads
    }

    fn all_read(&self) -> bool {
        self.account == BalanceRead::Read && self.not_finite.is_empty() && self.missing.is_empty()
    }
}

/// The venue lists a balance of the market's own margin currency, so the account's total prices
/// nothing here.
fn has_margin_row(extras: &StoreExtras, market: &Market) -> bool {
    let currency = get_margin_currency(Some(market), "");
    let rows = extras.currency_balances.as_ref();
    rows.is_some_and(|rows| rows.iter().any(|row| row.currency == currency))
}

fn extras_of(store: &AlgoStore) -> StoreExtras {
    StoreExtras {
        currency_balances: store.currency_balances.clone(),
        option_symbols: store.option_symbols.iter().cloned().collect(),
        ..StoreExtras::default()
    }
}

fn positive(value: f64) -> Option<f64> {
    (value.is_finite() && value > 0.0).then_some(value)
}

fn positions_of(store: &AlgoStore) -> Vec<HostPosition> {
    store
        .positions
        .iter()
        .map(|p| HostPosition {
            position: position_of(p, None),
            liquidation_price: positive(p.liquidation_price),
        })
        .collect()
}

/// Each order's remaining native size, by id.
fn native_of(store: &AlgoStore) -> BTreeMap<String, f64> {
    store
        .orders
        .iter()
        .filter_map(|o| Some((o.id.clone(), o.extra.as_ref()?.remaining_native?)))
        .collect()
}

/// TS followClosed (TEAL-1071): follows the account's open trades on the store as it is now; true when
/// one's max loss was dropped.
fn follow_closed_trades(
    state: &mut AutoStopState,
    store: &AlgoStore,
    account: &str,
    private_live: bool,
) -> bool {
    if !state.has_open_frozen_max_loss(account) {
        return false;
    }
    let loaded = store.loaded.unwrap_or_default();
    let view = TradesView {
        positions: &positions_of(store),
        positions_loaded: loaded.positions,
        positions_cover: &|symbol| store.positions_complete_for(symbol),
        positions_stale: loaded.positions_stale,
        balance_loaded: loaded.balance,
        live: lists_live(private_live, loaded.orders_stale, loaded.positions_stale),
        positions_requested_at: store.positions_requested_at,
        positions_undated: store.positions_undated,
        has_market: &|symbol| store.markets.contains_key(symbol),
    };
    state.follow_closed_trades(account, None, &view, executor::now_ms())
}

/// TS readSidePosition: one side of a `readPositions` answer.
fn side_position(read: &FreshRead, symbol: &str, side: PositionSide) -> SidePosition {
    if read.skipped.iter().any(|skipped| skipped == symbol) {
        return SidePosition::Unlisted;
    }
    let open = read
        .open
        .iter()
        .any(|row| row.symbol == symbol && row.side == side_name(side) && row.contracts != 0.0);
    if open {
        SidePosition::Open
    } else {
        SidePosition::Flat
    }
}

/// The positions tables and row changes counted, what the store had loaded, and whether the private
/// connection was up.
type Followed = (
    Option<f64>,
    u64,
    engine::UpdateIds,
    Option<engine::Loaded>,
    bool,
);

/// A positions read on its way, with the sides it was asked for and when.
type SideRead = std::pin::Pin<Box<dyn Future<Output = (Vec<SideAsk>, f64, Option<FreshRead>)>>>;

impl Snapshot {
    fn read(
        store: &AlgoStore,
        account: &str,
        policy: &Policy,
        symbol: Option<&str>,
        landed: &LandedFills,
        at: f64,
        coverage: OrderCoverage,
    ) -> Self {
        let trade = symbol.and_then(|symbol| read_trade(store, &extras_of(store), symbol));
        let book = trade.as_ref().map(|trade| {
            read_store_book(
                trade,
                account,
                resolve_enforced_risk_account(&policy.state.mode, account),
                Some(&policy.planned),
                Vec::new(),
                Some(landed),
                at,
            )
        });
        let loaded = store.loaded.unwrap_or_default();
        Snapshot {
            venue: store.venue.clone(),
            orders: store.orders.iter().map(|o| Rc::new(order_of(o))).collect(),
            positions: positions_of(store),
            native: native_of(store),
            positions_loaded: loaded.positions,
            // raw, as in `follow_closed_trades`: a total that is no number still proves the list read
            balance_loaded: loaded.balance,
            positions_requested_at: store.positions_requested_at,
            positions_undated: store.positions_undated,
            orders_loaded: match symbol {
                Some(symbol) => coverage.covers_symbol(store, symbol),
                None => coverage.covers(store),
            },
            orders_list_read: loaded.orders,
            orders_stale: match symbol {
                Some(symbol) => store.orders_stale_for(symbol),
                None => store.orders_stale_everywhere(),
            },
            positions_stale: loaded.positions_stale,
            account_orders_read_at: store.account_orders_read_at,
            orders_read_covers: store.orders_read_covers.clone(),
            amount_limits: symbol
                .and_then(|symbol| store.markets.get(symbol))
                .map_or_else(AmountLimits::default, |market| AmountLimits {
                    min: market.limits.amount.min,
                    max: market.limits.amount.max,
                }),
            market: trade.map(|trade| trade.market),
            book,
        }
    }
}

fn side_name(side: PositionSide) -> &'static str {
    match side {
        PositionSide::Long => "long",
        PositionSide::Short => "short",
    }
}

/// TS createStopLossOrder for an auto stop: reduce-only, triggered at `price`, good till
/// cancelled; `amount` 0 is a Full stop.
fn engine_side(side: OrderSide) -> engine::OrderSide {
    match side {
        OrderSide::Buy => engine::OrderSide::Buy,
        OrderSide::Sell => engine::OrderSide::Sell,
    }
}

/// TEAL-871: the auto stop tag a resident stop carries, on the venues whose adapter keeps a caller id
/// on one standalone stop and maps it back onto that order's rows (`CLIENT_ORDER_IDS.md`,
/// Standalone stops; Hyperliquid honors every shape; Bitrue on one unsplit stop, its README
/// "Auto stop loss replacement"). OKX and BloFin merge a Full stop with the
/// opposite Full leg and refuse that merge for a caller id, so only their sized stops carry one; an
/// order the venue would split carries none. Elsewhere the stop goes untagged and an uncertain
/// placement of it holds its side until a restart or move (`Unresolved`).
fn auto_stop_tag(venue: &str, amount: f64, max_amount: f64) -> Option<String> {
    if max_amount > 0.0 && amount > max_amount {
        return None;
    }
    let mut bytes = [0u8; 29];
    getrandom::getrandom(&mut bytes).ok()?;
    let minted = match venue {
        "hyperliquid" => format!(
            "0x{}",
            bytes[..16]
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect::<String>()
        ),
        "okx" | "okxdemo" | "okxeu" | "okxeudemo" | "blofin" if amount <= 0.0 => return None,
        // `ts` + 29 alphanumerics: tagged `tsasl` + 26, within these venues' 32 and Bitrue's 31
        "okx" | "okxdemo" | "okxeu" | "okxeudemo" | "blofin" | "bitget" | "bitgetusdc"
        | "bitgetinverse" | "bitrue" => {
            const ALPHANUMERIC: &[u8] =
                b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";
            let suffix: String = bytes
                .iter()
                .map(|b| ALPHANUMERIC[usize::from(*b) % ALPHANUMERIC.len()] as char)
                .collect();
            format!("ts{suffix}")
        }
        _ => return None,
    };
    tag_auto_stop_client_order_id(Some(&minted))
}

/// The random UUID a resident's order read tokens carry, as a page mints one per engine.
fn read_namespace() -> Option<String> {
    let mut bytes = [0u8; 16];
    getrandom::getrandom(&mut bytes).ok()?;
    let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    Some(format!(
        "{}-{}-{}-{}-{}",
        &hex[..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..]
    ))
}

/// The token of the resident's `read`th orders read (TS `requestOrdersRead`).
fn read_token(namespace: &str, read: u64) -> String {
    format!("{namespace}-{read:012x}")
}

fn stop_order(
    venue: &str,
    symbol: &str,
    side: OrderSide,
    price: f64,
    amount: f64,
    tag: Option<String>,
    replaces: Option<String>,
) -> PlaceOrderOpts {
    PlaceOrderOpts {
        symbol: symbol.to_owned(),
        kind: engine::OrderType::StopLoss,
        side: engine_side(side),
        amount,
        price: Some(price),
        trigger_price: Some(price),
        max_slippage_pct: None,
        stop_loss: None,
        take_profit: None,
        reduce_only: Some(true),
        time_in_force: Some(engine::TimeInForce::GoodTillCancel),
        trigger_type: None,
        tp_trigger_type: None,
        // TEAL-755: mark where the venue offers it. A standalone stop reads its source from here.
        sl_trigger_type: auto_stop_trigger(venue, symbol),
        client_order_id: tag,
        close: None,
        stp_mode: None,
        bybit_bbo: None,
        bybit_slippage_tolerance_ticks: None,
        implied_volatility: None,
        attached_stop_scope: None,
        replaces_order_id: replaces,
    }
}

/// Coinbase spot holds no position for a stop to protect, and its engine refuses every stop amend.
fn refuses_auto_stops(venue: &str) -> bool {
    venue == "coinbasespot"
}

/// One side's stop that should move and waits for a current price.
struct PriceWait {
    since: f64,
    seen: f64,
    told: bool,
}

/// The resident's Auto SL maintainer for one account, run on its algo host's thread.
pub(crate) struct Resident {
    port: Rc<dyn AccountPort>,
    account: String,
    owner: String,
    gate: Gate,
    /// Who holds the account live.
    held_live: Box<dyn Fn() -> Presence>,
    /// The account's private connection is up (TS `store.socketHealth`).
    private_live: Box<dyn Fn() -> bool>,
    /// Sends a frame to every live holder.
    broadcast: Box<dyn Fn(String)>,
    /// Tells pages that never attach to this box which stops it places (TEAL-1248).
    cover: Option<crate::event_link::CoverTeller>,
    /// The key those pages know the account by, from the policy a client delivered.
    lease: Option<String>,
    /// Sides, as `failed` keys them, whose latest placement did not land, with when the cover ends.
    unplaced: BTreeMap<(String, bool), f64>,
    /// Since when it waits for lists it may place on (epoch ms).
    blind_since: Option<f64>,
    /// It cannot place its stops, so it says it covers none; it keeps trying (`page_places`).
    withheld: bool,
    /// A page placed the stops while the cover was withheld.
    page_placed: bool,
    /// The last round left the stops to that page.
    yielding: bool,
    /// Stops of its own that page leaves resting with no position behind them, by id.
    orphans: BTreeMap<String, Orphan>,
    /// Set by the algo host when the account's disposal begins.
    stopped: Rc<Cell<bool>>,
    /// Taken out for the length of a round; see `delivered`.
    policy: Option<Policy>,
    /// A client delivered the policy: the writer gate, read while a round holds `policy`.
    delivered: bool,
    /// When the orders were last asked for because of a lost stop (epoch ms).
    lost_asked_at: f64,
    /// The revision of a policy only its mode is known of, or whose records a client could not send:
    /// until a client delivers that one or a later one whole, the clients write.
    mode_only: Option<u64>,
    maintainer: MaintainerState,
    /// Names this resident's order reads (`read_token`); None without OS randomness, and then no
    /// first stop waits on one.
    read_namespace: Option<String>,
    /// The order reads asked for, by the maintainer's number.
    reads: BTreeMap<u64, AskedRead>,
    /// Symbols whose engine cannot prove an orders read.
    unprovable: BTreeSet<String>,
    /// The maintainer's standing warning on each side (`m`), and whether the clients were told the
    /// side has no stop.
    warnings: BTreeMap<String, (RuntimeMessage, bool)>,
    /// Told to the clients once the stop now being sent is placed.
    unproven: Option<String>,
    /// Venue key `k`, or its `retry_key` -> when its recheck is due (epoch ms).
    rechecks: BTreeMap<String, f64>,
    /// The sides held when this round planned (#4464 review H, I).
    planned_held: BTreeSet<String>,
    /// Symbols holding a position that had no positive price at the last round: the ticker that
    /// first prices one wakes the maintainer, which otherwise ignores tickers.
    unpriced: BTreeSet<String>,
    /// When each symbol's old price was last read again for a first stop.
    price_reads: BTreeMap<String, f64>,
    /// Since when, and until when last seen, each side's stop waits for a current price to move.
    price_waits: BTreeMap<String, PriceWait>,
    /// The balances as the last round read them: while one is no reading, the frame that changes
    /// that wakes the next (TEAL-1039).
    balances: BalanceReads,
    /// Per currency, whether a round last saw the venue list it; false once the journal said its
    /// markets are priced from the account's total.
    margin_rows: BTreeMap<String, bool>,
    /// The last round ran without `both_lists_current`, so what waits for them needs another.
    awaits_lists: bool,
    /// The same for the positions alone: what waits on them does not also wait for the orders (TEAL-1099).
    awaits_positions: bool,
    writer: Writer,
    /// Who the last round acted as: `writer` can change between rounds, when a joiner is answered.
    acting: Writer,
    /// A live client heard `client` (or maintained) since the resident last acted: it may have a
    /// placement in flight when the resident takes over.
    client_may_write: bool,
    /// The resident's first write after taking over waits until then (epoch ms).
    settle_until: f64,
    /// A write waits on the venue: joiners hear the writer the resident acts as, and a change is
    /// sent once that write settles, so no page writes beside an unanswered stop.
    writing_out: bool,
    /// `Presence::maintaining_holds` as last read.
    maintaining_seen: Option<u64>,
    /// A socket joined since the writer was last sent: send it even if it did not change.
    readvertise: bool,
    /// Positions reads not answered yet (TEAL-1071).
    side_reads: FuturesUnordered<SideRead>,
    /// The last read asked for after a failed move.
    move_reads: u64,
    /// What the account's trades were last followed on.
    followed: Option<Followed>,
    /// That refusal was logged for this account.
    venue_refusal_logged: bool,
    /// Read by `run`, and by `send` so a delivery queued during a round ends that round.
    inputs: Option<mpsc::UnboundedReceiver<Input>>,
    /// Deliveries taken during a round, applied before the next.
    queued: Vec<Delivery>,
    /// The gate's `holds`.
    unresolved: Holds,
    /// The policy revision the running round maintains.
    round_revision: u64,
    /// Marks a command as the resident's on the algo port, which then settles the account's own
    /// pre-dispatch refusal of it and keeps its partial-effect evidence (other algos keep theirs).
    mark: Box<dyn Fn(CommandId) -> Mark>,
    /// Whether the native account still shows the order view a hold release relies on; given
    /// only on a venue that tells its unreadable orders, so `coverage` is `Current` (TEAL-935).
    check_order_view: Option<OrderViewCheck>,
    coverage: OrderCoverage,
    /// A round stopped on an order list that is not current; the next covering frame wakes it.
    waiting_for_orders: Option<OrderWait>,
    /// The symbols alone held back, by an order of theirs the venue lists and the SDK can't read
    /// (TEAL-992). Every other symbol is maintained meanwhile.
    waiting_symbols: BTreeMap<String, OrderWait>,
    /// When a wait was last logged (epoch ms).
    order_wait_logged_at: f64,
    /// Held sides already warned about, so a planner retrying one each round warns once.
    warned: BTreeSet<String>,
    /// The confirmed stops on this box already taken on (`take_on_confirmed`).
    taken_on: BTreeSet<(String, String, &'static str)>,
    /// The holds record change last sent to live holders (`auto-stop-owned`); None resends.
    published: Option<u64>,
    /// Sends a `risk.*` event body to the user's hub (TEAL-984, `AlgoNotify::push_risk`).
    risk: Box<dyn Fn(AccountBody)>,
    /// Sides whose `risk.autoStop.failed` went out: once per side until a stop of it rests or it
    /// goes flat (`REALTIME_EVENTS_v1` §6.4), so a retrying side never pushes every attempt.
    failed: Alerted,
    /// The stops being replaced where reduce-only is not enforced, by `side_key`.
    replacing: BTreeMap<String, Replacing>,
    /// Sides whose maintainer warned where reduce-only is not enforced, not told yet, with the stop's price.
    warned_sides: BTreeMap<String, (String, engine::OrderSide)>,
    /// The account's private connection.
    connection: Box<dyn Fn() -> Connection>,
    /// Clients' whole orders heard of and not noted yet, and those noted and not answered yet.
    /// Which filled lots the positions hold, so a part-filled entry counts once (TEAL-1150).
    landed: LandedFills,
    whole_order_notes: Vec<WholeOrdersNote>,
    whole_orders: BTreeMap<u64, WholeOrdersInFlight>,
}

/// Alerted sides, by symbol and whether the side is long, each with the ids of the owned stops
/// already working on it when it failed: only a stop not among them re-arms it, so a refused move
/// or top-up placed beside a resting stop never repeats the alert.
type Alerted = BTreeMap<(String, bool), BTreeSet<String>>;

/// A write that is or may be in effect but the store has not shown (TEAL-898: amends and cancels
/// as well as placements). A placement is held by the ids its answer returned, an unknown one (or
/// an empty acknowledgement) by none; an amend or cancel by the ids it targets. It never lapses on
/// time, since the engine's uncertain-placement fence admits enforced reduce-only orders, and
/// nothing on its side is written meanwhile, so an unknown write is never resent. A tagged
/// placement is also found by its auto stop tag (TEAL-871): a row carrying it is that order, and
/// its id is kept once a settled row shows it. With neither, nothing correlates a later row to it,
/// so it holds that side until a later orders list shows no stop there at all (`lost_gone`). A
/// row's absence ends no other hold. A rebuilt account on this box keeps it, and a restart or move
/// restores it from the ownership record (`restored`).
pub struct Unresolved {
    symbol: String,
    side: engine::OrderSide,
    ids: BTreeSet<String>,
    /// The auto stop tag a placement was sent with (`auto_stop_tag`).
    tag: Option<String>,
    write: Pending,
    /// Restored from the ownership record, or released in it by another box (TEAL-875): when it
    /// was recorded held.
    restored: Option<f64>,
    /// When this box held it: a read asked long enough after it can prove it did not land.
    since: f64,
    /// Names the write that took it: a write's answer settles only its own holds (#4464 review J1).
    token: u64,
    /// The price a placement was sent at, for its alert. Unknown after a restart: the record keeps none.
    price: Option<f64>,
    /// Its `risk.autoStop.failed` went out: one a stop, at 15 s or as its hold ends (TEAL-1087).
    told: bool,
    /// A move whose outcome is unknown (TEAL-1617).
    failed_move: Option<FailedMove>,
}

fn f64_max(latest: Option<f64>, at: f64) -> Option<f64> {
    Some(latest.map_or(at, |latest| latest.max(at)))
}

/// What the lists asked for since a move of unknown outcome ended have shown.
struct FailedMove {
    ended: f64,
    /// When the first list that showed no stop on the side was asked for.
    none_at: Option<f64>,
    /// The latest reads asked for, by the token that proves one, and when.
    reads: Vec<(String, f64)>,
    /// When the next lists are asked for, and how long after that the ones after them: a list that stays out of date
    /// is asked for less often.
    ask_at: f64,
    delay: f64,
}

/// An accepted replacement whose old stop still rests: together they may close more than the position holds,
/// which opens a position the other way where reduce-only is not enforced.
struct Replacing {
    symbol: String,
    side: engine::OrderSide,
    old: String,
    /// The new stop's price.
    price: f64,
    since: f64,
}

/// A stop with no position behind it, since when it was seen so and what the store had read by then.
struct Orphan {
    since: f64,
    undated: u64,
    again_at: f64,
    delay: f64,
    told: bool,
}

/// A placement the venue may have taken and no orders read has shown: its symbol, stop side and price.
type Missed = (String, engine::OrderSide, Option<f64>);

/// What `settle_shown` found.
#[derive(Default)]
struct Settled {
    /// Group fill evidence settled a hold.
    group_filled: bool,
    /// The placements whose hold ended with none of their stops seen, and nobody told.
    missed: Vec<Missed>,
    /// The sides a failed move left without a stop, by the side of that stop.
    without: Vec<(String, engine::OrderSide)>,
}

/// The write a hold waits on.
enum Pending {
    /// One of its ids filled: once no row of it is live and its position side is flat, it ended.
    Place { filled: bool },
    /// In effect once a working row of it shows the amended trigger or amount. A row at the old
    /// values proves nothing: the amend may still land.
    Amend {
        price: Option<f64>,
        amount: Option<f64>,
    },
    /// In effect once no row of it is live.
    Cancel,
}

/// How a held placement stands in an authoritative read of the account's orders.
enum Reconciled {
    /// Resting: the ids of the working protective stops of its symbol and side that are its own.
    Resting(Vec<String>),
    /// Ended: a row of it closed or cancelled, or one of its ids filled, no row of it is live
    /// and the position it guarded is flat. A partial fill of a stop not yet shown stays held.
    Ended,
    /// The stop's group filled even if no order row changed to wake maintenance.
    GroupFilled,
    /// A cancel nobody knows the outcome of did not land: a list asked for since still shows the stop.
    NotTaken,
}

/// The venue's engine lists an order itself as its placement is accepted, so where a second stop can open a
/// position (Coinbase futures) a row alone does not show that the new stop rests.
fn lists_its_own_sends(store: &AlgoStore, symbol: &str) -> bool {
    !enforces_reduce_only(&store.venue, symbol)
}

impl Unresolved {
    fn new(symbol: &str, side: engine::OrderSide, ids: BTreeSet<String>) -> Self {
        Self::of(symbol, side, ids, Pending::Place { filled: false })
    }

    /// A placement sent with `tag` (TEAL-871).
    fn placed(
        symbol: &str,
        side: engine::OrderSide,
        ids: BTreeSet<String>,
        tag: Option<String>,
        price: f64,
    ) -> Self {
        Unresolved {
            tag,
            price: Some(price),
            ..Self::new(symbol, side, ids)
        }
    }

    fn of(symbol: &str, side: engine::OrderSide, ids: BTreeSet<String>, write: Pending) -> Self {
        Unresolved {
            symbol: symbol.to_owned(),
            side,
            ids,
            tag: None,
            write,
            restored: None,
            price: None,
            told: false,
            failed_move: None,
            since: executor::now_ms(),
            token: {
                static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
                NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            },
        }
    }

    /// The current lists show its position open and no stop on that side, under any id.
    fn shows_none(&self, store: &AlgoStore) -> bool {
        use engine::OrderStatus::{Canceled, Closed};
        let guards = guarded(self.side);
        OrderCoverage::Current.covers_symbol(store, &self.symbol)
            && open_on(store, &self.symbol, guards, OrderCoverage::Current) == Some(true)
            && !store.orders.iter().any(|order| {
                order.side == self.side
                    && !matches!(order.status, Closed | Canceled)
                    && is_loss_stop_for(&order_of(order), &self.symbol, guards)
            })
    }

    /// Whether a failed move left the position without a stop: two lists in a row show none, the first asked for after
    /// the move ended and the second `FAILED_MOVE_READS_MS` later, each with positions as new. Lists can lag, and one
    /// that is out of date or incomplete counts for nothing.
    fn move_left_none(&mut self, store: &AlgoStore) -> bool {
        let none = self.shows_none(store);
        let current = OrderCoverage::Current.covers_symbol(store, &self.symbol);
        let Some(failed) = &mut self.failed_move else {
            return false;
        };
        if !none {
            if current {
                failed.none_at = None;
            }
            return false;
        }
        let from = match failed.none_at {
            Some(first) => first + FAILED_MOVE_READS_MS,
            None => failed.ended,
        };
        let new = |asked: &f64| *asked >= from;
        let proven = failed.reads.iter().filter(|(token, _)| {
            let covers =
                |cover: &OrdersReadCover| cover.token == *token && cover.covers(&self.symbol);
            store.orders_read_covers.iter().any(covers)
        });
        let latest = proven.map(|(_, asked)| *asked).fold(None, f64_max);
        let Some(asked) = f64_max(latest, store.account_orders_read_at.unwrap_or(0.0)).filter(new)
        else {
            return false;
        };
        if !store.positions_requested_at.as_ref().is_some_and(new) {
            return false;
        }
        failed.none_at.replace(asked).is_some()
    }

    /// A hold the ownership record kept across a box restart or move.
    fn restored(symbol: &str, side: engine::OrderSide, ids: BTreeSet<String>, at: f64) -> Self {
        Unresolved {
            restored: Some(at),
            ..Self::new(symbol, side, ids)
        }
    }

    /// A restored hold whose write is past its answer bound ends once an authoritative read of
    /// the orders shows no live protective stop of its symbol and side under any id: nothing of
    /// it can rest. Without this an id-less restored hold would never end.
    fn restored_gone(&self, store: &AlgoStore, now: f64, coverage: OrderCoverage) -> bool {
        use engine::OrderStatus::{Canceled, Closed};
        let guards = match self.side {
            engine::OrderSide::Sell => PositionSide::Long,
            engine::OrderSide::Buy => PositionSide::Short,
        };
        self.restored
            .is_some_and(|at| now - at >= WRITE_ANSWER.as_millis() as f64)
            && coverage.covers_symbol(store, &self.symbol)
            && !store.orders.iter().any(|order| {
                order.side == self.side
                    && !matches!(order.status, Closed | Canceled)
                    && is_loss_stop_for(&order_of(order), &self.symbol, guards)
            })
    }

    /// This box's own placement, its answer lost with nothing to name it by, where a second stop
    /// could not open a position.
    fn lost(&self, venue: &str) -> bool {
        self.restored.is_none()
            && self.uncorrelated()
            && matches!(self.write, Pending::Place { filled: false })
            && enforces_reduce_only(venue, &self.symbol)
    }

    /// When the venue can no longer be about to take the write.
    fn answer_bound(&self) -> f64 {
        self.since + WRITE_ANSWER.as_millis() as f64
    }

    /// A placement of this box's own whose answer named nothing (Bybit, on a lost answer) ends on
    /// the same evidence, from an orders list asked for only after its answer bound: it did not
    /// land, and holding on would leave the position without a stop until it closed.
    fn lost_gone(&self, store: &AlgoStore) -> bool {
        use engine::OrderStatus::{Canceled, Closed};
        let guards = guarded(self.side);
        self.lost(&store.venue)
            && store
                .loaded
                .is_some_and(|loaded| loaded.orders && !loaded.orders_stale)
            && store
                .account_orders_read_at
                .is_some_and(|asked| asked >= self.answer_bound())
            && !store.orders.iter().any(|order| {
                order.side == self.side
                    && !matches!(order.status, Closed | Canceled)
                    && is_loss_stop_for(&order_of(order), &self.symbol, guards)
            })
    }

    /// A current orders read shows no row, live or ended, of a placement that names its stop. One
    /// with no id or tag proves nothing by being absent, nor does one that filled.
    fn unlisted(&self, store: &AlgoStore) -> bool {
        matches!(self.write, Pending::Place { filled: false })
            && !self.uncorrelated()
            && OrderCoverage::Current.covers_symbol(store, &self.symbol)
            && !store.orders.iter().any(|order| self.names(order))
    }

    /// Whether an order list asked for since shows what its rows do now.
    fn read_since(&self, store: &AlgoStore) -> bool {
        store
            .account_orders_read_at
            .is_some_and(|asked| asked >= self.since.floor())
    }

    /// A row of it may be the engine's own (`lists_its_own_sends`): no list asked for since, and no fill, shows it.
    fn unproven(&self, store: &AlgoStore) -> bool {
        matches!(self.write, Pending::Place { filled: false })
            && lists_its_own_sends(store, &self.symbol)
            && !self.read_since(store)
    }

    /// `unlisted` or `unproven`, or a restored placement no row can be matched to: its answer was lost with the box.
    fn unseen(&self, store: &AlgoStore) -> bool {
        self.unlisted(store)
            || self.unproven(store)
            || self.restored.is_some()
                && self.uncorrelated()
                && matches!(self.write, Pending::Place { filled: false })
                && OrderCoverage::Current.covers_symbol(store, &self.symbol)
    }

    /// What to tell of a placement never seen, unless it was told.
    fn missed(&self) -> Option<Missed> {
        (!self.told && matches!(self.write, Pending::Place { filled: false }))
            .then(|| (self.symbol.clone(), self.side, self.price))
    }

    /// It is not listed by a read asked for a while after its answer: it does not rest (TEAL-1087).
    fn did_not_land(&self, store: &AlgoStore) -> bool {
        self.unlisted(store)
            && store
                .account_orders_read_at
                .is_some_and(|asked| asked >= self.since + WHOLE_PENDING_MS)
    }

    /// `order` is this placement's: under one of its ids, carrying its tag (TEAL-871), or, on a venue that answers with the
    /// group's id and lists the stop under its own (Orderly, TEAL-936), under that group. Only a
    /// stop the venue marks standalone, as an entry's attached stop has the entry as its parent.
    fn names(&self, order: &engine::Order) -> bool {
        self.ids.contains(&order.id)
            || self
                .tag
                .as_deref()
                .is_some_and(|tag| order.client_order_id.as_deref() == Some(tag))
            // Bitunix renames a stop `<order>__<position>__sl` beside a take profit (TEAL-959)
            || shared_order_id_of(&order.id).is_some_and(|id| self.ids.contains(id))
            || order.extra.as_ref().and_then(|extra| extra.stop_scope)
                == Some(engine::StopScope::Standalone)
                && order
                    .parent_id
                    .as_ref()
                    .is_some_and(|group| self.ids.contains(group))
    }

    /// Keeps the id of each settled row carrying its tag, so a later fill names it. A creating row
    /// is an optimistic stand-in (BloFin `creating:<tag>`): its id is no venue order's.
    fn learn_tagged_ids(&mut self, store: &AlgoStore) -> &Self {
        if self.tag.is_none() {
            return self;
        }
        let ids: Vec<String> = store
            .orders
            .iter()
            .filter(|order| {
                order.status != engine::OrderStatus::Creating
                    && order.symbol == self.symbol
                    && order.side == self.side
                    && self.names(order)
            })
            .map(|order| order.id.clone())
            .collect();
        self.ids.extend(ids);
        self
    }

    /// Its standing in `store`, or None while it may still be live and unseen: the orders read
    /// is not yet authoritative, or a row of it is in a transitional state (creating, updating,
    /// cancelling), which the maintainer would not count as protection. An id alone could be
    /// another symbol's order on a venue whose ids are not unique across them.
    fn reconciled(&self, store: &AlgoStore, coverage: OrderCoverage) -> Option<Reconciled> {
        if !coverage.covers_symbol(store, &self.symbol) {
            return None;
        }
        let guards = guarded(self.side);
        let rows: Vec<&engine::Order> = store
            .orders
            .iter()
            .filter(|order| {
                self.names(order)
                    && order.side == self.side
                    && is_loss_stop_for(&order_of(order), &self.symbol, guards)
            })
            .collect();
        use engine::OrderStatus::{Canceled, Closed, Open};
        let live = |order: &&engine::Order| !matches!(order.status, Closed | Canceled);
        let ended = || !rows.iter().any(live) && self.guards_nothing(store, guards, coverage);
        match self.write {
            Pending::Place { filled } => {
                let resting: Vec<String> = rows
                    .iter()
                    .filter(|order| order.status == Open)
                    .map(|order| order.id.clone())
                    .collect();
                if !resting.is_empty() {
                    (!self.unproven(store)).then_some(Reconciled::Resting(resting))
                } else if store.filled_stop_groups.as_ref().is_some_and(|groups| {
                    groups.iter().any(|fill| {
                        fill.symbol == self.symbol
                            && fill.side == self.side
                            && self.ids.contains(&fill.group_id)
                    })
                }) {
                    self.group_stop_gone(store, guards)
                        .then_some(Reconciled::GroupFilled)
                } else if rows
                    .iter()
                    .any(|order| self.terminal_row_ends_place(store, order))
                    // it fired, so the old stop goes at once whatever the side holds now
                    || (filled
                        && rows.is_empty()
                        && (lists_its_own_sends(store, &self.symbol)
                            || self.guards_nothing(store, guards, coverage)))
                {
                    Some(Reconciled::Ended)
                } else {
                    None
                }
            }
            Pending::Amend { price, amount } => {
                let tick = store
                    .markets
                    .get(&self.symbol)
                    .map_or(0.0, |market| market.precision.price);
                let near = |at: f64, to: f64, within: f64| {
                    (at - to).abs() <= within + 1e-9 * to.abs().max(1.0)
                };
                let amended = |order: &&&engine::Order| {
                    order.status == Open
                        && price.is_none_or(|price| near(order.price, price, tick / 2.0))
                        && amount.is_none_or(|amount| {
                            near(order.amount, amount, 0.0) || near(order.remaining, amount, 0.0)
                        })
                };
                let resting: Vec<String> = rows
                    .iter()
                    .filter(|order| amended(order))
                    .map(|order| order.id.clone())
                    .collect();
                if !resting.is_empty() {
                    Some(Reconciled::Resting(resting))
                } else {
                    ended().then_some(Reconciled::Ended)
                }
            }
            Pending::Cancel if !rows.iter().any(live) => Some(Reconciled::Ended),
            Pending::Cancel => (lists_its_own_sends(store, &self.symbol)
                && self.read_since(store)
                && rows
                    .iter()
                    .filter(|order| live(order))
                    .all(|order| order.status == Open))
            .then_some(Reconciled::NotTaken),
        }
    }

    fn terminal_row_ends_place(&self, store: &AlgoStore, order: &engine::Order) -> bool {
        use engine::OrderStatus::{Canceled, Closed};
        // Orderly can inherit Closed from the root, even without a terminal child execution.
        let orderly_group = matches!(
            store.venue.as_str(),
            "orderly" | "woofi" | "kodiakfi" | "mode" | "what"
        ) && !self.ids.contains(&order.id)
            && order
                .parent_id
                .as_ref()
                .is_some_and(|group| self.ids.contains(group));
        if orderly_group {
            order.status == Canceled && self.group_stop_gone(store, guarded(self.side))
        } else {
            matches!(order.status, Canceled | Closed)
        }
    }

    /// A terminal Orderly fill still needs an authoritative view of the group's live legs.
    fn group_stop_gone(&self, store: &AlgoStore, guards: PositionSide) -> bool {
        use engine::OrderStatus::{Canceled, Closed};
        store.loaded.is_some()
            && !store.orders_stale_for(&self.symbol)
            && !store.orders.iter().any(|order| {
                !matches!(order.status, Closed | Canceled)
                    && (self.names(order)
                        || order
                            .parent_id
                            .as_ref()
                            .is_some_and(|group| self.ids.contains(group)))
                    && is_loss_stop_for(&order_of(order), &self.symbol, guards)
            })
    }

    /// A positions read proves its side flat, by the risk crate's `side_open`: an out-of-date read, an incomplete one
    /// with no row of it, or a row of zero contracts with notional left, proves nothing.
    fn guards_nothing(
        &self,
        store: &AlgoStore,
        guards: PositionSide,
        coverage: OrderCoverage,
    ) -> bool {
        proven_flat(store, &self.symbol, guards, coverage)
    }

    #[cfg(test)]
    pub(crate) fn ids(&self) -> &BTreeSet<String> {
        &self.ids
    }

    fn filled_by(&self, fill: &Fill) -> bool {
        self.ids.contains(&fill.order_id) && fill.symbol == self.symbol && fill.side == self.side
    }

    /// Whether its outcome has no id or tag to correlate a row to.
    fn uncorrelated(&self) -> bool {
        self.ids.is_empty() && self.tag.is_none()
    }
}

fn store_lists_current(store: &AlgoStore) -> bool {
    store.loaded.is_some_and(|loaded| {
        both_lists_current(
            loaded.orders,
            loaded.orders_stale,
            loaded.positions,
            loaded.positions_stale,
        )
    })
}

fn store_positions_current(store: &AlgoStore) -> bool {
    store
        .loaded
        .is_some_and(|loaded| loaded.positions && !loaded.positions_stale)
}

/// A positions read proves `side` of `symbol` flat, by the risk crate's `side_open`: an unloaded
/// read, an out-of-date one, one with no row of it that does not cover the market, or a row of zero
/// contracts with notional left, proves nothing.
fn proven_flat(
    store: &AlgoStore,
    symbol: &str,
    side: PositionSide,
    coverage: OrderCoverage,
) -> bool {
    open_on(store, symbol, side, coverage) == Some(false)
}

/// Whether the side is open, by the rows; `None` while they prove neither.
fn open_on(
    store: &AlgoStore,
    symbol: &str,
    side: PositionSide,
    coverage: OrderCoverage,
) -> Option<bool> {
    let loaded = store.loaded.unwrap_or_default();
    let positions: Vec<HostPosition> = store
        .positions
        .iter()
        .map(|position| HostPosition {
            position: position_of(position, None),
            liquidation_price: None,
        })
        .collect();
    let remaining_native = |_: &Order| None;
    let view = StoreView {
        exchange_name: &store.venue,
        orders: &[],
        positions: &positions,
        positions_loaded: loaded.positions,
        balance_loaded: loaded.balance,
        positions_cover: &|symbol| store.positions_complete_for(symbol),
        positions_requested_at: store.positions_requested_at,
        positions_undated: store.positions_undated,
        private_live: false,
        orders_loaded: coverage.covers_symbol(store, symbol),
        orders_list_read: loaded.orders,
        orders_stale: store.orders_stale_for(symbol),
        positions_stale: loaded.positions_stale,
        account_orders_read_at: store.account_orders_read_at,
        orders_read: &|_| OrdersRead::Pending,
        market: None,
        amount_limits: AmountLimits::default(),
        live_book: None,
        remaining_native: &remaining_native,
        count_may_be_low: false,
        price_is_old: false,
    };
    side_open(&view, symbol, side)
}

/// The side a stop of `side` guards.
fn guarded(side: engine::OrderSide) -> PositionSide {
    match side {
        engine::OrderSide::Sell => PositionSide::Long,
        engine::OrderSide::Buy => PositionSide::Short,
    }
}

/// The symbol and side a memory key `m` names.
fn side_of(m: &str) -> (&str, PositionSide) {
    let mut parts = m.rsplitn(3, '\0');
    let side = match parts.next() {
        Some("short") => PositionSide::Short,
        _ => PositionSide::Long,
    };
    (parts.next().unwrap_or_default(), side)
}

/// What clients hear of an open side that shows no stop: the maintainer's own words, but for a
/// refused stop, whose text says the current one is kept.
fn no_stop_notice(m: &str, warning: &RuntimeMessage) -> String {
    let (symbol, side) = side_of(m);
    let text = match warning.params.get("reason") {
        Some(reason) => format!(
            "{symbol} {}: no stop loss shows for this position, and auto stop loss could not set one{}. Check your stops.",
            side_name(side),
            reason.text()
        ),
        None => warning.text.clone(),
    };
    safe_cex_engine::diagnostic::scrub(&text)
}

/// A side's key in `Holds`: its stops' symbol and order side.
fn side_key(symbol: &str, side: engine::OrderSide) -> String {
    format!("{symbol}\0{side:?}")
}

/// Which order list the resident acts on (TEAL-935).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum OrderCoverage {
    /// The venue tells every order that keeps its list stale (`orders.unreadable`): act only on
    /// a list an engine read covers and no gap has since made stale.
    Current,
    /// It may keep its list stale without telling anyone: act on a loaded list, as before
    /// TEAL-935, so the resident never waits silently.
    Loaded,
}

impl OrderCoverage {
    /// The account's list, but for the symbols whose own orders cannot be read: each of those is
    /// asked by `covers_symbol` (TEAL-992).
    fn covers(self, store: &AlgoStore) -> bool {
        store.loaded.is_some_and(|loaded| loaded.orders)
            && (self == OrderCoverage::Loaded || !store.orders_stale_everywhere())
    }

    fn covers_symbol(self, store: &AlgoStore, symbol: &str) -> bool {
        store.loaded.is_some_and(|loaded| loaded.orders)
            && (self == OrderCoverage::Loaded || !store.orders_stale_for(symbol))
    }
}

/// Throttles the journal's wait lines: a flapping list logs one wait a minute.
const ORDER_WAIT_LOG_EVERY_MS: f64 = 60_000.0;
/// A wait this long tells the trader Auto SL is paused; a reconnect's short gap tells nothing.
const ORDER_WAIT_NOTICE_MS: f64 = 60_000.0;

/// A resident waiting for a current order list, since `since` (epoch ms).
struct OrderWait {
    since: f64,
    logged: bool,
}

/// Drops the holds an authoritative read of the orders reconciles: a resting one hands its ids to
/// `state` as the resident's own first, so a successor that inherited the hold moves that stop
/// rather than placing a second. `now` is when the confirming read began: a hold that ages past
/// its deadline later waits for the next.
fn settle_shown(
    holds: &Holds,
    store: &AlgoStore,
    account: &str,
    state: &mut AutoStopState,
    now: f64,
    coverage: OrderCoverage,
    alerted: &mut Alerted,
) -> Settled {
    let mut held = holds
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut settled = Settled::default();
    if held.is_empty() {
        return settled;
    }
    let mut shown_sides = Vec::new();
    let ended = held.end_unlisted(now, store);
    settled
        .missed
        .extend(ended.iter().filter_map(Unresolved::missed));
    held.retain(now, |placement| {
        match placement
            .learn_tagged_ids(store)
            .reconciled(store, coverage)
        {
            None => {
                let none = placement.move_left_none(store);
                if none {
                    (settled.without).push((placement.symbol.clone(), placement.side));
                }
                let gone = none
                    || placement.restored_gone(store, now, coverage)
                    || placement.lost_gone(store);
                if gone {
                    settled.missed.extend(placement.missed());
                }
                !gone
            }
            Some(Reconciled::Resting(shown)) => {
                shown_sides.push(side_key(&placement.symbol, placement.side));
                let scope = (placement.symbol.as_str(), guarded(placement.side));
                // named to a page at the time it was held, so a trader's claim since is the later word
                let held_at = placement.restored.unwrap_or(placement.since);
                for id in placement.ids.iter().chain(&shown) {
                    state.reconcile_held_auto_stop(id, account, scope, held_at);
                }
                // TEAL-984: the side holds its stop again, so a later failure is news
                alerted.remove(&(placement.symbol.clone(), scope.1 == PositionSide::Long));
                false
            }
            Some(Reconciled::Ended) => {
                shown_sides.push(side_key(&placement.symbol, placement.side));
                false
            }
            Some(Reconciled::GroupFilled) => {
                settled.group_filled = true;
                false
            }
            Some(Reconciled::NotTaken) => false,
        }
    });
    held.forget_unlisted(&shown_sides);
    settled
}

/// The report's summary for a held placement.
const PLACEMENT_UNRESOLVED: &str = "resident auto stop placement unresolved; its side is held";
/// The report's summary for a held amend or cancel (TEAL-898).
const CHANGE_UNRESOLVED: &str = "resident auto stop amend or cancel unresolved; its side is held";

/// Reports a held write (`unresolved_report`).
fn report_unresolved(owner: &str, venue: &str, summary: &'static str) {
    let report = unresolved_report(owner, venue, summary);
    crate::state::Log::error(
        &format!(
            "{} user_tag={} venue={venue}",
            report.summary,
            report.user_tag.as_deref().unwrap_or_default()
        ),
        &report,
    );
}

/// A queued write awaiting its answer: dropped before the answer (its task cut short, as a
/// same-box rebuild does), its side stays held, so it is reported as unresolved. Holds the owner,
/// venue and summary to report, None once answered.
struct Unanswered(Option<(String, String, &'static str)>);

/// An aborted resident task (an algo host dispose or router fence) runs no exit path: pages that
/// heard "resident" take Auto SL back now. A panic is said by the algo host's guard instead, since
/// a second panic while unwinding would abort the process.
impl Drop for Resident {
    fn drop(&mut self) {
        if self.writer == Writer::Resident && !std::thread::panicking() {
            self.publish_holds();
            self.advertise(Writer::Client);
        }
    }
}

impl Drop for Unanswered {
    fn drop(&mut self) {
        if let Some((owner, venue, summary)) = self.0.take() {
            report_unresolved(&owner, &venue, summary);
        }
    }
}

/// The resident-unresolved report: closed fields only. The journal line and Sentry event never
/// carry the account name, symbol or an order id (Codex r3 7, #4417).
fn unresolved_report<'a>(
    owner: &'a str,
    venue: &'a str,
    summary: &'static str,
) -> crate::telemetry::Report<'a> {
    crate::telemetry::Report {
        kind: "resident_auto_stop.unresolved",
        summary,
        user_id: Some(owner),
        user_tag: Some(crate::accounts::user_tag(owner)),
        venue: Some(venue),
        ..Default::default()
    }
}

impl Resident {
    #[allow(clippy::too_many_arguments)] // each of the host's hooks is its own closure
    pub(crate) fn new(
        port: Rc<dyn AccountPort>,
        account: &str,
        owner: &str,
        gate: Gate,
        held_live: Box<dyn Fn() -> Presence>,
        private_live: Box<dyn Fn() -> bool>,
        broadcast: Box<dyn Fn(String)>,
        stopped: Rc<Cell<bool>>,
        mark: Box<dyn Fn(CommandId) -> Mark>,
        check_order_view: Option<OrderViewCheck>,
        risk: Box<dyn Fn(AccountBody)>,
        connection: Box<dyn Fn() -> Connection>,
    ) -> Self {
        let unresolved = gate.holds.clone();
        Resident {
            port,
            account: account.to_owned(),
            owner: owner.to_owned(),
            gate,
            held_live,
            private_live,
            broadcast,
            cover: None,
            lease: None,
            unplaced: BTreeMap::new(),
            blind_since: None,
            withheld: false,
            page_placed: false,
            yielding: false,
            orphans: BTreeMap::new(),
            stopped,
            policy: None,
            delivered: false,
            lost_asked_at: f64::NEG_INFINITY,
            mode_only: None,
            maintainer: MaintainerState::arriving_by_id().reading_before_first_stop(),
            read_namespace: read_namespace(),
            reads: BTreeMap::new(),
            unprovable: BTreeSet::new(),
            warnings: BTreeMap::new(),
            unproven: None,
            rechecks: BTreeMap::new(),
            planned_held: BTreeSet::new(),
            unpriced: BTreeSet::new(),
            price_reads: BTreeMap::new(),
            price_waits: BTreeMap::new(),
            balances: BalanceReads {
                account: BalanceRead::Read,
                not_finite: BTreeSet::new(),
                missing: BTreeSet::new(),
                from_total: BTreeSet::new(),
            },
            margin_rows: BTreeMap::new(),
            awaits_lists: false,
            awaits_positions: false,
            writer: Writer::Client,
            acting: Writer::Client,
            client_may_write: false,
            settle_until: 0.0,
            writing_out: false,
            // from zero: a maintaining client that came and went before the first read still counts
            maintaining_seen: Some(0),
            readvertise: false,
            side_reads: FuturesUnordered::new(),
            move_reads: MOVE_READS_FROM,
            followed: None,
            venue_refusal_logged: false,
            inputs: None,
            queued: Vec::new(),
            unresolved,
            round_revision: 0,
            mark,
            coverage: if check_order_view.is_some() {
                OrderCoverage::Current
            } else {
                OrderCoverage::Loaded
            },
            check_order_view,
            waiting_for_orders: None,
            waiting_symbols: BTreeMap::new(),
            order_wait_logged_at: f64::NEG_INFINITY,
            warned: BTreeSet::new(),
            taken_on: BTreeSet::new(),
            published: None,
            risk,
            failed: Alerted::new(),
            replacing: BTreeMap::new(),
            warned_sides: BTreeMap::new(),
            connection,
            whole_orders: BTreeMap::new(),
            landed: LandedFills::default(),
            whole_order_notes: Vec::new(),
        }
    }

    pub(crate) fn telling(mut self, cover: Option<crate::event_link::CoverTeller>) -> Self {
        self.cover = cover;
        self
    }

    /// The cover its first orders read lands with.
    #[cfg(test)]
    pub(crate) fn first_read_cover(&self) -> OrdersReadCover {
        OrdersReadCover {
            token: read_token(self.read_namespace.as_deref().expect("OS randomness"), 1),
            symbols: None,
        }
    }

    /// Whether the account leaves the writing to the resident, whatever its venue.
    fn would_write(&self) -> bool {
        !self.stopped.get()
            && self.delivered
            && self.mode_only.is_none()
            && (self.gate.may_write)()
            && !(self.held_live)().writing
    }

    /// Why the resident can send no stop on this venue, whoever else writes. Pages stand down where it
    /// claims the account, so it must not claim it there.
    fn cannot_write_here(&self) -> Option<&'static str> {
        if refuses_auto_stops(&self.port.store().venue) {
            return Some("holds no position to protect");
        }
        (!self.port.fences_commands()).then_some("cannot fence its writes")
    }

    /// Who may write now. Read before every send, so a client that attaches mid-round stops it.
    fn writer_now(&self) -> Writer {
        if self.would_write() && self.cannot_write_here().is_none() {
            Writer::Resident
        } else {
            Writer::Client
        }
    }

    /// Logs, once per account host, that the resident would write but its venue is refused.
    fn log_venue_refusal(&mut self) {
        if self.venue_refusal_logged || !self.would_write() {
            return;
        }
        let Some(why) = self.cannot_write_here() else {
            return;
        };
        self.venue_refusal_logged = true;
        crate::state::Log::warn(&format!(
            "{}: resident auto stop: {} {why}, so the resident writes nothing",
            self.account,
            self.port.store().venue
        ));
    }

    fn deliver(&mut self, delivery: &Delivery) {
        if delivery.lease.is_some() {
            self.lease.clone_from(&delivery.lease);
        }
        if delivery.mode_only {
            let known = self.policy.as_ref().map(|policy| policy.revision);
            // an older client reports the mode alone at any revision: at a known one that is no news
            let news = |known: u64| {
                known < delivery.revision || delivery.unsendable && known == delivery.revision
            };
            if known.is_none_or(news) {
                self.mode_only = self.mode_only.max(Some(delivery.revision));
            }
            return;
        }
        self.mode_only = self
            .mode_only
            .filter(|revision| *revision > delivery.revision);
        self.delivered = true;
        let idless = self
            .held()
            .restore(&delivery.owned, &self.account, executor::now_ms());
        // a hold taken over from before this engine started waits for a list this one reads
        self.ask_orders(self.held().keys().cloned().collect::<Vec<_>>().iter());
        if idless {
            report_unresolved(&self.owner, &self.port.store().venue, PLACEMENT_UNRESOLVED);
        }
        match &mut self.policy {
            Some(policy) => {
                policy.take(delivery, &self.account);
            }
            None => {
                let mut policy = Policy::of(delivery, &self.account);
                self.take_on_confirmed(&mut policy.state);
                policy.state.take_on_trades(self.held().trades());
                self.policy = Some(policy);
            }
        }
        // a turn-off and the turn-on after it can be taken together, with no round between them
        if let Some(policy) = &self.policy {
            self.maintainer
                .follow_move_retry_settings(&policy.state, &self.account);
        }
        if self
            .policy
            .as_ref()
            .is_some_and(|policy| !policy.state.auto_stop_setting_on(&self.account))
        {
            self.end_pauses_silently("Auto SL is off");
        }
        self.drain_events(executor::now_ms());
    }

    /// Tells the pages that cannot see this box which stops `writer` places (TEAL-1248). When that
    /// starts, one of them may have a stop on its way: the first write waits its settle, and no
    /// stop found then is removed before both lists were read again.
    fn say_cover(&mut self, writer: Writer) {
        if self.cover.is_none() {
            return;
        }
        // a round holds the policy: its own look says any change
        let on = match (&self.policy, writer) {
            (_, Writer::Client) => false,
            (Some(policy), Writer::Resident) => policy.state.auto_stop_setting_on(&self.account),
            (None, Writer::Resident) => return,
        };
        let mut covers = Vec::new();
        if on {
            covers.push(StopCover::AutoStop);
        }
        if writer == Writer::Resident && self.covers_filled_parts() {
            covers.push(StopCover::FilledPart);
        }
        let leading = covers.first().copied();
        if leading.is_none() {
            self.blind_since = None;
        }
        let cannot_place = leading.is_some() && self.cannot_place(executor::now_ms());
        let was_withheld = std::mem::replace(&mut self.withheld, cannot_place);
        let Some(cover) = &mut self.cover else {
            return;
        };
        if let Some(leading) = leading.filter(|_| cannot_place) {
            cover.asks(self.lease.as_deref(), leading);
            return;
        }
        // with no page to have written, a wait that ends costs no settle of its own
        let no_page = was_withheld && !self.page_placed && cover.page() == Page::Free;
        if cover.says(self.lease.as_deref(), &covers) {
            self.client_may_write |= !no_page;
            self.maintainer
                .take_over(executor::now_ms(), self.port.store().positions_undated);
        }
        self.page_placed = false;
    }

    /// Whether the resident is to say it places no stop: a placement was refused, or its outcome or
    /// a current list has been waited for too long. Once so, until each of them is settled.
    fn cannot_place(&mut self, now: f64) -> bool {
        self.note_blind(now);
        if self.withheld {
            return self.blind_since.is_some() || !self.unplaced.is_empty();
        }
        self.cover_ends().is_some_and(|at| at <= now)
    }

    /// Notes since when a list is out of date, on every venue: also where the resident still plans on
    /// one, since a position opened meanwhile does not show there. It decides the cover alone.
    fn note_blind(&mut self, now: f64) {
        let blind = self.waiting_for_orders.is_some() || !store_lists_current(&self.port.store());
        self.blind_since = blind.then(|| self.waits_since().unwrap_or(now));
    }

    fn waits_since(&self) -> Option<f64> {
        let wait = self.waiting_for_orders.as_ref().map(|wait| wait.since);
        self.blind_since.or(wait)
    }

    /// When the cover is to end if nothing changes.
    fn cover_ends(&self) -> Option<f64> {
        let blind = self.waits_since().map(|since| since + COVER_KEPT_MS);
        self.unplaced
            .values()
            .copied()
            .chain(blind)
            .reduce(f64::min)
    }

    /// When `say_cover` has something new to say, or the page it leaves the stops to lets go.
    fn cover_due(&self, now: f64) -> Option<f64> {
        let cover = self.cover.as_ref()?;
        if cover.covers_any() {
            return self.cover_ends();
        }
        self.page_places()
            .map(|left| now + left.as_millis() as f64 + 1.0)
    }

    /// The cover ended while a write waits on the venue, which holds the round.
    fn withhold_cover(&mut self) {
        self.withheld = true;
        if let Some(cover) = &mut self.cover {
            cover.asks_for_its_own(self.lease.as_deref());
        }
    }

    /// Whether a partly filled entry's own stop does not work here, so the resident gives that part one.
    fn covers_filled_parts(&self) -> bool {
        self.port.capabilities().attached_stop_starts_when_whole
    }

    /// While the resident cannot place its stops, how long a page on another device still says it
    /// places them. The resident writes nothing meanwhile; until one does it keeps trying.
    fn page_places(&self) -> Option<Duration> {
        match self.cover.as_ref().filter(|_| self.withheld)?.page() {
            Page::Places(left) => Some(left),
            Page::Free | Page::Unheard => None,
        }
    }

    /// The stops the resident itself placed that guard a side proven flat, where reduce-only is not enforced:
    /// one that fires opens a position the other way.
    fn own_orphans(&self, state: &AutoStopState) -> Vec<Rc<Order>> {
        let placed = self.held().confirmed();
        let store = self.port.store();
        let orders: Vec<Rc<Order>> = store.orders.iter().map(|o| Rc::new(order_of(o))).collect();
        let now = executor::now_ms();
        let orphan = |order: &Order| {
            placed.iter().any(|stop| {
                stop.id == order.id
                    && is_loss_stop_for(order, &stop.symbol, stop.side)
                    && proven_flat(&store, &stop.symbol, stop.side, self.coverage)
            })
        };
        store
            .orders
            .iter()
            .zip(&orders)
            .filter(|(row, order)| {
                row.status == engine::OrderStatus::Open
                    && lists_its_own_sends(&store, &row.symbol)
                    && !order.is_attached()
                    && orphan(order)
                    && state.owns_auto_stop(order, &orders, &self.account, now)
            })
            .map(|(_, order)| order.clone())
            .collect()
    }

    fn cancels_orphans_alone(&self, state: &AutoStopState, action: &Action) -> bool {
        let Action::Cancel { orders } = action else {
            return false;
        };
        let orphans = self.own_orphans(state);
        orders
            .iter()
            .all(|order| orphans.iter().any(|orphan| orphan.id == order.id))
    }

    /// The one write left to it while a page places the stops: that page takes the resident's own for the
    /// trader's and never cancels them. Each goes once both lists were read again since it was seen so.
    async fn cancel_orphans(&mut self, policy: &mut Policy) {
        let left = self.own_orphans(&policy.state);
        self.orphans
            .retain(|id, _| left.iter().any(|order| order.id == *id));
        if left.is_empty() {
            return;
        }
        let now = executor::now_ms();
        let undated = self.port.store().positions_undated;
        let new: Vec<String> = left
            .iter()
            .filter(|order| !self.orphans.contains_key(&order.id))
            .map(|order| side_key(&order.symbol, engine_side(order.side)))
            .collect();
        for order in &left {
            self.orphans.entry(order.id.clone()).or_insert(Orphan {
                since: now,
                undated,
                again_at: now,
                delay: ORPHAN_RETRY_MS,
                told: false,
            });
        }
        self.ask_orders(new.iter());
        self.rechecks
            .insert(ORPHAN_RECHECK.to_owned(), now + ORPHAN_LOOK_MS);
        let due: Vec<Rc<Order>> = {
            let store = self.port.store();
            let after = |at: Option<f64>, since: f64| at.is_some_and(|at| at > since);
            left.into_iter()
                .filter(|order| {
                    let seen = &self.orphans[&order.id];
                    now >= seen.again_at
                        && after(store.account_orders_read_at, seen.since)
                        && (after(store.positions_requested_at, seen.since)
                            || store.positions_undated > seen.undated)
                })
                .collect()
        };
        self.round_revision = policy.revision;
        for order in due {
            let planned = self.held().keys().cloned().collect();
            self.planned_held = planned;
            let (id, symbol, side) = (order.id.clone(), order.symbol.clone(), order.side);
            let action = Action::Cancel {
                orders: vec![order],
            };
            let failed = matches!(
                self.send(&mut policy.state, action).await,
                SendResult::Failed { .. }
            );
            let now = executor::now_ms();
            let Some(orphan) = self.orphans.get_mut(&id) else {
                continue;
            };
            orphan.again_at = now + orphan.delay;
            let tell = failed && !orphan.told;
            orphan.told |= failed;
            if failed {
                orphan.delay = (orphan.delay * 2.0).min(ORPHAN_RETRY_MAX_MS);
            }
            if tell {
                self.tell_failed(&policy.state, &symbol, engine_side(side), None, UNCONFIRMED);
            }
        }
    }

    /// Whether this round leaves the stops to such a page. When that ends the page may have a stop
    /// on its way, so the resident takes the account over as from any other writer.
    fn yields_to_page(&mut self) -> bool {
        let yields = self.page_places().is_some();
        if yields == self.yielding {
            return yields;
        }
        self.yielding = yields;
        if yields {
            self.page_placed = true;
            self.maintainer.forget_orders_reads();
            self.check_unprotected(true);
        } else {
            self.client_may_write = true;
            self.maintainer
                .take_over(executor::now_ms(), self.port.store().positions_undated);
        }
        crate::state::Log::info(&format!(
            "{}: resident auto stop: {}",
            self.account,
            if yields {
                "cannot place its stops, so another device places them"
            } else {
                "places its stops again"
            }
        ));
        yields
    }

    /// Tells live holders when the writer changes (`auto-stop-writer`, §15.1), and again after a
    /// join: the joiner never heard the last change.
    fn advertise(&mut self, writer: Writer) {
        self.say_cover(writer);
        if writer == Writer::Client {
            // told `client` mid-round too (a joiner, a settled write): the next takeover is one,
            // and a live page may be writing by then
            self.maintainer.forget_orders_reads();
            self.acting = Writer::Client;
            self.client_may_write |= (self.held_live)().live;
            // a client watches the sides now: windows this resident opened end here (TEAL-631)
            self.check_unprotected(true);
        }
        if writer == self.writer && !std::mem::take(&mut self.readvertise) {
            return;
        }
        self.readvertise = false;
        self.writer = writer;
        (self.broadcast)(crate::envelope::msg(
            &self.account,
            "auto-stop-writer",
            json!({ "autoStopWriter": writer }),
        ));
    }

    pub(crate) async fn run(mut self, inputs: mpsc::UnboundedReceiver<Input>) {
        let mut changes = self.port.subscribe();
        self.landed
            .observe(&self.port.store(), &[], executor::now_ms());
        self.inputs = Some(inputs);
        loop {
            self.ask_exchange();
            let now = executor::now_ms();
            let due = self
                .rechecks
                .values()
                .copied()
                .chain(self.maintainer.next_unprotected_overdue())
                .chain(self.closed_trades_due())
                .chain(self.counts_due())
                .chain(self.cover_due(now))
                .fold(f64::INFINITY, f64::min);
            let wait = if due.is_finite() {
                Duration::from_millis((due - now).clamp(0.0, IDLE_CHECK.as_millis() as f64) as u64)
            } else {
                IDLE_CHECK
            };
            let Some(mut inputs) = self.inputs.take() else {
                self.advertise(Writer::Client);
                return;
            };
            // the maintainer runs as the web's does: on rows, a delivery or a due recheck
            let mut woken = tokio::select! {
                Some((asked, asked_at, read)) = self.side_reads.next(), if !self.side_reads.is_empty() => {
                    let answered = self.note_side_answers(&asked, read.as_ref());
                    if let Some(read) = &read {
                        self.landed.note_read(asked_at, &|symbol, side| side_position(read, symbol, side));
                    }
                    let landed = self
                        .landed
                        .observe(&self.port.store(), &[], executor::now_ms());
                    answered || landed
                }
                change = changes.recv() => {
                    let Some(change) = change else {
                        self.advertise(Writer::Client);
                        return;
                    };
                    let filled = self.settle_filled(&change.fills);
                    let landed = self.note_landed(&change);
                    self.wakes(&change) || filled || landed
                }
                input = inputs.recv() => match input {
                    None => {
                        self.advertise(Writer::Client);
                        return;
                    }
                    Some(input) => self.take_input(input),
                },
                () = tokio::time::sleep(wait) => {
                    let now = executor::now_ms();
                    let before = self.rechecks.len();
                    self.rechecks.retain(|_, at| *at > now);
                    self.rechecks.len() < before
                }
            };
            self.inputs = Some(inputs);
            woken |= self.delivered && self.note_connection();
            self.check_unprotected(false);
            // one round for everything already queued: it reads the store as it is now
            while let Ok(change) = changes.try_recv() {
                woken |= self.settle_filled(&change.fills);
                woken |= self.note_landed(&change);
                woken |= self.wakes(&change);
            }
            woken |= self.take_inputs();
            // a delivery taken mid-round ended that round: maintain again on the newest policy
            loop {
                if self.stopped.get() {
                    // clients that heard "resident" take Auto SL back now, not on their next init (TEAL-838);
                    // every exit says so, and says nothing when the resident never wrote
                    self.advertise(Writer::Client);
                    return;
                }
                let delivered = self.apply_queued();
                let dropped = self.follow_trades(delivered);
                self.round(woken || delivered || dropped).await;
                if self.queued.is_empty() && self.whole_order_notes.is_empty() {
                    break;
                }
                woken = true;
            }
        }
    }

    /// TEAL-1071: a position gone between two rounds closed, whoever writes. Follows only on a new positions
    /// table, a change of rows, of what is loaded or of the connection, or when `forced`; true when a max loss
    /// was dropped.
    fn follow_trades(&mut self, forced: bool) -> bool {
        if !self.trades_moved() && !forced {
            return false;
        }
        let Some(mut policy) = self.policy.take() else {
            return false;
        };
        let dropped = self.follow_trades_in(&mut policy.state);
        self.policy = Some(policy);
        dropped
    }

    fn trades_moved(&mut self) -> bool {
        let live = (self.private_live)();
        let store = self.port.store();
        let read = Some((
            store.positions_requested_at,
            store.positions_undated,
            store.update_ids,
            store.loaded,
            live,
        ));
        std::mem::replace(&mut self.followed, read) != read
    }

    fn follow_trades_in(&self, state: &mut AutoStopState) -> bool {
        let live = (self.private_live)();
        let dropped = follow_closed_trades(state, &self.port.store(), &self.account, live);
        self.keep_trades(state);
        dropped
    }

    /// Keeps what is known of the open trades beside the holds, for a rebuilt account's resident on this box
    /// (TEAL-1071): a trade in doubt stays in doubt there, and one known to be over stays over.
    fn keep_trades(&self, state: &AutoStopState) {
        self.held()
            .keep_trades(state.trade_memory(), executor::now_ms());
    }

    /// The round may have passed the side already, so one that lost its max loss is planned again.
    fn follow_trades_in_round(&mut self, state: &mut AutoStopState) {
        if self.follow_trades_in(state) {
            self.rechecks
                .insert(REPLAN_RECHECK.to_owned(), executor::now_ms());
        }
    }

    /// Only the writer asks, where the venue has such a read; elsewhere the record waits for another proof.
    fn may_ask_exchange(&self) -> bool {
        self.writer_now() == Writer::Resident && self.port.capabilities().fresh_positions
    }

    /// When the exchange is asked next.
    fn closed_trades_due(&self) -> Option<f64> {
        let due = self
            .policy
            .as_ref()?
            .state
            .closed_trades_due(&self.account)?;
        self.may_ask_exchange().then_some(due)
    }

    /// The same for a count that may be low (TEAL-1150).
    fn counts_due(&self) -> Option<f64> {
        let due = self.landed.ask_due()?;
        self.may_ask_exchange().then_some(due)
    }

    /// Asks the exchange for the positions of the sides that wait for it, all in one read and beside the
    /// rounds. A count that may be low needs no more than the read: it lands in the store.
    fn ask_exchange(&mut self) {
        if !self.may_ask_exchange() {
            return;
        }
        let Some(policy) = &mut self.policy else {
            return;
        };
        let asked_at = executor::now_ms();
        let asks = policy.state.take_side_asks(&self.account, asked_at);
        let counts = self.landed.take_ask(asked_at);
        if asks.is_empty() && !counts {
            return;
        }
        let read = self.read_positions();
        self.side_reads
            .push(Box::pin(async move { (asks, asked_at, read.await) }));
    }

    /// The exchange's own answer to where its positions stand now; `None` when it gives none in time.
    fn read_positions(&self) -> impl Future<Output = Option<FreshRead>> + use<> {
        let answer = self.port.command(Command::Venue {
            command: self.port.next_command_id(),
            action: VenueAction::ReadPositions,
        });
        let account = self.account.clone();
        async move {
            let read = match tokio::time::timeout(READ_ANSWER, answer).await {
                Ok(Ok(reply)) => serde_json::from_str(&reply)
                    .ok()
                    .and_then(|reply| parse_fresh_read(&reply))
                    .ok_or_else(|| "its answer could not be read".to_owned()),
                Ok(Err(error)) => Err(error.message),
                Err(_) => Err("no answer".to_owned()),
            };
            if let Err(cause) = &read {
                crate::state::Log::warn(&format!(
                    "{account}: resident auto stop: positions read failed: {cause}"
                ));
            }
            read.ok()
        }
    }

    fn note_side_answers(&mut self, asked: &[SideAsk], read: Option<&FreshRead>) -> bool {
        let Some(policy) = &mut self.policy else {
            return false;
        };
        let mut dropped = false;
        for ask in asked {
            // no such read, a failed one or a malformed answer says nothing about the side
            if let Some(read) = read {
                let answer = side_position(read, &ask.symbol, ask.side);
                dropped |= policy.state.note_side_answer(&self.account, ask, answer);
            }
        }
        if let Some(policy) = &self.policy {
            self.keep_trades(&policy.state);
        }
        dropped
    }

    /// Queues a delivery (true) or ends writes on a stop.
    fn take_input(&mut self, input: Input) -> bool {
        match input {
            Input::Deliver(delivery) => {
                self.queued.push(*delivery);
                true
            }
            // the joiner has not heard the writer either: it is answered now, even mid-send, since
            // the box counts a standing-down joiner as no writer from its hold on (TEAL-838)
            Input::Joined => {
                self.published = None;
                self.readvertise = true;
                let now = self.writer_now();
                // a client that maintains, seen mid-write, may write before the write settles
                self.client_may_write |= self.writing_out && now == Writer::Client;
                let writer = if self.writing_out { self.writer } else { now };
                if !self.writing_out {
                    // the joiner hears the holds record before the writer
                    self.publish_holds();
                }
                self.advertise(writer);
                false
            }
            Input::Left => false,
            // before the first policy no stop is the resident's, and no round would note these
            Input::WholeOrdersSent(..) | Input::WholeOrdersAnswered(..)
                if !self.delivered && self.queued.is_empty() =>
            {
                false
            }
            Input::WholeOrdersSent(key, sent) => {
                let (orders, now) = (self.orders(), executor::now_ms());
                self.whole_order_notes
                    .push(WholeOrdersNote::Sent(key, sent, orders, now));
                false
            }
            Input::WholeOrdersAnswered(key, answer) => {
                let woken = answer != WholeOrdersAnswer::Unknown;
                let now = executor::now_ms();
                self.whole_order_notes
                    .push(WholeOrdersNote::Answered(key, answer, now));
                woken
            }
            // pages that heard "resident" take Auto SL back now, or once a pending write settles
            Input::Stop => {
                self.stopped.set(true);
                if !self.writing_out {
                    self.advertise(Writer::Client);
                }
                false
            }
        }
    }

    /// Takes every input already waiting; true while a delivery is queued.
    fn take_inputs(&mut self) -> bool {
        let mut taken = Vec::new();
        if let Some(inputs) = &mut self.inputs {
            while let Ok(input) = inputs.try_recv() {
                taken.push(input);
            }
        }
        for input in taken {
            self.take_input(input);
        }
        !self.queued.is_empty()
    }

    /// Tells the maintainer whether the private connection is up; true when a stop refused while
    /// it was down is to be tried again now that it is back and the orders were read since.
    fn note_connection(&mut self) -> bool {
        let (loaded, orders_stale) = {
            let store = self.port.store();
            (
                store.loaded.unwrap_or_default(),
                store.orders_stale_everywhere(),
            )
        };
        let now = executor::now_ms();
        let retry = self.maintainer.note_connection(
            &self.account,
            (self.connection)(),
            loaded.orders,
            orders_stale,
            now,
        );
        // a reconnect may have started the wait over with no row to wake a round when it ends
        self.recheck_stale_orders(now);
        retry
    }

    fn recheck_stale_orders(&mut self, now: f64) {
        if let Some(ends) = self.maintainer.stale_orders_wait_ends(&self.account, now) {
            self.rechecks.insert(STALE_ORDERS_RECHECK.to_owned(), ends);
        }
    }

    fn orders(&self) -> Vec<Rc<Order>> {
        let store = self.port.store();
        store.orders.iter().map(|o| Rc::new(order_of(o))).collect()
    }

    /// TS sendTraderFullStops: a trader's whole stop takes the slot, and a take profit's answer
    /// names the resident's stop placed again, its own once that row shows at the price it held.
    fn note_whole_orders(&mut self, state: &mut AutoStopState) {
        if self.whole_order_notes.is_empty() {
            return;
        }
        let venue = self.port.store().venue.clone();
        let account = &self.account;
        for note in std::mem::take(&mut self.whole_order_notes) {
            match note {
                WholeOrdersNote::Sent(key, sent, orders, at) => {
                    let (stops, take_profits): (Vec<_>, Vec<_>) =
                        sent.into_iter().partition(|order| order.stop);
                    let mut found = WholeOrdersInFlight::default();
                    for order in take_profits {
                        let size = (order.amount, order.close);
                        found.paired.extend(state.own_stop_beside_new_take_profit(
                            account,
                            &venue,
                            &orders,
                            &order.symbol,
                            order.side,
                            size,
                            at,
                        ));
                    }
                    for order in stops {
                        let (symbol, side) = (order.symbol, order.side);
                        let taken = state
                            .note_trader_full_stop(account, &orders, &symbol, side, &venue, at);
                        for id in &taken {
                            self.held().forget_confirmed(id, &symbol, side);
                        }
                        found
                            .taken
                            .extend(taken.into_iter().map(|id| (id, symbol.clone(), side, at)));
                    }
                    self.whole_orders.insert(key, found);
                }
                WholeOrdersNote::Answered(key, answer, at) => {
                    let Some(found) = self.whole_orders.remove(&key) else {
                        continue;
                    };
                    match answer {
                        WholeOrdersAnswer::Placed(ids) => {
                            for own in &found.paired {
                                state.note_own_stop_placed_again(account, &venue, own, &ids, at);
                            }
                        }
                        WholeOrdersAnswer::NoEffect => {
                            for (id, symbol, side, taken_at) in &found.taken {
                                let scope = (symbol.as_str(), *side);
                                state.reown_after_refused_take(id, account, scope, *taken_at, at);
                            }
                        }
                        WholeOrdersAnswer::Unknown => {}
                    }
                }
            }
        }
    }

    fn apply_queued(&mut self) -> bool {
        let queued = std::mem::take(&mut self.queued);
        for delivery in &queued {
            self.deliver(delivery);
        }
        !queued.is_empty()
    }

    /// Rows wake the maintainer, and so do lists up to date again; tickers only once they first
    /// price a held symbol, and the balance only while the last round had no reading of it.
    fn wakes(&self, change: &Change) -> bool {
        if change.orders
            || change.positions
            || change.resync
            || (change.orders_read
                && (self.maintainer.has_blofin_stop_slot_hold()
                    || self.maintainer.awaits_orders_read()
                    || self.awaits_own_listing()
                    || !self.lost_stops().is_empty()))
        {
            return true;
        }
        // a list coming back up to date may change no row
        if (self.awaits_lists && store_lists_current(&self.port.store()))
            || (self.awaits_positions && store_positions_current(&self.port.store()))
            || (self.waiting_for_orders.is_some() && self.coverage.covers(&self.port.store()))
            || self.symbol_current_again()
        {
            return true;
        }
        // a balance changes no row, so it is looked at only while the last round had no reading, and
        // not on tickers alone: that would cost a read of every held market per tick
        if change.balance
            && !self.balances.all_read()
            && BalanceReads::of(&self.port.store(), &self.account, self.policy.as_ref())
                != self.balances
        {
            return true;
        }
        // most accounts price every held symbol: no store read on their ticker changes
        change.tickers && !self.unpriced.is_empty() && {
            let store = self.port.store();
            self.unpriced
                .iter()
                .any(|symbol| ticker_last(&store, symbol).is_some())
        }
    }

    /// A write waits for a list asked for since it: that list may change no row.
    fn awaits_own_listing(&self) -> bool {
        let store = self.port.store();
        self.held()
            .values()
            .any(|held| lists_its_own_sends(&store, &held.symbol))
    }

    /// Advertises the writer and, while it is the resident, maintains when `woken` or when it has
    /// just become the writer.
    async fn round(&mut self, woken: bool) {
        // also when not the writer: a side can be proven flat with no row changed (TEAL-1099)
        self.awaits_lists = !store_lists_current(&self.port.store());
        self.awaits_positions = !store_positions_current(&self.port.store());
        if (self.waiting_for_orders.is_some() || !self.waiting_symbols.is_empty())
            && self.coverage.covers(&self.port.store())
        {
            self.orders_current();
        }
        // an idle look logs a throttled wait once its minute is over, as a planning round would
        if self
            .waiting_for_orders
            .as_ref()
            .is_some_and(|wait| !wait.logged)
        {
            self.wait_for_orders();
        }
        let mut settled = Settled::default();
        let mut order_view_confirmed = true;
        if let Some(mut policy) = self.policy.take() {
            match self.settle_confirmed(&mut policy.state).await {
                Some(shown) => settled = shown,
                None => order_view_confirmed = false,
            }
            // a list may have gone out of date while the native account was asked
            self.awaits_lists |= !store_lists_current(&self.port.store());
            self.awaits_positions |= !store_positions_current(&self.port.store());
            // also when not the writer: a predecessor not yet disposed may end a shared hold
            self.take_on_confirmed(&mut policy.state);
            self.note_whole_orders(&mut policy.state);
            self.keep_confirmed(&policy.state);
            self.rearm_protected_sides(&policy.state);
            self.policy = Some(policy);
        }
        let held = self.held().keys().cloned().collect::<BTreeSet<_>>();
        self.warned.retain(|key| held.contains(key));
        self.rearm_flat_sides();
        self.settle_unplaced();
        self.tell_order_pause();
        self.tell_resumed();
        self.publish_holds();
        if woken {
            self.note_shared_stops();
        }
        self.log_venue_refusal();
        let writer = self.writer_now();
        let became = writer == Writer::Resident && self.acting != Writer::Resident;
        self.note_maintainers();
        self.acting = writer;
        self.advertise(writer);
        // the writer is known only now, and a restarted resident's first round may end a restored hold
        if let Some(policy) = self.policy.take() {
            self.tell_missed(&policy.state, settled.missed);
            self.tell_unseen(&policy.state);
            self.tell_both_rest(&policy.state);
            self.follow_failed_moves(&policy.state);
            self.policy = Some(policy);
        }
        let yielded = self.yielding;
        if writer == Writer::Resident && self.yields_to_page() {
            if order_view_confirmed && let Some(mut policy) = self.policy.take() {
                self.cancel_orphans(&mut policy).await;
                self.policy = Some(policy);
            }
            return;
        }
        let became = became || yielded;
        // a client that maintained until now (counted as a writer, standing down but told
        // `client`, or one that came and went) may have a placement in flight: the settle starts
        // when the resident writes next
        if writer == Writer::Resident && std::mem::take(&mut self.client_may_write) {
            self.settle_until = executor::now_ms() + TAKEOVER_SETTLE.as_millis() as f64;
        }
        if writer == Writer::Resident {
            self.ask_for_lost_stops();
        }
        if !order_view_confirmed
            || writer != Writer::Resident
            || !(woken || became || settled.group_filled)
        {
            return;
        }
        if executor::now_ms() < self.settle_until {
            self.rechecks
                .insert(TAKEOVER_RECHECK.to_owned(), self.settle_until);
            return;
        }
        // a newer delivery is on its way to this host: maintain on it, not on this one
        if self
            .policy
            .as_ref()
            .is_some_and(|policy| (self.gate.delivered)() > policy.revision)
        {
            return;
        }
        let Some(mut policy) = self.policy.take() else {
            return;
        };
        self.round_revision = policy.revision;
        self.maintain(&mut policy).await;
        self.cover_filled_parts(&mut policy.state).await;
        if self
            .maintainer
            .late_takeover_read(executor::now_ms(), LATE_TAKEOVER_READ_MS)
        {
            crate::state::Log::info(&format!(
                "{}: resident auto stop: still no orders read after taking over, so an extra stop stays",
                self.account
            ));
        }
        self.tell_warned(&policy.state);
        self.keep_confirmed(&policy.state);
        self.publish_holds();
        // a client took over mid-round: a pass that finished after it opened no window of ours
        if self.writer_now() != Writer::Resident {
            self.check_unprotected(true);
        }
        // the resident has no server record yet: its ownership stays in its own memory
        policy.state.take_owned_changes();
        policy.state.take_ownership_reads();
        self.policy = Some(policy);
    }

    /// The symbols whose stop was lost (`Unresolved::lost`), with when each may be looked for.
    fn lost_stops(&self) -> Vec<(String, f64)> {
        let venue = self.port.store().venue.clone();
        self.held()
            .values()
            .filter(|held| held.lost(&venue))
            .map(|held| (held.symbol.clone(), held.answer_bound()))
            .collect()
    }

    /// Asks the venue for the orders `lost_gone` waits on: no engine lists them again by itself.
    fn ask_for_lost_stops(&mut self) {
        let lost = self.lost_stops();
        let Some(first) = lost.iter().map(|(_, at)| *at).reduce(f64::min) else {
            return;
        };
        let now = executor::now_ms();
        let due = first.max(self.lost_asked_at + LOST_REASK_MS);
        if now < due {
            self.rechecks.insert(LOST_RECHECK.to_owned(), due);
            return;
        }
        self.lost_asked_at = now;
        let mut symbols: Vec<String> = lost
            .into_iter()
            .filter(|(_, at)| *at <= now)
            .map(|(symbol, _)| symbol)
            .collect();
        symbols.dedup();
        // queued as it is made; what it proves shows in the store, and a failed one is asked again
        drop(self.port.command(Command::Venue {
            command: self.port.next_command_id(),
            action: VenueAction::RefreshOrders {
                symbols: Some(symbols),
            },
        }));
        self.rechecks
            .insert(LOST_RECHECK.to_owned(), now + LOST_REASK_MS);
    }

    /// Holds `key`'s side. With no id or tag to correlate, the side stays the client's, so it is
    /// reported (throttled per box by the Sentry fingerprint).
    /// Settles the write holding `key` under `ours` into `placed`, unless another write holds it now.
    fn hold(&mut self, key: String, ours: u64, placed: Unresolved) {
        if placed.uncorrelated() {
            report_unresolved(&self.owner, &self.port.store().venue, PLACEMENT_UNRESOLVED);
        }
        self.rechecks
            .insert(unlisted_key(&key), placed.since + MOVE_DEADLINE_MS);
        self.held().hold_for(key, ours, placed, executor::now_ms());
    }

    /// TEAL-871: an account rebuilt on this box keeps its predecessor's confirmed stops, each once
    /// and at the time it was confirmed; a trader's disown of one wins whenever it comes (TEAL-931). A
    /// predecessor not yet disposed can confirm one after this resident's first delivery.
    fn take_on_confirmed(&mut self, state: &mut AutoStopState) {
        let confirmed = self.held().confirmed();
        self.taken_on
            .retain(|key| confirmed.iter().any(|stop| stop.key() == *key));
        let scoped: BTreeSet<_> = state
            .scoped_own_stops(&self.account)
            .map(|stop| stop.key())
            .collect();
        for stop in confirmed {
            // its own scoped stops keep their last-seen time; one id on two symbols is two stops
            let key = stop.key();
            let fresh = !scoped.contains(&key);
            if self.taken_on.insert(key) && fresh {
                let scope = (stop.symbol.as_str(), stop.side);
                state.reconcile_held_auto_stop(&stop.id, &self.account, scope, stop.at);
            }
        }
    }

    /// Keeps the resident's confirmed stops beside the holds, for a rebuilt account's resident on
    /// this box (TEAL-871): those an authoritative orders read still lists, or all while none is.
    /// The trader's own later word drops one, so it is not named to a client either (TEAL-656).
    fn keep_confirmed(&self, state: &AutoStopState) {
        use engine::OrderStatus::{Canceled, Closed};
        let taken: Vec<ScopedStop> = self
            .held()
            .confirmed()
            .into_iter()
            .filter(|stop| state.trader_took(&self.account, &stop.id, stop.at))
            .collect();
        for stop in taken {
            self.held()
                .forget_confirmed(&stop.id, &stop.symbol, stop.side);
        }
        let store = self.port.store();
        let known: Vec<ScopedStop> = state
            .scoped_own_stops(&self.account)
            .chain(self.held().confirmed())
            .collect();
        let listed: Option<BTreeSet<&str>> = self.coverage.covers(&store).then(|| {
            store
                .orders
                .iter()
                .filter(|order| !matches!(order.status, Closed | Canceled))
                .map(|order| order.id.as_str())
                // a symbol whose own orders cannot be read proves none of its stops gone
                .chain(
                    known
                        .iter()
                        .filter(|stop| !self.coverage.covers_symbol(&store, &stop.symbol))
                        .map(|stop| stop.id.as_str()),
                )
                .collect()
        });
        self.held().keep_confirmed(
            state.scoped_own_stops(&self.account),
            listed.as_ref(),
            executor::now_ms(),
        );
    }

    /// Sends live holders the holds and the resident's confirmed stops' ids (TEAL-656) when either
    /// changed since they last heard them, for the client to save into the ownership record
    /// (`auto-stop-owned`, TEAL-875). It is the only way either outlives this box: a resident built
    /// after a restart restores them from the record the client delivers.
    fn publish_holds(&mut self) {
        if !(self.held_live)().live {
            return;
        }
        let (changes, record) = {
            let held = self.held();
            (held.changes(), held.record(&self.account))
        };
        if self.published == Some(changes) {
            return;
        }
        self.published = Some(changes);
        if let Some(record) = record {
            (self.broadcast)(crate::envelope::msg(
                &self.account,
                "auto-stop-owned",
                json!({ "autoStopOwned": record }),
            ));
        }
    }

    /// TEAL-898 2: no stop is placed while the orders read is not authoritative, or while a stop
    /// on that side is settling (creating, updating, cancelling): it may still rest.
    fn placement_unsettled(&self, symbol: &str, side: engine::OrderSide) -> bool {
        use engine::OrderStatus::{Canceling, Creating, Updating};
        let store = self.port.store();
        !self.coverage.covers_symbol(&store, symbol)
            || store.orders.iter().any(|order| {
                order.side == side
                    && matches!(order.status, Creating | Updating | Canceling)
                    && is_loss_stop_for(&order_of(order), symbol, guarded(side))
            })
    }

    fn held(&self) -> std::sync::MutexGuard<'_, HeldSides> {
        self.unresolved
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// True when what the positions are proven to hold changed: the next stop may differ on the same rows.
    fn note_landed(&mut self, change: &Change) -> bool {
        if change.resync {
            self.landed.missed_fills();
        }
        let moved = change.orders || change.positions || change.orders_read || change.resync;
        let proven = self.landed.list_moved(&self.port.store());
        (moved || proven || !change.fills.is_empty())
            && self
                .landed
                .observe(&self.port.store(), &change.fills, executor::now_ms())
    }

    /// A fill of a held placement's order settles it too: it may fill before it ever rests. True when one
    /// replaced a stop that still rests, whose cancel the next round then sends first.
    fn settle_filled(&mut self, fills: &[Fill]) -> bool {
        if fills.is_empty() {
            return false;
        }
        // a partial fill leaves the stop resting: the hold ends only on an authoritative read
        for placement in self.held().values_mut() {
            let filled_now = fills.iter().any(|fill| placement.filled_by(fill));
            if let Pending::Place { filled } = &mut placement.write {
                *filled |= filled_now;
            }
        }
        let mut outlived = false;
        for fill in fills {
            if !lists_its_own_sends(&self.port.store(), &fill.symbol) {
                continue;
            }
            let k = self.venue_key(&fill.symbol, guarded(fill.side));
            outlived |= self.maintainer.note_replacement_filled(&k, &fill.order_id);
        }
        outlived
    }

    /// The maintainer's venue key of a side.
    fn venue_key(&self, symbol: &str, side: PositionSide) -> String {
        format!(
            "{}\0{}\0{symbol}\0{}",
            self.owner,
            self.account,
            side_name(side)
        )
    }

    /// Notes a stop the venue may put back while a client writes too, so the resident taking
    /// over in that gap still waits for it (TEAL-959).
    fn note_shared_stops(&mut self) {
        let store = self.port.store();
        if !puts_stops_back(&store.venue) {
            return;
        }
        let now = executor::now_ms();
        let orders: Vec<Rc<Order>> = store.orders.iter().map(|o| Rc::new(order_of(o))).collect();
        // whoever writes: the wait for a stop put back under a new id ends while a client does
        if let Some(policy) = &mut self.policy {
            policy
                .state
                .adopt_own_stops_placed_again(&self.account, &store.venue, &orders, now);
        }
        let positions: Vec<HostPosition> = store
            .positions
            .iter()
            .map(|p| HostPosition {
                position: position_of(p, None),
                liquidation_price: None,
            })
            .collect();
        let loaded = store.loaded.unwrap_or_default();
        let remaining = |_: &Order| None;
        let view = StoreView {
            exchange_name: &store.venue,
            orders: &orders,
            positions: &positions,
            positions_loaded: loaded.positions,
            balance_loaded: loaded.balance,
            positions_cover: &|symbol| store.positions_complete_for(symbol),
            positions_requested_at: store.positions_requested_at,
            positions_undated: store.positions_undated,
            private_live: false,
            orders_loaded: self.coverage.covers(&store),
            orders_list_read: loaded.orders,
            orders_stale: store.orders_stale_everywhere(),
            positions_stale: loaded.positions_stale,
            account_orders_read_at: store.account_orders_read_at,
            orders_read: &|_| OrdersRead::Pending,
            market: None,
            amount_limits: AmountLimits::default(),
            live_book: None,
            remaining_native: &remaining,
            count_may_be_low: false,
            price_is_old: false,
        };
        self.maintainer
            .note_shared_stops(&self.owner, &self.account, &view, now);
    }

    fn snapshot(&self, policy: &Policy, symbol: Option<&str>, at: f64) -> Snapshot {
        Snapshot::read(
            &self.port.store(),
            &self.account,
            policy,
            symbol,
            &self.landed,
            at,
            self.coverage,
        )
    }

    /// TS scheduleAutoStopMaintenance's round: every side of every live symbol plans, then
    /// applies, one venue write at a time.
    async fn maintain(&mut self, policy: &mut Policy) {
        let now = executor::now_ms();
        self.unpriced = {
            let store = self.port.store();
            store
                .positions
                .iter()
                .filter(|p| p.contracts != 0.0 && ticker_last(&store, &p.symbol).is_none())
                .map(|p| p.symbol.clone())
                .collect()
        };
        let all = self.snapshot(policy, None, now);
        self.note_balance(policy);
        if self.coverage == OrderCoverage::Current && !all.orders_loaded {
            self.wait_for_orders();
            return;
        }
        self.orders_current();
        let unread = self.unread_symbols();
        for symbol in &unread {
            self.wait_for_symbol(symbol);
        }
        self.maintainer
            .set_unread_symbols(&self.account, unread.clone());
        let symbols = self.maintainer.begin_account_round(
            &mut policy.state,
            &self.account,
            &all.venue,
            &all.orders,
            &all.positions,
            all.positions_loaded,
            &|symbol| self.port.store().positions_complete_for(symbol),
            all.orders_loaded,
            all.orders_stale,
            all.positions_stale,
            // the resident's book is the store alone, so it holds no send on its way (DESIGN)
            &|_, _| false,
            now,
        );
        self.drain_events(now); // an account with nothing on it runs no pass to do so
        self.recheck_stale_orders(now);
        let mut passes = Vec::new();
        for symbol in symbols {
            if unread.contains(&symbol) {
                continue;
            }
            for side in [PositionSide::Long, PositionSide::Short] {
                let k = self.venue_key(&symbol, side);
                let m = format!("{LIFETIME}\0{k}");
                let pass = SidePass::new(&self.account, &symbol, side, &k, &m);
                passes.push((symbol.clone(), pass));
            }
        }
        // TS applySide first awaits its lazy imports, so every side of a round plans before any applies
        let planned_held = self.held().keys().cloned().collect();
        self.planned_held = planned_held;
        let mut planned = Vec::with_capacity(passes.len());
        for (symbol, pass) in &mut passes {
            planned.push(self.step(policy, symbol, pass, |pass, ctx| pass.plan(ctx)));
        }
        for ((symbol, mut pass), step) in passes.into_iter().zip(planned) {
            let mut step = match step {
                Some(step) => step,
                None => self.step(policy, &symbol, &mut pass, |pass, ctx| pass.next(ctx)),
            };
            while let PassStep::Send(action) = step {
                let result = self.send(&mut policy.state, action).await;
                if let Some(notice) = self.unproven.take()
                    && matches!(result, SendResult::Done { .. })
                {
                    self.port.emit("warning", json!(notice).to_string());
                }
                step = self.step(policy, &symbol, &mut pass, |pass, ctx| {
                    pass.resolve(ctx, result)
                });
                if self.waiting_for_orders.is_some() {
                    return;
                }
                if self.waiting_symbols.contains_key(&symbol) {
                    break;
                }
            }
        }
        // a trade this round froze is seen now, not when its next row changes (TEAL-1071)
        self.follow_trades_in_round(&mut policy.state);
        self.tell_no_stops();
    }

    /// Keeps how this round read the balances, saying once when one is no reading. One that is no
    /// finite number is a venue adapter's fault, so it is reported with the venue; the journal
    /// line also names the currencies.
    fn note_balance(&mut self, policy: &Policy) {
        let (balances, venue) = {
            let store = self.port.store();
            (
                BalanceReads::of(&store, &self.account, Some(policy)),
                store.venue.clone(),
            )
        };
        let before = std::mem::replace(&mut self.balances, balances);
        let changed = before.account != self.balances.account;
        let newly_bad: Vec<&str> = self
            .balances
            .not_finite
            .difference(&before.not_finite)
            .map(String::as_str)
            .collect();
        if !newly_bad.is_empty() {
            let summary =
                "resident auto stop: a margin currency is no finite number; its markets wait";
            crate::state::Log::error(
                &format!("{summary} venue={venue} currencies={}", newly_bad.join(",")),
                &crate::telemetry::Report {
                    kind: "resident_auto_stop.balance_not_finite",
                    summary,
                    venue: Some(&venue),
                    ..Default::default()
                },
            );
        }
        // an account update still on its way, not an adapter's fault: the journal alone
        for currency in self.balances.missing.difference(&before.missing) {
            crate::state::Log::warn(&format!(
                "{}: resident auto stop: no {currency} balance to price from yet",
                self.account
            ));
        }
        self.tell_priced_from_total();
        match self.balances.account {
            BalanceRead::Unread if changed => crate::state::Log::warn(&format!(
                "{}: resident auto stop: balance not loaded, sides whose max loss needs it wait",
                self.account
            )),
            BalanceRead::NotFinite if changed => {
                let summary =
                    "resident auto stop: balance is no finite number; markets priced from it wait";
                crate::state::Log::error(
                    &format!("{summary} venue={venue}"),
                    &crate::telemetry::Report {
                        kind: "resident_auto_stop.balance_not_finite",
                        summary,
                        venue: Some(&venue),
                        ..Default::default()
                    },
                );
            }
            _ => {}
        }
    }

    /// One journal line when a currency's markets are first priced from the account's total though the
    /// venue lists currencies, or did list this one; again only after a row of it was seen.
    fn tell_priced_from_total(&mut self) {
        let store = self.port.store();
        let rows = store.currency_balances.as_deref().unwrap_or_default();
        for row in rows {
            self.margin_rows.insert(row.currency.clone(), true);
        }
        for currency in &self.balances.from_total {
            let had_row = self.margin_rows.get(currency).copied();
            if had_row == Some(true) || (had_row.is_none() && !rows.is_empty()) {
                self.margin_rows.insert(currency.clone(), false);
                crate::state::Log::warn(&format!(
                    "{}: resident auto stop: no {currency} balance listed, its markets are priced \
                     from the account total",
                    self.account
                ));
            }
        }
    }

    /// One pass step on a fresh read of the store, its events handled.
    fn step<T>(
        &mut self,
        policy: &mut Policy,
        symbol: &str,
        pass: &mut SidePass,
        run: impl FnOnce(&mut SidePass, &mut PassContext<'_, '_>) -> T,
    ) -> T {
        let now = executor::now_ms();
        self.note_whole_orders(&mut policy.state);
        if self.note_connection() {
            self.rechecks.insert(REPLAN_RECHECK.to_owned(), now);
        }
        let snapshot = self.snapshot(policy, Some(symbol), now);
        if self.coverage == OrderCoverage::Current && !snapshot.orders_loaded {
            self.wait_for_symbol(symbol);
        }
        let private_live = (self.private_live)();
        let remaining = |order: &Order| snapshot.native.get(&order.id).copied();
        self.settle_reads();
        let (namespace, unprovable) = (
            self.read_namespace.clone(),
            self.unprovable.contains(symbol),
        );
        let orders_read = |read: u64| {
            let Some(namespace) = namespace.as_deref().filter(|_| !unprovable) else {
                return OrdersRead::Unprovable;
            };
            let token = read_token(namespace, read);
            let covers = |cover: &OrdersReadCover| cover.token == token && cover.covers(symbol);
            if snapshot.orders_read_covers.iter().any(covers) {
                OrdersRead::Covers
            } else {
                OrdersRead::Pending
            }
        };
        let view = StoreView {
            exchange_name: &snapshot.venue,
            orders: &snapshot.orders,
            positions: &snapshot.positions,
            positions_loaded: snapshot.positions_loaded,
            balance_loaded: snapshot.balance_loaded,
            positions_cover: &|symbol| self.port.store().positions_complete_for(symbol),
            positions_requested_at: snapshot.positions_requested_at,
            positions_undated: snapshot.positions_undated,
            private_live,
            orders_loaded: snapshot.orders_loaded,
            orders_list_read: snapshot.orders_list_read,
            orders_stale: snapshot.orders_stale,
            positions_stale: snapshot.positions_stale,
            account_orders_read_at: snapshot.account_orders_read_at,
            orders_read: &orders_read,
            market: snapshot.market.as_ref(),
            amount_limits: snapshot.amount_limits,
            live_book: snapshot.book.as_ref(),
            remaining_native: &remaining,
            count_may_be_low: self.landed.count_may_be_low(symbol, pass.side()),
            price_is_old: self.port.store().price_is_old(symbol),
        };
        let mut ctx = PassContext {
            pricing: &CorePricing,
            maintainer: &mut self.maintainer,
            state: &mut policy.state,
            view,
            settings_current: true,
            now,
        };
        let out = run(pass, &mut ctx);
        self.drain_events(now);
        out
    }

    fn drain_events(&mut self, now: f64) {
        for event in self.maintainer.take_events() {
            self.on_event(event, now);
        }
    }

    fn on_event(&mut self, event: Event, now: f64) {
        match event {
            Event::RecheckAfter { k, delay_ms } => {
                let due = now + delay_ms + 100.0;
                let at = self.rechecks.entry(k).or_insert(due);
                *at = at.min(due);
            }
            Event::RetryAfter { k, delay_ms } => {
                let due = now + delay_ms + 100.0;
                let at = self.rechecks.entry(retry_key(&k)).or_insert(due);
                *at = at.min(due);
            }
            Event::CancelRetry { k } => {
                self.rechecks.remove(&retry_key(&k));
            }
            Event::CheckPastLossAfter { k, delay_ms } => {
                self.rechecks.insert(past_loss_key(&k), now + delay_ms);
            }
            Event::CancelPastLossCheck { k } => {
                self.rechecks.remove(&past_loss_key(&k));
            }
            Event::PassAgain { .. } => {
                self.rechecks.insert(REPLAN_RECHECK.to_owned(), now);
            }
            Event::ReadOrders { symbol, read } => self.read_orders(symbol, read),
            Event::FirstStopUnproven {
                m,
                symbol,
                read,
                waited,
            } => {
                self.journal_unproven(&symbol, read);
                self.unproven = waited.then(|| {
                    let side = side_name(side_of(&m).1);
                    format!("{symbol} {side}: auto stop loss placed its stop before it could confirm your open orders, so a second stop may still be open. Check your stops.")
                });
            }
            Event::Warn { m, message } => {
                crate::state::Log::warn(&format!(
                    "{}: resident auto stop: {}",
                    self.account,
                    safe_cex_engine::diagnostic::scrub(&message.text)
                ));
                if TOLD_WARNINGS.contains(&message.key) {
                    self.note_warned(&m, true);
                }
                let told = self.warnings.get(&m).is_some_and(|(_, told)| *told);
                self.warnings.insert(m, (message, told));
            }
            Event::ClearWarning { m } => {
                self.warnings.remove(&m);
                self.note_warned(&m, false);
            }
            Event::JudgedPending { symbol, side, past } => {
                let verdict = if past {
                    "past its max loss: left alone until a page decides or it closes"
                } else {
                    "within its max loss: taken over"
                };
                crate::state::Log::info(&format!(
                    "{}: resident auto stop: {symbol} {} was open at turn-on, {verdict}",
                    self.account,
                    side_name(side)
                ));
            }
            Event::MoveWaitsForPrice { symbol, side } => {
                let side = format!("{symbol} {}", side_name(side));
                self.tell_price_wait(side, now);
            }
            Event::Record(record) => self.on_record(&record),
            Event::NearLiquidation { .. } => {}
        }
    }

    fn tell_price_wait(&mut self, side: String, now: f64) {
        self.price_waits
            .retain(|_, wait| now - wait.seen < PRICE_WAIT_OVER_MS);
        let wait = self.price_waits.entry(side.clone()).or_insert(PriceWait {
            since: now,
            seen: now,
            told: false,
        });
        wait.seen = now;
        if now - wait.since >= PRICE_WAIT_TOLD_MS && !std::mem::replace(&mut wait.told, true) {
            let notice = format!(
                "{side}: auto stop loss can't move your stop, because the exchange has sent no current price for 30 seconds. Your stop stays at its price, its size follows your position, and it moves by itself once there is a price."
            );
            self.port.emit("warning", json!(notice).to_string());
        }
    }

    /// Asks the engine for a read of `symbol`'s orders whose cover proves a side empty (TEAL-1002).
    /// The cover arrives with the rows, so an answer only says why no read was sent.
    fn read_orders(&mut self, symbol: String, read: u64) {
        let Some(namespace) = &self.read_namespace else {
            return;
        };
        let action = VenueAction::RefreshOrdersWithToken {
            symbols: Some(vec![symbol.clone()]),
            token: read_token(namespace, read),
        };
        let command = self.port.next_command_id();
        let mark = (self.mark)(command);
        let answer = self.port.command(Command::Venue { command, action });
        self.reads
            .entry(read)
            .or_insert_with(|| AskedRead {
                symbol,
                asks: Vec::new(),
                refused: None,
            })
            .asks
            .push((answer, mark));
    }

    /// Takes the answers of the reads asked for. An engine that cannot prove a read of a symbol is
    /// not asked again; a read no side waits on goes once it is answered.
    fn settle_reads(&mut self) {
        let (unprovable, maintainer) = (&mut self.unprovable, &self.maintainer);
        self.reads.retain(|number, read| {
            let (symbol, refused) = (&read.symbol, &mut read.refused);
            read.asks.retain_mut(|(answer, _)| {
                let Some(answer) = answer.now_or_never() else {
                    return true;
                };
                *refused = answer.err().map(|error| {
                    if error.kind == Some(ErrorKind::Unsupported) {
                        unprovable.insert(symbol.clone());
                    }
                    error.message
                });
                false
            });
            !read.asks.is_empty() || maintainer.awaits_read(*number)
        });
    }

    /// A first stop placed though no read proved its side empty, with that read's own reason.
    fn journal_unproven(&self, symbol: &str, read: u64) {
        let reason = if self.read_namespace.is_none() {
            "no randomness to name a read".to_owned()
        } else if self.unprovable.contains(symbol) {
            "its engine cannot prove one".to_owned()
        } else {
            self.reads
                .get(&read)
                .and_then(|read| read.refused.as_deref())
                .map_or_else(
                    || "none covered it in time".to_owned(),
                    safe_cex_engine::diagnostic::scrub,
                )
        };
        crate::state::Log::warn(&format!(
            "{}: resident auto stop: a first {symbol} stop goes without an orders read: {reason}",
            self.account
        ));
    }

    /// Tells the clients once of each open side that shows no stop loss while the maintainer's
    /// warning on it stands: they stand their own maintainer down, so nobody else says so.
    fn tell_no_stops(&mut self) {
        let mut notices = Vec::new();
        {
            let store = self.port.store();
            for (m, (warning, told)) in &mut self.warnings {
                let (symbol, side) = side_of(m);
                let held = match side {
                    PositionSide::Long => engine::PositionSide::Long,
                    PositionSide::Short => engine::PositionSide::Short,
                };
                let open = store
                    .positions
                    .iter()
                    .any(|p| p.symbol == symbol && p.side == held && p.contracts != 0.0);
                let last = ticker_last(&store, symbol);
                let protected = store
                    .orders
                    .iter()
                    .any(|order| limits_loss(&order_of(order), symbol, side, last));
                if !open || protected {
                    *told = false;
                } else if !*told && !self.maintainer.first_stop_waits(m) {
                    *told = true;
                    notices.push(no_stop_notice(m, warning));
                }
            }
        }
        for notice in notices {
            self.port.emit("warning", json!(notice).to_string());
        }
    }

    /// TEAL-631: each Auto SL record is one journal line; a window open past
    /// `UNPROTECTED_REPORT_AFTER_MS` is also one Sentry event per episode, from closed fields only.
    fn on_record(&self, record: &AutoStopRecord) {
        let line = format!("resident {}", record.diagnostic_line());
        let RecordBody::Unprotected {
            reason, last_error, ..
        } = &record.body
        else {
            return if record.warns() {
                crate::state::Log::warn(&line)
            } else {
                crate::state::Log::info(&line)
            };
        };
        if !record.is_overdue() {
            return crate::state::Log::warn(&line);
        }
        let fields = last_error.as_ref().map(|error| &error.fields);
        crate::state::Log::error(
            &line,
            &crate::telemetry::Report {
                kind: "resident_auto_stop.unprotected",
                summary: "resident auto stop: a position has had no stop past the report delay",
                user_id: Some(&self.owner),
                user_tag: Some(crate::accounts::user_tag(&self.owner)),
                venue: Some(&record.side.exchange),
                error_kind: fields.and_then(|fields| fields.kind.as_deref()),
                venue_code: fields.and_then(|fields| fields.venue_code.as_deref()),
                target: Some(reason.as_str()),
                ..Default::default()
            },
        );
    }

    /// Records each window open past the report delay, and every window's end once the resident
    /// stops writing (a client took over, or it is going away).
    fn check_unprotected(&mut self, handed_over: bool) {
        let now = executor::now_ms();
        if handed_over {
            self.maintainer
                .end_unprotected_windows(&self.account, WindowEnd::HandedOver, now);
        } else {
            self.maintainer.check_unprotected(now);
        }
        self.drain_events(now);
    }

    /// Waits up to `WRITE_ANSWER` for a write's answer, taking inputs meanwhile: a joiner is
    /// answered at once (TEAL-838), and a delivery or stop is queued for the round to see.
    /// It follows the account's trades too: one that closes and gives way to another meanwhile is over.
    async fn await_answer<F: std::future::Future>(
        &mut self,
        state: &mut AutoStopState,
        answer: F,
    ) -> Result<F::Output, tokio::time::error::Elapsed> {
        self.writing_out = true;
        let waited = self.while_taking_inputs(state, answer).await;
        self.writing_out = false;
        waited
    }

    /// `answer` within its bound, with every input taken and every closed trade noted as it arrives.
    async fn while_taking_inputs<F: std::future::Future>(
        &mut self,
        state: &mut AutoStopState,
        answer: F,
    ) -> Result<F::Output, tokio::time::error::Elapsed> {
        let mut inputs = self.inputs.take();
        let mut changes = self.port.subscribe();
        let waited = tokio::time::timeout(WRITE_ANSWER, async {
            tokio::pin!(answer);
            loop {
                self.note_blind(executor::now_ms());
                let cover_left = self
                    .cover
                    .as_ref()
                    .filter(|cover| cover.covers_any())
                    .and_then(|_| self.cover_ends())
                    .map(|at| Duration::from_millis((at - executor::now_ms()).max(0.0) as u64));
                let cover_ends = async {
                    match cover_left {
                        Some(left) => tokio::time::sleep(left).await,
                        None => std::future::pending().await,
                    }
                };
                // with no input left to take, the cover still ends in time
                let Some(open) = inputs.as_mut() else {
                    tokio::select! {
                        output = answer.as_mut() => break output,
                        () = cover_ends => self.withhold_cover(),
                    }
                    continue;
                };
                tokio::select! {
                    output = answer.as_mut() => break output,
                    () = cover_ends => self.withhold_cover(),
                    Some(_) = changes.recv() => {
                        if self.trades_moved() {
                            self.follow_trades_in_round(state);
                        }
                    }
                    input = open.recv() => match input {
                        Some(input) => {
                            self.take_input(input);
                        }
                        // closed: `run` sees it once this round ends
                        None => inputs = None,
                    },
                }
            }
        })
        .await;
        if self.inputs.is_none() {
            self.inputs = inputs;
        }
        waited
    }

    /// Settles the holds the store shows, but only once the native account confirms the order
    /// view they were read from (TEAL-935): a gap during the read spoils it, and the round waits
    /// for the next covering frame. `None` when unconfirmed; otherwise what the read settled.
    async fn settle_confirmed(&mut self, state: &mut AutoStopState) -> Option<Settled> {
        let now = executor::now_ms();
        if let Some(check) = &self.check_order_view {
            let needs = !self.held().is_empty() && self.coverage.covers(&self.port.store());
            if needs && !check().await {
                self.wait_for_orders();
                return None;
            }
        }
        let settled = settle_shown(
            &self.unresolved,
            &self.port.store(),
            &self.account,
            state,
            now,
            self.coverage,
            &mut self.failed,
        );
        for (symbol, side) in &settled.without {
            let side = side_name(guarded(*side));
            let k = format!("{}\0{}\0{symbol}\0{side}", self.owner, self.account);
            self.maintainer.note_none_rests(&k);
        }
        Some(settled)
    }

    /// Starts a wait for a current order list, logging it at most once a minute: a wait begun
    /// within a minute of a logged one is logged once that minute is over, if it still lasts.
    fn wait_for_orders(&mut self) {
        let now = executor::now_ms();
        let due = now - self.order_wait_logged_at >= ORDER_WAIT_LOG_EVERY_MS;
        let since = match &self.waiting_for_orders {
            Some(wait) if wait.logged || !due => return,
            Some(wait) => wait.since,
            None => now,
        };
        if due {
            self.order_wait_logged_at = now;
            crate::state::Log::info(&format!(
                "{}: resident auto stop waiting for a current order list",
                self.account
            ));
        }
        self.waiting_for_orders = Some(OrderWait { since, logged: due });
    }

    /// The symbols alone held back now, each by an order of its own the SDK can't read.
    fn unread_symbols(&self) -> Vec<String> {
        if self.coverage == OrderCoverage::Loaded {
            return Vec::new();
        }
        let store = self.port.store();
        store
            .orders_stale_symbols
            .iter()
            .map(|symbol| symbol.to_string())
            .collect()
    }

    /// Holds back `symbol` alone, logged once; the whole account when its list is stale for all.
    fn wait_for_symbol(&mut self, symbol: &str) {
        if !self.coverage.covers(&self.port.store()) {
            self.wait_for_orders();
            return;
        }
        if self.waiting_symbols.contains_key(symbol) {
            return;
        }
        crate::state::Log::info(&format!(
            "{}: resident auto stop waiting for a current order list of {symbol}",
            self.account
        ));
        let since = executor::now_ms();
        self.waiting_symbols.insert(
            symbol.to_owned(),
            OrderWait {
                since,
                logged: true,
            },
        );
    }

    /// Whether a symbol held back alone can be read again.
    fn symbol_current_again(&self) -> bool {
        let store = self.port.store();
        self.waiting_symbols
            .keys()
            .any(|symbol| self.coverage.covers_symbol(&store, symbol))
    }

    /// Ends a wait for a current order list, of the account and of each symbol that can be read
    /// again; a logged wait logs how long it lasted. A symbol still held keeps the account's wait.
    fn orders_current(&mut self) {
        let unread = self.unread_symbols();
        if let Some(wait) = &self.waiting_for_orders {
            for symbol in &unread {
                let held = self.waiting_symbols.entry(symbol.clone());
                let held = held.or_insert(OrderWait { ..*wait });
                held.since = held.since.min(wait.since);
            }
        }
        let now = executor::now_ms();
        self.waiting_symbols.retain(|symbol, wait| {
            let held = unread.contains(symbol);
            if !held && wait.logged {
                crate::state::Log::info(&format!(
                    "{}: resident auto stop order list of {symbol} current again after {} ms",
                    self.account,
                    (now - wait.since).max(0.0).round()
                ));
            }
            held
        });
        if let Some(wait) = self.waiting_for_orders.take().filter(|wait| wait.logged) {
            crate::state::Log::info(&format!(
                "{}: resident auto stop order list current again after {} ms",
                self.account,
                (executor::now_ms() - wait.since).max(0.0).round()
            ));
        }
    }

    /// Tells the all-clear (`risk.autoStop.resumed`) once for each side the held record marks
    /// paused, as soon as this resident writes on a current list: a successor's too, whose
    /// predecessor told the pause (TEAL-935 review B). A side Auto SL no longer maintains (excluded
    /// since) ends its pause with no notice, since its stop is not being updated.
    fn tell_resumed(&mut self) {
        if self.waiting_for_orders.is_some()
            || self.writer_now() != Writer::Resident
            || !self.coverage.covers(&self.port.store())
        {
            return;
        }
        let unread = self.unread_symbols();
        let paused = self.held().take_paused(executor::now_ms(), |symbol| {
            !unread.iter().any(|held| held == symbol)
        });
        for (symbol, stop) in paused {
            let excluded = self.policy.as_ref().is_none_or(|policy| {
                policy
                    .state
                    .is_auto_stop_excluded(&self.account, &symbol, guarded(stop))
            });
            if excluded {
                self.log_pause_ended(&symbol, stop, "its side is excluded from Auto SL");
                continue;
            }
            crate::state::Log::info(&format!(
                "{}: resident auto stop resumed on {symbol} {}",
                self.account,
                side_name(guarded(stop))
            ));
            (self.risk)(AccountBody::RiskAutoStopResumed {
                t0: RiskAutoStopResumedT0 {
                    symbol,
                    side: position_side(stop),
                },
            });
        }
    }

    /// Ends every told pause with no notice: Auto SL is off, so no stop is being updated and the
    /// all-clear would be untrue (TEAL-935 review B). The client turned it off itself.
    fn end_pauses_silently(&mut self, why: &str) {
        let paused = self.held().take_paused(executor::now_ms(), |_| true);
        for (symbol, stop) in paused {
            self.log_pause_ended(&symbol, stop, why);
        }
    }

    fn log_pause_ended(&self, symbol: &str, stop: engine::OrderSide, why: &str) {
        crate::state::Log::info(&format!(
            "{}: resident auto stop pause on {symbol} {} ended without a notice: {why}",
            self.account,
            side_name(guarded(stop))
        ));
    }

    /// A wait for a current order list past `ORDER_WAIT_NOTICE_MS` tells the trader, once per
    /// maintained side, that Auto SL is not updating its stop because the venue's open orders
    /// can't be confirmed (`risk.autoStop.paused`, TEAL-935). A symbol held back alone tells its own
    /// sides. Only while the resident writes.
    fn tell_order_pause(&mut self) {
        let now = executor::now_ms();
        let due = |wait: &OrderWait| now - wait.since >= ORDER_WAIT_NOTICE_MS;
        let account = self.waiting_for_orders.as_ref().is_some_and(due);
        let held: BTreeSet<String> = self
            .waiting_symbols
            .iter()
            .filter(|(_, wait)| due(wait))
            .map(|(symbol, _)| symbol.clone())
            .collect();
        if !account && held.is_empty()
            || self.page_places().is_some()
            || self.writer_now() != Writer::Resident
        {
            return;
        }
        let Some(policy) = &self.policy else {
            return;
        };
        let sides: Vec<(String, bool)> = self
            .port
            .store()
            .positions
            .iter()
            .filter(|position| position.contracts != 0.0)
            .filter(|position| account || held.contains(&position.symbol))
            .map(|position| position_of(position, None))
            .filter(|position| {
                !policy
                    .state
                    .is_auto_stop_excluded(&self.account, &position.symbol, position.side)
            })
            .map(|position| (position.symbol, position.side == PositionSide::Long))
            .collect();
        let told = self.held().paused();
        for (symbol, long) in sides {
            let stop = if long {
                engine::OrderSide::Sell
            } else {
                engine::OrderSide::Buy
            };
            if told.contains(&(symbol.clone(), stop)) {
                continue;
            }
            self.held().set_paused(&symbol, stop, true, now);
            crate::state::Log::warn(&format!(
                "{}: resident auto stop paused on {symbol} {}: order list not current",
                self.account,
                if long { "long" } else { "short" }
            ));
            (self.risk)(AccountBody::RiskAutoStopPaused {
                t0: RiskAutoStopPausedT0 {
                    symbol,
                    side: event_side(long),
                    reason: AUTO_STOP_ORDERS_UNCONFIRMED.into(),
                },
            });
        }
    }

    /// Whether the round may still write, read again right before each write: the count of
    /// maintaining holds its admission compares against, or None once anything has changed.
    /// `beside_page`: whether this write goes out although a page places the stops.
    fn may_send(
        &mut self,
        symbols: &[&str],
        beside_page: impl FnOnce(&Self) -> bool,
    ) -> Option<u64> {
        // a newer delivery or a stop that arrived during this round ends it before it writes
        if self.take_inputs()
            || (self.gate.delivered)() > self.round_revision
            || self.writer_now() != Writer::Resident
            || self.page_places().is_some() && !beside_page(self)
        {
            return None;
        }
        if self.coverage == OrderCoverage::Current && !self.coverage.covers(&self.port.store()) {
            self.wait_for_orders();
            return None;
        }
        let unread = {
            let store = self.port.store();
            let mut symbols = symbols.iter();
            symbols
                .find(|symbol| !self.coverage.covers_symbol(&store, symbol))
                .map(|symbol| (*symbol).to_owned())
        };
        if let Some(symbol) = unread {
            self.wait_for_symbol(&symbol);
            return None;
        }
        // told `client` during this round (a joiner taken just now, a settled write): the next
        // round takes over, and settles
        self.note_maintainers();
        // #4464 review J2: admission and the engine's claim compare against this count, the one
        // the settle below passed on, so a maintaining page held after it refuses the write
        let maintaining = self.maintaining_seen.unwrap_or_default();
        if self.acting != Writer::Resident || self.writer != Writer::Resident {
            return None;
        }
        if std::mem::take(&mut self.client_may_write) {
            self.settle_until = executor::now_ms() + TAKEOVER_SETTLE.as_millis() as f64;
        }
        // a settle started mid-round (a client came and went) holds this round too
        if executor::now_ms() < self.settle_until {
            self.rechecks
                .insert(TAKEOVER_RECHECK.to_owned(), self.settle_until);
            return None;
        }
        Some(maintaining)
    }

    /// Gives each entry's filled part its own stop where the venue starts the attached one only
    /// once the entry has filled whole (TEAL-1292), Auto SL on or off. The engine says which
    /// entries are due; its command reads the venue again and decides what is placed.
    async fn cover_filled_parts(&mut self, state: &mut AutoStopState) {
        self.rechecks.remove(COVER_RECHECK);
        if !self.covers_filled_parts() {
            return;
        }
        loop {
            let asked = self.port.command(Command::Venue {
                command: self.port.next_command_id(),
                action: VenueAction::FilledPartsDue,
            });
            let parts = match tokio::time::timeout(READ_ANSWER, asked).await {
                Ok(Ok(reply)) => serde_json::from_str::<FilledParts>(&reply).ok(),
                _ => None,
            };
            let next = match &parts {
                Some(parts) if parts.due.is_empty() => parts.next,
                Some(_) => None,
                None => Some(executor::now_ms() + COVER_RETRY_MS),
            };
            let Some(part) = parts.and_then(|parts| parts.due.into_iter().next()) else {
                if let Some(at) = next {
                    self.rechecks.insert(COVER_RECHECK.to_owned(), at);
                }
                return;
            };
            if !self.cover_filled_part(state, part).await {
                let at = executor::now_ms() + COVER_RETRY_MS;
                self.rechecks.insert(COVER_RECHECK.to_owned(), at);
                return;
            }
        }
    }

    /// Sends one cover under the round's authority. False when nothing was sent.
    async fn cover_filled_part(&mut self, state: &mut AutoStopState, part: FilledPart) -> bool {
        let entry = self.port.store().order(&part.id).map(|e| e.symbol.clone());
        let symbols: Vec<&str> = entry.as_deref().into_iter().collect();
        let Some(maintaining) = self.may_send(&symbols, |_| false) else {
            return false;
        };
        let Some(authority) = (self.gate.authority)(self.round_revision, maintaining) else {
            self.settle_again_if_maintained();
            return false;
        };
        let id = self.port.next_command_id();
        let (admit, port) = (self.gate.admit.clone(), self.port.clone());
        let mut command = Some(Command::CoverFilledPart {
            command: id,
            id: part.id,
        });
        let (mark, account) = (&self.mark, &self.account);
        let (mut marked, mut queued) = (None, None);
        let hold = admit(self.round_revision, maintaining, &mut || {
            crate::state::Log::info(&format!("{account}: resident stop for a filled part"));
            marked = Some(mark(id));
            queued = command
                .take()
                .map(|command| port.command_with_authority(command, authority.clone()));
        });
        let (Some(_hold), Some(queued)) = (hold, queued) else {
            self.settle_again_if_maintained();
            return false;
        };
        let _marked = marked;
        let failure = match self.await_answer(state, queued).await {
            Ok(Ok(_)) => None,
            Ok(Err(error)) => Some(error),
            Err(_) => Some(VenueError::new(COVER_UNCONFIRMED).outcome(Outcome::Unknown)),
        };
        self.after_write(state);
        let Some(error) = failure else {
            return true;
        };
        crate::state::Log::warn(&format!(
            "{}: resident stop for a filled part failed: {}",
            self.account, error.message
        ));
        let sent = error.outcome != Some(Outcome::NotSent);
        // A retry that is refused again says nothing new. After an unknown one the retry sends
        // nothing while that may still land; another unknown one is another stop.
        if sent && !(part.again && error.outcome == Some(Outcome::Rejected)) {
            self.port.emit("warning", json!(error.message).to_string());
        }
        sent
    }

    /// Whether a side without a stop first asks for its price (TEAL-1577). It gets its stop on the best older one
    /// once a read of at most `PRICE_READ` was tried; what that read brings is planned on first. A stop that rests
    /// waits in the planner (`StoreView::price_is_old`). A part for a position that grew asks too, and like every write
    /// the host turns away before sending, is planned again with nothing on its way.
    async fn asks_for_price(&mut self, state: &mut AutoStopState, action: &Action) -> bool {
        let Action::PlaceStop {
            symbol,
            replaces: None,
            ..
        } = action
        else {
            return false;
        };
        let symbol = symbol.clone();
        if !self.port.store().price_is_old(&symbol) {
            return false;
        }
        let now = executor::now_ms();
        let asked = self.price_reads.get(&symbol);
        if asked.is_some_and(|at| (0.0..PRICE_READ_KEPT_MS).contains(&(now - at))) {
            return false;
        }
        let read = self.port.command(Command::Venue {
            command: self.port.next_command_id(),
            action: VenueAction::ReadTicker {
                symbol: symbol.clone(),
            },
        });
        // Most venues have no such read and say so at once.
        let _ = self
            .while_taking_inputs(state, tokio::time::timeout(PRICE_READ, read))
            .await;
        let now = executor::now_ms();
        self.price_reads
            .retain(|_, at| now - *at < PRICE_READ_KEPT_MS);
        self.price_reads.insert(symbol, now);
        self.rechecks.insert(PRICE_RECHECK.to_owned(), now);
        true
    }

    async fn send(&mut self, state: &mut AutoStopState, action: Action) -> SendResult {
        match &action {
            Action::Pause { delay_ms } => {
                // nothing is out, so a page that joins or an account that stops is told at once
                let pause = Duration::from_millis(*delay_ms as u64);
                let _ = self
                    .while_taking_inputs(state, tokio::time::sleep(pause))
                    .await;
                return SendResult::Done { ids: Vec::new() };
            }
            // only Coinbase asks: its engine answers before it has read the list (`refresh_uncovered_orders`)
            Action::ReadOrders { .. } => {
                return SendResult::Failed {
                    message: "this venue cannot prove an orders read".into(),
                    may_have_taken_effect: false,
                    fields: FailureFields::default(),
                };
            }
            Action::ReadPosition { symbol, side } => {
                let read = match self.may_ask_exchange() {
                    true => {
                        let read = self.read_positions();
                        self.while_taking_inputs(state, read).await.ok().flatten()
                    }
                    false => None,
                };
                let flat = read.is_some_and(|read| {
                    matches!(side_position(&read, symbol, *side), SidePosition::Flat)
                });
                return match flat {
                    true => SendResult::Done { ids: Vec::new() },
                    false => SendResult::Failed {
                        message: "nothing proves the side flat".into(),
                        may_have_taken_effect: false,
                        fields: FailureFields::default(),
                    },
                };
            }
            Action::Amend { .. } | Action::PlaceStop { .. } | Action::Cancel { .. } => {}
        }
        if self.asks_for_price(state, &action).await {
            return SendResult::AccountChanged;
        }
        let written: Vec<&str> = match &action {
            Action::Amend { order, .. } => vec![order.symbol.as_str()],
            Action::Cancel { orders } => orders.iter().map(|o| o.symbol.as_str()).collect(),
            Action::PlaceStop { symbol, .. } => vec![symbol.as_str()],
            Action::Pause { .. } | Action::ReadOrders { .. } | Action::ReadPosition { .. } => {
                Vec::new()
            }
        };
        let beside_page = |own: &Self| own.cancels_orphans_alone(state, &action);
        let Some(maintaining) = self.may_send(&written, beside_page) else {
            return SendResult::AccountChanged;
        };
        let sides: Vec<String> = match &action {
            Action::Amend { order, .. } => vec![side_key(&order.symbol, engine_side(order.side))],
            Action::Cancel { orders } => orders
                .iter()
                .map(|order| side_key(&order.symbol, engine_side(order.side)))
                .collect(),
            Action::PlaceStop { symbol, side, .. } => vec![side_key(symbol, engine_side(*side))],
            Action::Pause { .. } | Action::ReadOrders { .. } | Action::ReadPosition { .. } => {
                Vec::new()
            }
        };
        let Some(settled) = self.settle_confirmed(state).await else {
            return SendResult::AccountChanged;
        };
        // the release this may publish names the stop it was for (TEAL-656)
        self.keep_confirmed(state);
        self.tell_missed(state, settled.missed);
        // #4464 review H, I: a hold that ended since the round planned, here or in another resident
        // sharing the holds, may have shown a stop this write was planned without
        let ended = {
            let held = self.held();
            sides
                .iter()
                .any(|key| self.planned_held.contains(key) && !held.contains_key(key))
        };
        if ended {
            self.rechecks
                .insert(REPLAN_RECHECK.to_owned(), executor::now_ms());
            return SendResult::AccountChanged;
        }
        // the sides this write changes, each with the hold it takes until its outcome shows
        // (TEAL-898 3: an amend or cancel too, so an unknown one is never resent)
        let mut changes: BTreeMap<String, Unresolved> = BTreeMap::new();
        match &action {
            Action::Amend {
                order,
                price,
                amount,
            } => {
                let side = engine_side(order.side);
                changes.insert(
                    side_key(&order.symbol, side),
                    Unresolved::of(
                        &order.symbol,
                        side,
                        BTreeSet::from([order.id.clone()]),
                        Pending::Amend {
                            price: *price,
                            amount: *amount,
                        },
                    ),
                );
            }
            Action::Cancel { orders } => {
                for order in orders {
                    let side = engine_side(order.side);
                    changes
                        .entry(side_key(&order.symbol, side))
                        .or_insert_with(|| {
                            Unresolved::of(&order.symbol, side, BTreeSet::new(), Pending::Cancel)
                        })
                        .ids
                        .insert(order.id.clone());
                }
            }
            Action::PlaceStop { .. }
            | Action::Pause { .. }
            | Action::ReadOrders { .. }
            | Action::ReadPosition { .. } => {}
        }
        // a write that may be in effect unseen holds its side: nothing there is moved or
        // cancelled, since a stop it cannot tell from its own may be the trader's (Codex r3 2)
        if changes.keys().any(|key| self.held().contains_key(key)) {
            return SendResult::AccountChanged;
        }
        let placed_price = match &action {
            Action::PlaceStop { price, .. } => *price,
            _ => f64::NAN,
        };
        let placement = match &action {
            Action::PlaceStop {
                symbol,
                side,
                amount,
                ..
            } => {
                let key = side_key(symbol, engine_side(*side));
                // only its list is awaited: that list starts the next pass, and `tell_unseen` speaks if none comes
                let awaits_list = {
                    let store = self.port.store();
                    let held = self.held();
                    held.get(&key)
                        .is_some_and(|held| held.unproven(&store) || held.failed_move.is_some())
                };
                if awaits_list {
                    return SendResult::AccountChanged;
                }
                if self.held().contains_key(&key) {
                    if self.warned.insert(key.clone()) {
                        crate::state::Log::warn(&format!(
                            "{}: resident auto stop: an earlier {symbol} stop may rest; not placing another",
                            self.account
                        ));
                    }
                    return SendResult::Failed {
                        message: "an earlier stop on this side may rest".into(),
                        may_have_taken_effect: true,
                        fields: FailureFields::default(),
                    };
                }
                if self.placement_unsettled(symbol, engine_side(*side)) {
                    return SendResult::AccountChanged;
                }
                let tag = {
                    let store = self.port.store();
                    let max = store
                        .markets
                        .get(symbol)
                        .map_or(0.0, |market| market.limits.amount.max);
                    auto_stop_tag(&store.venue, *amount, max)
                };
                changes.insert(
                    key.clone(),
                    Unresolved::placed(
                        symbol,
                        engine_side(*side),
                        BTreeSet::new(),
                        tag.clone(),
                        placed_price,
                    ),
                );
                Some((key, symbol.clone(), engine_side(*side), tag))
            }
            _ => None,
        };
        let old = match &action {
            Action::PlaceStop { replaces, .. } => replaces.clone(),
            _ => None,
        };
        // an amend the venue performs as cancel and re-place answers with the replacement's id
        let amended = match &action {
            Action::Amend { order, .. } => Some((
                side_key(&order.symbol, engine_side(order.side)),
                order.symbol.clone(),
                engine_side(order.side),
                order.id.clone(),
            )),
            _ => None,
        };
        // BloFin moves a part-filled entry's stop by placing the entry again: its answer names that
        // entry, not a stop (TEAL-1292)
        let answers_with_entry = matches!(&action, Action::Amend { order, .. }
            if self.port.store().venue == "blofin" && order.is_attached());
        let capabilities = self.port.capabilities();
        let id = self.port.next_command_id();
        let (kind, command) = match action {
            Action::Amend {
                order,
                price,
                amount,
            } => (
                "amend",
                amend_command(
                    &capabilities,
                    id,
                    order.id.clone(),
                    order.symbol.clone(),
                    price,
                    amount,
                ),
            ),
            Action::PlaceStop {
                symbol,
                side,
                price,
                amount,
                replaces,
            } => (
                "place",
                Command::PlaceOrders {
                    command: id,
                    orders: vec![stop_order(
                        &self.port.store().venue,
                        &symbol,
                        side,
                        price,
                        amount,
                        placement.as_ref().and_then(|(.., tag)| tag.clone()),
                        replaces,
                    )],
                },
            ),
            Action::Cancel { orders } => (
                "cancel",
                cancel_command(
                    &capabilities,
                    id,
                    orders
                        .iter()
                        .map(|order| CancelOrderRef {
                            id: order.id.clone(),
                            symbol: order.symbol.clone(),
                        })
                        .collect(),
                ),
            ),
            Action::Pause { .. } | Action::ReadOrders { .. } | Action::ReadPosition { .. } => {
                unreachable!("answered above, before any write")
            }
        };
        let ours: BTreeMap<String, u64> = changes
            .iter()
            .map(|(key, placement)| (key.clone(), placement.token))
            .collect();
        // TEAL-872..874: what may still send it once it is queued, read again by the engine
        let Some(authority) = (self.gate.authority)(self.round_revision, maintaining) else {
            self.settle_again_if_maintained();
            return SendResult::AccountChanged;
        };
        let mut marked = None;
        let (admit, port, account, mark) = (
            self.gate.admit.clone(),
            self.port.clone(),
            &self.account,
            &self.mark,
        );
        let (mut command, mut queued) = (Some(command), None);
        let (holds, mut provisional) = (self.unresolved.clone(), Some(changes));
        let Some(_hold) = admit(self.round_revision, maintaining, &mut || {
            let mut held = holds
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            // checked again under the locks admission takes: another resident on this account
            // (a successor built before publication) may have taken the side since (Claude r5)
            if ours.keys().any(|key| held.contains_key(key)) {
                return;
            }
            // the order audit line that follows is this write's: it names the account, not the writer
            crate::state::Log::info(&format!("{account}: resident auto stop {kind}"));
            // held before it is queued: a task cut short mid-write (a same-box rebuild) leaves its
            // side held for the next resident, never free
            let now = executor::now_ms();
            for (key, placement) in provisional.take().into_iter().flatten() {
                held.hold(key, placement, now);
            }
            drop(held);
            marked = Some(mark(id));
            queued = command
                .take()
                .map(|command| port.command_with_authority(command, authority.clone()));
        }) else {
            self.settle_again_if_maintained();
            return SendResult::AccountChanged;
        };
        let Some(queued) = queued else {
            return SendResult::AccountChanged;
        };
        // the command stays marked as the resident's until this write is over (TEAL-898)
        let _marked = marked;
        let summary = if placement.is_some() {
            PLACEMENT_UNRESOLVED
        } else {
            CHANGE_UNRESOLVED
        };
        let venue = self.port.store().venue.clone();
        let mut placed_ids: Option<BTreeSet<String>> = None;
        let mut replaced: Vec<String> = Vec::new();
        // a tagged placement cut short is still found by its tag
        let tagged = placement.as_ref().is_some_and(|(.., tag)| tag.is_some());
        // until it is answered nothing says the stop rests
        let side = placement.as_ref().map(|(_, symbol, side, _)| {
            let long = position_side(*side) == EventPositionSide::Long;
            (symbol.clone(), long)
        });
        let unplaced_before = side
            .as_ref()
            .and_then(|side| self.unplaced.get(side).copied());
        if let Some(side) = &side {
            let ends = executor::now_ms() + COVER_KEPT_MS;
            self.unplaced.entry(side.clone()).or_insert(ends);
        }
        let mut unanswered =
            Unanswered((!tagged).then(|| (self.owner.clone(), venue.clone(), summary)));
        let answer = self.await_answer(state, queued).await;
        // answered, or timed out and reported below: either way not cut short
        unanswered.0 = None;
        let Ok(answer) = answer else {
            crate::state::Log::warn(&format!(
                "{}: resident auto stop {kind}: no answer in {}s; it may still complete",
                self.account,
                WRITE_ANSWER.as_secs()
            ));
            match placement {
                Some((key, symbol, side, tag)) => {
                    let told =
                        self.auto_stop_failed(state, &symbol, side, placed_price, UNCONFIRMED);
                    let token = ours[&key];
                    self.hold(
                        key,
                        token,
                        Unresolved {
                            told,
                            ..Unresolved::placed(&symbol, side, BTreeSet::new(), tag, placed_price)
                        },
                    );
                }
                // its provisional holds stay
                None => {
                    report_unresolved(&self.owner, &venue, CHANGE_UNRESOLVED);
                    self.note_failed_move(&ours);
                }
            }
            self.ask_orders(ours.keys());
            self.after_write(state);
            return SendResult::Failed {
                message: "no answer; the write may still complete".into(),
                may_have_taken_effect: true,
                fields: FailureFields::default(),
            };
        };
        let mut failure = None;
        let result = match answer {
            Ok(reply) if placement.is_some() => match serde_json::from_str::<Vec<String>>(&reply) {
                // held under the id its row will have (BloFin, TEAL-959)
                Ok(ids) => SendResult::Done {
                    ids: ids.iter().map(|id| stop_row_id(&venue, id)).collect(),
                },
                // a placement whose ids cannot be read may rest
                Err(_) => {
                    failure = Some(UNCONFIRMED);
                    SendResult::Failed {
                        message: "the placement's answer could not be read".into(),
                        may_have_taken_effect: true,
                        fields: FailureFields::default(),
                    }
                }
            },
            Ok(reply) => {
                let ids = serde_json::from_str::<Vec<String>>(&reply).unwrap_or_default();
                if answers_with_entry {
                    SendResult::Done { ids }
                } else {
                    replaced = ids.iter().map(|id| stop_row_id(&venue, id)).collect();
                    SendResult::Done { ids: Vec::new() }
                }
            }
            Err(error)
                if error.outcome == Some(Outcome::NotSent)
                    && error.message == safe_cex_native::RESIDENT_ORDER_VIEW_CHANGED =>
            {
                self.wait_for_orders();
                SendResult::AccountChanged
            }
            Err(error) => {
                placed_ids = error.partial.as_ref().map(|partial| {
                    partial
                        .order_ids
                        .iter()
                        .map(|id| stop_row_id(&venue, id))
                        .collect()
                });
                failure = Some(failure_reason(&error));
                SendResult::Failed {
                    may_have_taken_effect: may_have_taken_effect(&error),
                    fields: failure_fields(&error),
                    message: error.message,
                }
            }
        };
        let uncertain = matches!(
            result,
            SendResult::Failed {
                may_have_taken_effect: true,
                ..
            }
        );
        // #4464 second review: a write its authority fenced after admission (a maintaining page
        // held, a newer revision delivered or the key returned before the claim) is the account
        // changing, not the venue refusing: it settles or replans, never the refusal backoff
        let fenced = matches!(
            result,
            SendResult::Failed {
                may_have_taken_effect: false,
                ..
            }
        ) && authority().is_none();
        if let Some(side) = side {
            let ends = match &result {
                SendResult::Done { .. } => None,
                _ if fenced => unplaced_before,
                // a rate limit passes: like an unknown outcome it has its 8 s from the send
                SendResult::Failed { fields, .. }
                    if uncertain
                        || fields.kind.as_deref() == Some(ErrorKind::RateLimited.as_str()) =>
                {
                    self.unplaced.get(&side).copied()
                }
                SendResult::Failed { .. } => Some(executor::now_ms()),
                SendResult::AccountChanged => unplaced_before,
            };
            match ends {
                Some(ends) => self.unplaced.insert(side, ends),
                None => self.unplaced.remove(&side),
            };
        }
        // a cancel too: the engine shows the stop as cancelling until a list leaves it out
        let ask = uncertain || matches!(result, SendResult::Done { .. });
        // a placement that is or may be resting holds its side until the store shows it
        if let Some((key, symbol, side, tag)) = placement {
            if let Some(old) = old.filter(|_| {
                matches!(result, SendResult::Done { .. })
                    && lists_its_own_sends(&self.port.store(), &symbol)
            }) {
                let since = executor::now_ms();
                self.rechecks
                    .insert(both_rest_key(&key), since + MOVE_DEADLINE_MS);
                let (symbol, price) = (symbol.clone(), placed_price);
                self.replacing.insert(
                    key.clone(),
                    Replacing {
                        symbol,
                        side,
                        old,
                        price,
                        since,
                    },
                );
            }
            let mut told = false;
            match failure {
                // fenced after admission (a maintaining page joined, the key went back to a client,
                // or a newer revision arrived and the resident replans): not the stop failing
                _ if fenced => {}
                Some(reason) => {
                    told = self.auto_stop_failed(state, &symbol, side, placed_price, reason);
                }
                // the last one taken there was never listed: this answer proves no more
                None if self.held().was_unlisted(&key) => {}
                // its side holds its maintained stop again: a later failure is news
                None => {
                    self.failed.remove(&(
                        symbol.clone(),
                        position_side(side) == EventPositionSide::Long,
                    ));
                }
            }
            let ids = match &result {
                SendResult::Done { ids } => Some(ids.iter().cloned().collect()),
                _ if uncertain => Some(placed_ids.unwrap_or_default()),
                _ => None,
            };
            match ids {
                Some(ids) => self.hold(
                    key.clone(),
                    ours[&key],
                    Unresolved {
                        told,
                        ..Unresolved::placed(&symbol, side, ids, tag, placed_price)
                    },
                ),
                // proven to have taken no effect: its provisional hold goes
                None => {
                    self.held()
                        .release_for(&key, ours[&key], executor::now_ms());
                }
            }
        } else if let Some((key, symbol, side, target)) = amended
            && let ids = replaced
                .into_iter()
                .chain(placed_ids.into_iter().flatten())
                .filter(|id| *id != target)
                .collect::<BTreeSet<String>>()
            && !answers_with_entry
            && !ids.is_empty()
        {
            // #4464 review B1: the venue replaced the stop (a Bitget UTA whole stop): the new
            // order is the resident's, held as a placement until the store shows it. That holds too
            // where it was accepted and only the old one's cancel is unclear (KuCoin, TEAL-1543)
            if uncertain {
                report_unresolved(&self.owner, &venue, CHANGE_UNRESOLVED);
            }
            let now = executor::now_ms();
            for id in &ids {
                state.remember_own_auto_stop_on(id, &self.account, &symbol, guarded(side), now);
            }
            let side_name = side_name(guarded(side));
            let k = format!("{}\0{}\0{symbol}\0{side_name}", self.owner, self.account);
            self.maintainer
                .note_stop_replaced(&k, &target, ids.iter().cloned().collect(), now);
            if uncertain {
                let ids = ids.iter().cloned().collect();
                self.maintainer
                    .note_old_stop_unconfirmed(&k, &target, ids, now);
            }
            let token = ours[&key];
            self.hold(key, token, Unresolved::new(&symbol, side, ids));
        } else if uncertain {
            // an amend or cancel that may be in effect keeps its holds until the store shows it
            report_unresolved(&self.owner, &venue, CHANGE_UNRESOLVED);
            self.note_failed_move(&ours);
        } else {
            // answered, or proven to have taken no effect: nothing of it is pending
            let (mut held, now) = (self.held(), executor::now_ms());
            for (key, token) in &ours {
                held.release_for(key, *token, now);
            }
        }
        if ask {
            // only now: a list asked for before its hold began shows nothing of this write
            self.ask_orders(ours.keys());
        }
        self.after_write(state);
        if fenced {
            // `after_write` started the settle if a maintaining client was held since
            let (key, at) = if executor::now_ms() < self.settle_until {
                (TAKEOVER_RECHECK, self.settle_until)
            } else {
                (REPLAN_RECHECK, executor::now_ms())
            };
            self.rechecks.insert(key.to_owned(), at);
            return SendResult::AccountChanged;
        }
        result
    }

    /// `risk.autoStop.failed` for the side a stop of `stop_side` protects, once until that side
    /// holds a stop again or goes flat (`rearm_flat_sides`). Returns whether it was sent.
    fn auto_stop_failed(
        &mut self,
        state: &AutoStopState,
        symbol: &str,
        stop_side: engine::OrderSide,
        price: f64,
        reason: &str,
    ) -> bool {
        let long = position_side(stop_side) == EventPositionSide::Long;
        if self.failed.contains_key(&(symbol.to_owned(), long)) {
            return false;
        }
        self.tell_failed(state, symbol, stop_side, Some(price), reason);
        true
    }

    /// Sends `risk.autoStop.failed`, without a price where none is known.
    fn tell_failed(
        &mut self,
        state: &AutoStopState,
        symbol: &str,
        stop_side: engine::OrderSide,
        price: Option<f64>,
        reason: &str,
    ) {
        let side = position_side(stop_side);
        let key = (symbol.to_owned(), side == EventPositionSide::Long);
        let resting = self.owned_working_stops(state, symbol, guarded(stop_side));
        self.failed.insert(key, resting);
        crate::state::Log::warn(&format!(
            "{}: resident auto stop: {symbol} {} stop failed: {reason}",
            self.account,
            match side {
                EventPositionSide::Long => "long",
                EventPositionSide::Short => "short",
            }
        ));
        (self.risk)(AccountBody::RiskAutoStopFailed {
            t0: RiskAutoStopFailedT0 {
                symbol: symbol.to_owned(),
                side,
                reason: reason.to_owned(),
            },
            t1: T1::Present(RiskAutoStopFailedT1 {
                stop_price: price.and_then(positive),
            }),
        });
    }

    /// TEAL-1087: each stop never seen is told once, whatever its side was told before, so none is
    /// given up in silence. A page that maintains the account warns its own trader.
    fn tell_missed(&mut self, state: &AutoStopState, missed: Vec<Missed>) {
        if self.writer != Writer::Resident {
            return;
        }
        for (symbol, side, price) in missed {
            let long = position_side(side) == EventPositionSide::Long;
            self.unplaced
                .insert((symbol.clone(), long), executor::now_ms());
            self.tell_failed(state, &symbol, side, price, UNCONFIRMED);
        }
    }

    /// Tells the stops still held and unseen 15 s after their answer (or their restore): until the hold
    /// ends nothing is written on that side, so the old stop may stay past the max loss.
    fn tell_unseen(&mut self, state: &AutoStopState) {
        if self.writer != Writer::Resident {
            return;
        }
        let now = executor::now_ms();
        let mut missed = Vec::new();
        {
            let store = self.port.store();
            let mut held = self
                .unresolved
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            for placement in held.values_mut() {
                let Some(untold) = placement.missed() else {
                    continue;
                };
                let due = placement.since + MOVE_DEADLINE_MS;
                if due > now {
                    // a restored or inherited hold has no recheck of its own yet
                    let key = unlisted_key(&side_key(&placement.symbol, placement.side));
                    self.rechecks.entry(key).or_insert(due);
                } else if placement.unseen(&store) {
                    placement.told = true;
                    missed.push(untold);
                }
            }
        }
        self.tell_missed(state, missed);
    }

    /// The moves among the holds `ours` ended with nobody knowing whether they took effect.
    fn note_failed_move(&mut self, ours: &BTreeMap<String, u64>) {
        let now = executor::now_ms();
        for hold in self.held().values_mut() {
            if matches!(hold.write, Pending::Amend { .. })
                && ours.values().any(|own| *own == hold.token)
            {
                hold.failed_move = Some(FailedMove {
                    ended: now,
                    none_at: None,
                    reads: Vec::new(),
                    ask_at: now,
                    delay: FAILED_MOVE_READS_MS,
                });
            }
        }
        self.rechecks
            .insert(REPLAN_RECHECK.to_owned(), executor::now_ms());
    }

    /// Asks for the lists that settle a failed move, never more often than every `FAILED_MOVE_READS_MS`, and tells the trader once
    /// as soon as they show that the position has no stop, or after 15 s without a list up to date (TEAL-1617).
    fn follow_failed_moves(&mut self, state: &AutoStopState) {
        if self.writer != Writer::Resident {
            return;
        }
        let now = executor::now_ms();
        let (mut asks, mut without) = (Vec::new(), Vec::new());
        {
            let store = self.port.store();
            let mut held = self
                .unresolved
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            for (key, hold) in held.iter_mut() {
                let none = hold.shows_none(&store);
                let current = OrderCoverage::Current;
                let unread = !current.covers_symbol(&store, &hold.symbol)
                    || open_on(&store, &hold.symbol, guarded(hold.side), current).is_none();
                let Some(failed) = &mut hold.failed_move else {
                    continue;
                };
                if now >= failed.ask_at {
                    failed.ask_at = now + failed.delay;
                    if now - failed.ended >= FAILED_MOVE_FAST_MS {
                        failed.delay = (failed.delay * 2.0).min(FAILED_MOVE_SLOWEST_MS);
                    }
                    asks.push((key.clone(), hold.symbol.clone()));
                }
                self.rechecks.insert(unlisted_key(key), failed.ask_at);
                // a list that stays out of date shows nothing, and the trader hears that too
                let late = unread && now - failed.ended >= MOVE_DEADLINE_MS;
                if (none || late) && !std::mem::replace(&mut hold.told, true) {
                    let price = match hold.write {
                        Pending::Amend { price, .. } => price.unwrap_or(f64::NAN),
                        _ => f64::NAN,
                    };
                    without.push((hold.symbol.clone(), hold.side, price));
                }
            }
        }
        for (key, symbol) in &asks {
            let provable = !self.unprovable.contains(symbol);
            if let Some(namespace) = self.read_namespace.as_deref().filter(|_| provable) {
                self.move_reads += 1;
                let read = self.move_reads;
                let token = read_token(namespace, read);
                if let Some(failed) = (self.held().iter_mut())
                    .find_map(|(held, hold)| (held == key).then_some(hold.failed_move.as_mut())?)
                {
                    failed.reads.push((token, now));
                    let surplus = failed.reads.len().saturating_sub(MOVE_READS_KEPT);
                    failed.reads.drain(..surplus);
                }
                self.read_orders(symbol.clone(), read);
            } else {
                // no cover proves its reads, so only the date of its own lists can (`account_orders_read_at`)
                drop(self.port.command(Command::Venue {
                    command: self.port.next_command_id(),
                    action: VenueAction::RefreshOrders {
                        symbols: Some(vec![symbol.clone()]),
                    },
                }));
            }
        }
        if !asks.is_empty() && self.port.capabilities().fresh_positions {
            let read = self.read_positions();
            self.side_reads
                .push(Box::pin(async move { (Vec::new(), now, read.await) }));
        }
        for (symbol, side, price) in without {
            self.auto_stop_failed(state, &symbol, side, price, UNCONFIRMED);
        }
    }

    /// Tells the sides where a replaced stop still rests beside its accepted replacement after 15 s: if both fire,
    /// the second opens a position the other way. One whose new stop is still unseen is `tell_unseen`'s.
    fn tell_both_rest(&mut self, state: &AutoStopState) {
        let now = executor::now_ms();
        let mut told = Vec::new();
        {
            let store = self.port.store();
            let held = self.held_apart();
            self.replacing.retain(|key, replaced| {
                let rests = store.orders.iter().any(|order| {
                    use engine::OrderStatus::{Canceled, Closed};
                    order.id == replaced.old && !matches!(order.status, Closed | Canceled)
                });
                if rests && now - replaced.since >= MOVE_DEADLINE_MS && !held.contains(key) {
                    told.push((replaced.symbol.clone(), replaced.side, replaced.price));
                    return false;
                }
                rests
            });
        }
        if self.writer != Writer::Resident {
            return;
        }
        for (symbol, side, price) in told {
            self.auto_stop_failed(state, &symbol, side, price, UNCONFIRMED);
        }
    }

    /// The sides whose placement nobody has seen yet: `tell_missed` and `tell_unseen` speak for those.
    fn held_apart(&self) -> BTreeSet<String> {
        self.held()
            .iter()
            .filter(|(_, placement)| placement.missed().is_some())
            .map(|(key, _)| key.clone())
            .collect()
    }

    /// The maintainer put up a warning on a side, or took it down.
    fn note_warned(&mut self, m: &str, up: bool) {
        let mut parts = m.split('\u{0}').skip(3);
        let (Some(symbol), Some(side)) = (parts.next(), parts.next()) else {
            return;
        };
        if !lists_its_own_sends(&self.port.store(), symbol) {
            return;
        }
        let stop = if side == "short" {
            engine::OrderSide::Buy
        } else {
            engine::OrderSide::Sell
        };
        let key = side_key(symbol, stop);
        if up {
            self.warned_sides.insert(key, (symbol.to_owned(), stop));
        } else {
            self.warned_sides.remove(&key);
        }
    }

    /// Where reduce-only is not enforced a trader hears what the maintainer warns of: stops past the position's
    /// size, a part with none, a leftover stop, a failed move. Once a side, as `auto_stop_failed`.
    fn tell_warned(&mut self, state: &AutoStopState) {
        if self.warned_sides.is_empty() || self.writer != Writer::Resident {
            return;
        }
        let held = self.held_apart();
        let (waiting, told) = std::mem::take(&mut self.warned_sides)
            .into_iter()
            .partition(|(key, _)| held.contains(key));
        self.warned_sides = waiting;
        let told: BTreeMap<_, _> = told;
        for (symbol, side) in told.into_values() {
            self.auto_stop_failed(state, &symbol, side, f64::NAN, UNCONFIRMED);
        }
    }

    /// Asks for the order list where only one asked for from now on shows what a write left.
    fn ask_orders<'a>(&self, sides: impl Iterator<Item = &'a String>) {
        let store = self.port.store();
        let symbols: BTreeSet<String> = sides
            .filter_map(|key| key.split_once('\0'))
            .map(|(symbol, _)| symbol.to_owned())
            .filter(|symbol| lists_its_own_sends(&store, symbol))
            .collect();
        drop(store);
        if symbols.is_empty() {
            return;
        }
        // answered at once; the list itself arrives as an orders read
        drop(self.port.command(Command::Venue {
            command: self.port.next_command_id(),
            action: VenueAction::RefreshOrders {
                symbols: Some(symbols.into_iter().collect()),
            },
        }));
    }

    /// A failed side holding its maintained stop again is armed again, whoever placed it (a page
    /// that took the account over, a successor's confirmed stop): an authoritative orders read (not
    /// stale) shows a working loss stop of that side the policy owns. An unproven read arms nothing,
    /// and a handover that fixed nothing leaves the side alerted.
    fn rearm_protected_sides(&mut self, state: &AutoStopState) {
        if self.failed.is_empty() {
            return;
        }
        {
            let store = self.port.store();
            if !OrderCoverage::Current.covers(&store) {
                return;
            }
        }
        let alerted: Vec<_> = {
            let store = self.port.store();
            let read = |key: &&(String, bool)| !store.orders_stale_for(&key.0);
            self.failed.keys().filter(read).cloned().collect()
        };
        for key in alerted {
            let side = if key.1 {
                PositionSide::Long
            } else {
                PositionSide::Short
            };
            let working = self.owned_working_stops(state, &key.0, side);
            if working.iter().any(|id| !self.failed[&key].contains(id)) {
                self.failed.remove(&key);
            }
        }
    }

    /// The ids of the working loss stops of `symbol`'s `side` the policy owns, in the store now.
    fn owned_working_stops(
        &self,
        state: &AutoStopState,
        symbol: &str,
        side: PositionSide,
    ) -> BTreeSet<String> {
        let store = self.port.store();
        let orders: Vec<Rc<Order>> = store.orders.iter().map(|o| Rc::new(order_of(o))).collect();
        let now = executor::now_ms();
        store
            .orders
            .iter()
            .zip(&orders)
            .filter(|(row, order)| {
                row.status == engine::OrderStatus::Open
                    && is_loss_stop_for(order, symbol, side)
                    && state.owns_auto_stop(order, &orders, &self.account, now)
            })
            .map(|(row, _)| row.id.clone())
            .collect()
    }

    /// A failed side an authoritative read shows flat is armed again: its next position is a new
    /// one. A read still loading, or incomplete without its row, proves nothing (`proven_flat`).
    fn rearm_flat_sides(&mut self) {
        if self.failed.is_empty() {
            return;
        }
        let store = self.port.store();
        let coverage = self.coverage;
        self.failed.retain(|(symbol, long), _| {
            let side = if *long {
                PositionSide::Long
            } else {
                PositionSide::Short
            };
            !proven_flat(&store, symbol, side, coverage)
        });
    }

    /// A side that holds its stop again, went flat or left Auto SL no longer ends the cover.
    fn settle_unplaced(&mut self) {
        let (failed, policy, account) = (&self.failed, &self.policy, &self.account);
        self.unplaced.retain(|side, _| {
            let guards = if side.1 {
                PositionSide::Long
            } else {
                PositionSide::Short
            };
            failed.contains_key(side)
                && policy.as_ref().is_some_and(|policy| {
                    !policy.state.is_auto_stop_excluded(account, &side.0, guards)
                })
        });
    }

    /// A client that maintains Auto SL was held since the last read: it may have written, even
    /// if it left before the resident saw it live.
    fn note_maintainers(&mut self) {
        let holds = (self.held_live)().maintaining_holds;
        if self.maintaining_seen.is_some_and(|seen| holds > seen) {
            self.maintainer.forget_orders_reads();
            self.client_may_write = true;
        }
        self.maintaining_seen = Some(holds);
    }

    /// #4464 review J2: a write refused because a maintaining client was held after the settle
    /// check read the count (it joined, queued its own stop and left in between) settles again
    /// before the resident writes, and a recheck wakes it then.
    fn settle_again_if_maintained(&mut self) {
        self.note_maintainers();
        if std::mem::take(&mut self.client_may_write) {
            self.settle_until = executor::now_ms() + TAKEOVER_SETTLE.as_millis() as f64;
            self.rechecks
                .insert(TAKEOVER_RECHECK.to_owned(), self.settle_until);
        }
    }

    /// A joiner or stop taken while the write waited is told now, after the write's hold is
    /// recorded and published, so the record naming the resident's stop reaches a page before
    /// `client` does (a page reads it only once TEAL-918 lands).
    /// A client that maintained and came and went during the write starts the settle.
    fn after_write(&mut self, state: &AutoStopState) {
        self.note_maintainers();
        self.keep_confirmed(state);
        self.publish_holds();
        let writer = self.writer_now();
        if writer == Writer::Resident && std::mem::take(&mut self.client_may_write) {
            self.settle_until = executor::now_ms() + TAKEOVER_SETTLE.as_millis() as f64;
        }
        if writer != self.writer {
            self.advertise(writer);
        }
    }
}

#[cfg(test)]
#[path = "resident_auto_stop_tests.rs"]
pub(crate) mod tests;
