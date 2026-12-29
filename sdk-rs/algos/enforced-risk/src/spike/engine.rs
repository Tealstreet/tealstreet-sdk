//! `SpikeEngine`, the step machine every host drives (`docs/plans/SPIKE_TRIGGERS_v1.md` §4-§7):
//! it watches last prices, decides when a rule fires, claims the firing, plans its actions one at
//! a time against the account the host hands it, and reports every outcome. It sends nothing
//! itself and reads no clock: `now` is the host's monotonic milliseconds.

use std::collections::{BTreeMap, BTreeSet};

use safe_cex_num::sizing::convert_from_native_size_to_base;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::messages;
use super::plan::{AccountView, PlanSkip, PlannedExecution, SpikeAction, plan, recheck};
use super::rules::{
    CloseSide, Direction, Repeat, RuleProblem, RuleRefusal, Side, SpikeActionSpec, SpikeRule,
    Threshold, parse_rules,
};
use super::window::{Moves, PriceWindow};
use crate::currency::native_position_size;
use crate::host::messages::RuntimeMessage;
use crate::types::{Market, OrderSide, PositionMode, PositionSide};

/// How long a new holder waits after a takeover before it may fire (the maintainer's settle). A
/// crossing in that time is kept and fires at its end if the move still stands.
pub const TAKEOVER_SETTLE_MS: f64 = 2_000.0;
/// How long a firing waits for its claim to land before it gives up and sends nothing.
pub const CLAIM_TIMEOUT_MS: f64 = 5_000.0;
/// How long a `close` waits for the position to show the previous order before the firing stops.
pub const POSITION_WAIT_MS: f64 = 5_000.0;
/// How long a sent order or a cancel waits for the host's answer before it counts as unknown.
pub const ORDER_ANSWER_MS: f64 = 30_000.0;
/// How long a crossing, or a running firing, waits for stale critical settings to be read again
/// before it gives up (the page's `PROGRAM_WRITE_SETTINGS_WAIT_MS`).
pub const SETTINGS_WAIT_MS: f64 = 3_000.0;
/// How long a watched symbol may go without its first ticker row before the holder reports it.
pub const FIRST_PRICE_WAIT_MS: f64 = 30_000.0;

/// This host's place in the account automation election (§4).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Standing {
    Holder,
    Standby,
    Pending,
    Fallback,
    /// No lease installed, or the account has no key: every host would act, so none does.
    Off,
}

/// A claimed firing, as `GET /api/spike-triggers/firings` returns a `spike_trigger_firings` row.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct StoredFiring {
    pub id: String,
    pub armed_at: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fired_at: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
}

/// The firings read for the rules: per rule id, newest first.
pub type Firings = BTreeMap<String, Vec<StoredFiring>>;

/// What crossed: the move, the window extreme it moved from and the price of the crossing sample.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Crossing {
    pub direction: Direction,
    /// Quote units, or percent for a percent rule.
    pub moved: f64,
    pub from_price: f64,
    /// The measured price: the last of the sample that crossed.
    pub price: f64,
}

/// A firing claim for the host to write (with its wall-clock `firedAt`) before any order.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Firing {
    pub id: String,
    pub rule_id: String,
    pub armed_at: f64,
    /// The rule's `updatedAt` as this host read it: the claim refuses a rule edited since.
    pub rule_updated_at: f64,
    pub host: String,
    pub repeat: Repeat,
    pub crossing: Crossing,
    /// The critical settings revision this host planned on: the claim refuses a newer one (§2).
    pub critical_revision: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum RecordResult {
    Landed,
    /// The rule already has a firing on record: this arming's, or one still cooling down. It may
    /// have sent nothing.
    ClaimedElsewhere,
    /// The stored rule is no longer armed, or was edited since this host read it.
    RuleChanged,
    /// The critical settings moved since the revision this host planned on (a lock elsewhere):
    /// nothing is spent; the host reads them again and the crossing is claimed once more.
    SettingsMoved,
    /// Known not to be recorded. A lost or unclear answer is not this: leave it to the timeout.
    Failed,
}

/// How a requested order ended, as the host's write path reports it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase", deny_unknown_fields)]
pub enum ActionResult {
    /// Accepted by the venue: a market order placed, a limit resting. `sent` is the size the host's
    /// gate let through, in the order's native unit.
    /// For a market order, `filled` is the size its own fills prove; it is never assumed, so a
    /// market order answered without it is unknown (§5.1).
    #[serde(rename_all = "camelCase")]
    Placed {
        order_ids: Vec<String>,
        sent: f64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        filled: Option<f64>,
    },
    /// A chase started; `job` names it for a later stop.
    #[serde(rename_all = "camelCase")]
    ChaseStarted {
        #[serde(default)]
        sent: Option<f64>,
        job: String,
    },
    /// A resting limit or a chase finished (filled fully, or ended), with how much filled.
    #[serde(rename_all = "camelCase")]
    Ended {
        filled: f64,
        #[serde(default)]
        reason: Option<String>,
        /// What filled while the limit was being cancelled and is left with no stop, in native
        /// units: its attached stop went with the order and a separate one was refused.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        unprotected: Option<f64>,
    },
    /// A partly filled limit the host did not cancel: the venue would drop its attached stop (live
    /// only once it fills whole on Hyperliquid) and a separate one was not confirmed.
    #[serde(rename_all = "camelCase")]
    Kept {
        filled: f64,
        #[serde(default)]
        reason: Option<String>,
    },
    /// Definitely not sent: a gate, venue or lock refusal.
    #[serde(rename_all = "camelCase")]
    Refused { reason: String },
    /// May have taken effect, not confirmed.
    #[serde(rename_all = "camelCase")]
    Unknown {
        #[serde(default)]
        reason: Option<String>,
    },
}

/// A firing still under way, as the host stores it: should the page close now, the next one says
/// what was left undone.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Unfinished {
    pub firing_id: String,
    /// False while its claim is out: it fired only if the server has the firing.
    pub claimed: bool,
    /// Which steps went and which did not, or after a stop the orders not confirmed; `None` when
    /// nothing is left to tell.
    pub message: Option<RuntimeMessage>,
    /// Limits open or being cancelled, and those answered `kept`.
    pub resting: Vec<RestingLimit>,
}

/// A limit that outlives the page.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RestingLimit {
    pub order_ids: Vec<String>,
    pub order: RuntimeMessage,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(tag = "step", rename_all = "camelCase")]
pub enum Step {
    /// Claim this firing; answer with `record_result`. Nothing is sent before it lands.
    Record(Firing),
    /// Send through the host's gated write path; `account` is the rule's label, whose risk policy
    /// and Auto SL setting admit the order (§6).
    #[serde(rename_all = "camelCase")]
    Send {
        id: u64,
        rule_id: String,
        firing_id: String,
        account: String,
        action: SpikeAction,
    },
    /// A resting limit's time is up, or its firing stopped: cancel one target, then answer `Ended`
    /// with its proven fill. Never "everything in the firing".
    #[serde(rename_all = "camelCase")]
    Cancel {
        id: u64,
        rule_id: String,
        firing_id: String,
        target: CancelTarget,
    },
    Event(SpikeEvent),
}

/// What one `Step::Cancel` stops (§5.1).
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum CancelTarget {
    /// A placement, by the client ids its lots were authorized with (phase 3) and the venue ids
    /// known so far.
    #[serde(rename_all = "camelCase")]
    Placement {
        action: u64,
        client_order_ids: Vec<String>,
        order_ids: Vec<String>,
    },
    /// A running chase job: stop it and cancel its working child.
    #[serde(rename_all = "camelCase")]
    Chase { action: u64, job: String },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum SpikeEventKind {
    Fired,
    Placed,
    SizedDown,
    Resting,
    Filled,
    Partial,
    Expired,
    /// A limit left open past its time: no stop for its filled part could be confirmed.
    Kept,
    /// A filled part has no stop.
    Unprotected,
    Chasing,
    ChaseEnded,
    Refused,
    Unknown,
    Skipped,
    Stopped,
    /// Prices were lost mid-firing: what was sent and what was not.
    PartlySent,
    Done,
    NotFired,
    RecordFailed,
    RuleRefused,
    /// A watched symbol's ticker went silent on the holder: its rules cannot fire.
    PricesStalled,
}

/// Why a crossing did not fire here. Telemetry; the host decides what reaches the feed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum NotFiredReason {
    Standby,
    Pending,
    Fallback,
    NoElection,
    Settling,
    StaleSettings,
    CoolingDown,
    Busy,
    ClaimedElsewhere,
    RuleChanged,
    /// A claim said the stored rule changed, and no newer copy has been read yet.
    AwaitingRule,
    /// Live prices were interrupted after the crossing, before it could act.
    PricesLost,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SpikeEvent {
    pub kind: SpikeEventKind,
    /// Whether the activity feed shows it; every event is telemetry (§7).
    pub feed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rule_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub firing_id: Option<String>,
    /// The action's index in the rule.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub action: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub order: Option<SpikeAction>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub crossing: Option<Crossing>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub not_fired: Option<NotFiredReason>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub skip: Option<PlanSkip>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stop: Option<StopReason>,
    pub message: RuntimeMessage,
}

impl SpikeEvent {
    fn new(kind: SpikeEventKind, message: RuntimeMessage) -> Self {
        Self {
            kind,
            feed: true,
            rule_id: None,
            firing_id: None,
            action: None,
            order: None,
            crossing: None,
            not_fired: None,
            skip: None,
            stop: None,
            message,
        }
    }
}

/// What a sent order is waiting for.
#[derive(Clone, Debug, PartialEq)]
enum Pending {
    /// A market, limit or chase send awaiting its placement outcome.
    Placement,
    /// A limit resting until `expires_at`.
    Resting {
        order_ids: Vec<String>,
        sent: f64,
        expires_at: f64,
        rest_ms: f64,
    },
    /// A resting limit whose cancel was asked for.
    Cancelling {
        order_ids: Vec<String>,
        sent: f64,
        rest_ms: f64,
    },
    /// A running chase.
    Chasing,
    /// A chase asked to stop (its rule was disarmed or removed), until it reports how much filled.
    StoppingChase,
}

/// Orders go out in the venue's native size; the trader wrote the rule, and reads its lines, in coins.
#[derive(Clone, Debug)]
struct Coins {
    market: Market,
    /// The price the order was sized at, which values an inverse contract.
    measured: f64,
}

impl Coins {
    fn of(&self, native: f64) -> f64 {
        convert_from_native_size_to_base(native, &self.market, self.measured)
    }
}

#[derive(Clone, Debug)]
struct Order {
    id: u64,
    rule_id: String,
    firing_id: String,
    action_index: usize,
    action: SpikeAction,
    coins: Coins,
    pending: Pending,
    /// When the host must have answered a send or a cancel; past it the order is unknown.
    answer_by: Option<f64>,
    /// The chase job the host named when the chase started.
    job: Option<String>,
}

impl Order {
    fn summary(&self) -> RuntimeMessage {
        messages::order_summary(&self.action, self.coins.of(self.action.size()))
    }
}

#[derive(Clone, Debug)]
enum FiringStage {
    /// The claim is out; nothing may be sent before it lands.
    Claiming {
        deadline: f64,
    },
    Running,
}

#[derive(Clone, Debug)]
struct ActiveFiring {
    firing: Firing,
    /// The rule's last firing before this one, restored when this claim sends nothing.
    previous_fired_at: Option<f64>,
    /// The lease or live prices were lost while the claim was out: if it lands, the firing stops
    /// there. A lost lease outranks lost prices, since another host then reports.
    lost: Option<StopReason>,
    /// This claim repeats one the server answered `settingsMoved`: a second move ends it.
    after_move: bool,
    stage: FiringStage,
    /// The next action to plan.
    next_action: usize,
    /// Planned orders of the current action not yet sent (a close's other legs).
    queued: Vec<SpikeAction>,
    orders: Vec<Order>,
    /// Actions with at least one order placed (or started).
    placed: BTreeSet<usize>,
    /// No more actions are planned: an unknown outcome, a disarm, a lost lease or a timeout.
    stopped: bool,
    /// The market order awaiting its placement answer, with the legs it starts from.
    in_flight: Option<InFlight>,
    /// What every accepted market order so far should leave, until the view shows it: a
    /// following `close` is sized only after that.
    expected: Option<Expected>,
    /// Native size this firing's openings proved filled, less what its later orders reduce, per
    /// leg (`leg_index`).
    opened: [f64; 2],
    /// Prices were lost with openings still to send: those are withheld, the reducing steps go.
    interrupted: Option<Interrupted>,
    /// Settings went stale mid-firing: the next order waits for them until this time.
    settings_wait_until: Option<f64>,
}

/// A firing that lost its prices partway. The steps are kept as messages, since an edit can
/// replace the rule before the notice goes out.
#[derive(Clone, Debug)]
struct Interrupted {
    symbol: String,
    steps: Vec<RuntimeMessage>,
    /// Whether an opening was withheld, per leg: a later reduce-only of that leg is sized to what
    /// the firing's openings really filled.
    withheld: [bool; 2],
    /// Steps not sent at all because of it, which only the notice will say.
    unsent: BTreeSet<usize>,
    /// Steps sent for less than the rule asked.
    trimmed: BTreeSet<usize>,
    unconfirmed: BTreeSet<usize>,
    reported: bool,
}

/// `opened` and `withheld` hold the long leg first.
fn leg_index(leg: PositionSide) -> usize {
    match leg {
        PositionSide::Long => 0,
        PositionSide::Short => 1,
    }
}

/// The leg an order opens, or the one it reduces.
fn leg_of(action: &SpikeAction) -> usize {
    leg_index(match action {
        SpikeAction::Close { position_side, .. } => *position_side,
        SpikeAction::Open { side, .. } => match side {
            OrderSide::Buy => PositionSide::Long,
            OrderSide::Sell => PositionSide::Short,
        },
        SpikeAction::ReduceOnly { side, .. } => match side {
            OrderSide::Sell => PositionSide::Long,
            OrderSide::Buy => PositionSide::Short,
        },
    })
}

#[derive(Clone, Copy, Debug)]
struct InFlight {
    order: u64,
    /// `None` while a size was unknown.
    before: Option<Legs>,
}

#[derive(Clone, Copy, Debug)]
struct Expected {
    /// `None` while a size was unknown: never shown, so a close waits out the deadline.
    legs: Option<Legs>,
    deadline: f64,
}

/// A symbol's position legs in native size: long and short, absent legs as zero.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Legs {
    long: f64,
    short: f64,
    hedged: bool,
}

/// The symbol's legs as the view shows them, or `None` while any size is unknown.
fn legs_of(view: &AccountView, symbol: &str) -> Option<Legs> {
    let market = view.market(symbol)?;
    let mut legs = Legs {
        long: 0.0,
        short: 0.0,
        hedged: view.hedged,
    };
    for position in view.positions.iter().filter(|p| p.symbol == symbol) {
        let size = native_position_size(position, market)?;
        legs.hedged |= position.position_mode == Some(PositionMode::Hedged);
        match position.side {
            PositionSide::Long => legs.long += size,
            PositionSide::Short => legs.short += size,
        }
    }
    Some(legs)
}

/// The legs `sent` of `action` leaves once it fills: a hedged account moves one leg; a one-way
/// account moves its net, and a reducing order never crosses zero.
fn expected_after(before: Legs, action: &SpikeAction, sent: f64) -> Legs {
    let (side, reducing, leg) = match action {
        SpikeAction::Close {
            side,
            position_side,
            ..
        } => (*side, true, Some(*position_side)),
        SpikeAction::ReduceOnly { side, .. } => (*side, true, None),
        SpikeAction::Open { side, .. } => (*side, false, None),
    };
    let mut after = before;
    if before.hedged {
        let leg = leg.unwrap_or(match (side, reducing) {
            (OrderSide::Sell, true) | (OrderSide::Buy, false) => PositionSide::Long,
            (OrderSide::Buy, true) | (OrderSide::Sell, false) => PositionSide::Short,
        });
        let delta = if reducing { -sent } else { sent };
        match leg {
            PositionSide::Long => after.long = (after.long + delta).max(0.0),
            PositionSide::Short => after.short = (after.short + delta).max(0.0),
        }
        return after;
    }
    let net = before.long - before.short;
    let delta = match side {
        OrderSide::Buy => sent,
        OrderSide::Sell => -sent,
    };
    let mut moved = net + delta;
    if reducing && (net == 0.0 || moved.signum() != net.signum()) {
        moved = 0.0;
    }
    after.long = moved.max(0.0);
    after.short = (-moved).max(0.0);
    after
}

/// The view shows the expected legs, to within half a lot.
fn legs_match(view: Option<Legs>, expected: Legs, lot: f64) -> bool {
    view.is_some_and(|legs| {
        (legs.long - expected.long).abs() <= lot / 2.0
            && (legs.short - expected.short).abs() <= lot / 2.0
    })
}

/// Mark the firing stopped (no more actions) and report it once.
fn stop(rule: &SpikeRule, firing: &mut ActiveFiring, reason: StopReason, steps: &mut Vec<Step>) {
    if firing.stopped {
        return;
    }
    firing.stopped = true;
    firing.queued.clear();
    firing.expected = None;
    firing.settings_wait_until = None;
    let mut event = SpikeEvent::new(
        SpikeEventKind::Stopped,
        messages::stopped(firing.placed.len(), rule.actions.len(), reason),
    );
    event.rule_id = Some(rule.id.clone());
    event.firing_id = Some(firing.firing.id.clone());
    event.stop = Some(reason);
    steps.push(Step::Event(event));
}

/// A stopped firing's running orders: a resting limit is cancelled and a chase asked to stop, each
/// then answered with its proven fill.
fn cancel_running(firing: &mut ActiveFiring, now: f64, steps: &mut Vec<Step>) {
    for order in &mut firing.orders {
        cancel_order(order, now, steps);
    }
}

fn cancel_order(order: &mut Order, now: f64, steps: &mut Vec<Step>) {
    match &order.pending {
        Pending::Resting {
            order_ids,
            sent,
            rest_ms,
            ..
        } => {
            steps.push(Step::Cancel {
                id: order.id,
                rule_id: order.rule_id.clone(),
                firing_id: order.firing_id.clone(),
                target: CancelTarget::Placement {
                    action: order.id,
                    client_order_ids: Vec::new(),
                    order_ids: order_ids.clone(),
                },
            });
            order.pending = Pending::Cancelling {
                order_ids: order_ids.clone(),
                sent: *sent,
                rest_ms: *rest_ms,
            };
            order.answer_by = Some(now + ORDER_ANSWER_MS);
        }
        Pending::Chasing => {
            steps.push(Step::Cancel {
                id: order.id,
                rule_id: order.rule_id.clone(),
                firing_id: order.firing_id.clone(),
                target: CancelTarget::Chase {
                    action: order.id,
                    job: order.job.clone().unwrap_or_default(),
                },
            });
            order.pending = Pending::StoppingChase;
            order.answer_by = Some(now + ORDER_ANSWER_MS);
        }
        _ => {}
    }
}

impl ActiveFiring {
    fn awaiting_placement(&self) -> bool {
        self.orders
            .iter()
            .any(|order| order.pending == Pending::Placement)
    }

    /// Whether a `close` is still to be planned: a queued leg, or a later action.
    fn close_remains(&self, rule: &SpikeRule) -> bool {
        self.queued
            .iter()
            .any(|action| matches!(action, SpikeAction::Close { .. }))
            || rule.actions[self.next_action.min(rule.actions.len())..]
                .iter()
                .any(|spec| matches!(spec, SpikeActionSpec::Close { .. }))
    }
}

/// A crossing waiting for a settings read, until `until`.
#[derive(Clone, Copy, Debug)]
struct Held {
    crossing: Crossing,
    until: f64,
    /// Kept from a takeover's settle before: judged again on the prices when the read lands.
    from_settle: bool,
}

#[derive(Clone, Debug)]
struct RuleState {
    rule: SpikeRule,
    /// The crossing state as of the last observation: a rule fires only on the edge into it.
    crossed: bool,
    /// The engine time of this host's last firing of the rule.
    last_fired_at: Option<f64>,
    /// A `once` rule whose arming already fired, here or elsewhere.
    spent: bool,
    /// A claim said the stored rule changed: this copy fires nothing until a new one is read.
    stale: bool,
    /// A crossing refused only because settings were stale, waiting for them until `until`.
    held: Option<Held>,
    /// A crossing seen while the takeover settles, judged again when that ends.
    settling: Option<Crossing>,
    /// The held crossing comes from a `settingsMoved` claim: its next claim is the last.
    held_after_move: bool,
    /// A crossing refused for no election or the lease's fallback already reached the feed since
    /// the standing last changed.
    standing_reported: bool,
    firing: Option<ActiveFiring>,
}

/// A price window's stall reporting, beside the window itself.
#[derive(Clone, Copy, Debug)]
struct Watch {
    /// When the window was created, for the first-price wait.
    since: f64,
    /// The stall was reported; cleared when a row arrives.
    reported: bool,
}

pub use super::messages::StopReason;

type WindowKey = (String, u64);

fn window_key(rule: &SpikeRule) -> WindowKey {
    (rule.symbol.clone(), rule.trigger.window_ms as u64)
}

/// Whether the rule's move crosses its threshold, and in which direction.
fn crossing_of(rule: &SpikeRule, moves: &Moves) -> Option<Crossing> {
    let (up, down, value) = match rule.trigger.threshold {
        Threshold::Absolute { value } => (moves.up, moves.down, value),
        Threshold::Percent { value } => (moves.up_percent, moves.down_percent, value),
    };
    // subtracting two prices is off by an ulp of the larger one (3.3 - 3 is under 0.3): a few of
    // those are forgiven, in the threshold's unit, which is far below any tick
    let ulps = |price: f64, base: f64| {
        let error = 4.0 * f64::EPSILON * price;
        match rule.trigger.threshold {
            Threshold::Absolute { .. } => error,
            Threshold::Percent { .. } => error / base * 100.0,
        }
    };
    let up_crosses =
        up + ulps(moves.last, moves.min) >= value && rule.trigger.direction != Direction::Down;
    let down_crosses =
        down + ulps(moves.max, moves.max) >= value && rule.trigger.direction != Direction::Up;
    let up_crossing = Crossing {
        direction: Direction::Up,
        moved: up,
        from_price: moves.min,
        price: moves.last,
    };
    let down_crossing = Crossing {
        direction: Direction::Down,
        moved: down,
        from_price: moves.max,
        price: moves.last,
    };
    match (up_crosses, down_crosses) {
        (true, true) if down > up => Some(down_crossing),
        (true, _) => Some(up_crossing),
        (false, true) => Some(down_crossing),
        (false, false) => None,
    }
}

pub struct SpikeEngine {
    host: String,
    account: String,
    account_key: Option<String>,
    rules: Vec<RuleState>,
    windows: BTreeMap<WindowKey, PriceWindow>,
    watches: BTreeMap<WindowKey, Watch>,
    standing: Standing,
    settle_until: f64,
    settings_current: bool,
    /// The critical settings revision the host last reported.
    revision: u64,
    /// A claim was answered `settingsMoved` at this revision: settings stay stale until the host
    /// reports a newer one, whatever its freshness clock says.
    moved_at_revision: Option<u64>,
    next_id: u64,
    firing_seq: u64,
    /// Refusals the last configure reported, so a re-read does not repeat them.
    reported: BTreeSet<(Option<String>, String)>,
    /// Limits answered `kept`, by firing: open on the venue, maybe long after their firing ended.
    kept: Vec<(String, RestingLimit)>,
}

impl SpikeEngine {
    /// `host` names this host instance in the firings it claims, and must be unique per instance
    /// (a fresh id per page load, process or resident). `account` is this host's label for the
    /// account and `account_key` its venue account's lease key: a rule runs here when its
    /// `accountKey` is this key, under whatever label. Without a key no rule runs (no lease could
    /// elect this host either).
    pub fn new(host: &str, account: &str, account_key: Option<&str>) -> Self {
        Self {
            host: host.to_owned(),
            account: account.to_owned(),
            account_key: account_key.map(str::to_owned),
            rules: Vec::new(),
            windows: BTreeMap::new(),
            watches: BTreeMap::new(),
            standing: Standing::Pending,
            settle_until: f64::NEG_INFINITY,
            settings_current: false,
            revision: 0,
            moved_at_revision: None,
            next_id: 1,
            firing_seq: 0,
            reported: BTreeSet::new(),
            kept: Vec::new(),
        }
    }

    fn runs(&self, rule: &SpikeRule) -> bool {
        self.account_key.as_deref() == Some(rule.account_key.as_str())
    }

    /// Whether a refused rule's raw value is this engine's to report: its key when readable, else
    /// its label.
    fn reports(&self, value: &Value) -> bool {
        match value.get("accountKey").and_then(Value::as_str) {
            Some(key) => self.account_key.as_deref() == Some(key),
            None => value.get("account").and_then(Value::as_str) == Some(self.account.as_str()),
        }
    }

    /// Whether this host's critical settings are current (TEAL-647), and the revision it holds.
    /// Becoming current fires a crossing held for it and resumes a firing that was waiting.
    pub fn set_settings_current(
        &mut self,
        current: bool,
        revision: u64,
        view: &AccountView,
        now: f64,
    ) -> Vec<Step> {
        let mut steps = Vec::new();
        self.expire(now, &mut steps);
        self.revision = revision;
        let current = match self.moved_at_revision {
            // the re-read has not landed yet: a fresh clock does not make it current
            Some(moved) if revision <= moved => false,
            _ => {
                self.moved_at_revision = None;
                current
            }
        };
        self.settings_current = current;
        if !current {
            self.advance_all(view, now, &mut steps);
            return steps;
        }
        for index in 0..self.rules.len() {
            if self.rules[index].spent {
                // fired meanwhile, here or elsewhere
                drop_held(
                    &mut self.rules[index],
                    NotFiredReason::ClaimedElsewhere,
                    &mut steps,
                );
            } else if let Some(held) = self.rules[index].held.take() {
                if held.from_settle {
                    // `advance` judges it again
                    self.rules[index].settling = Some(held.crossing);
                } else {
                    self.on_crossing(index, held.crossing, now, &mut steps);
                }
            }
            self.advance(index, view, now, &mut steps);
        }
        steps
    }

    /// The election standing (§4). Losing `holder` stops every running firing at once: nothing
    /// more is sent, and this host's resting limits are cancelled and its chases stopped, the
    /// only writes it makes after losing the account.
    pub fn set_standing(&mut self, standing: Standing, takeover: bool, now: f64) -> Vec<Step> {
        let mut steps = Vec::new();
        self.expire(now, &mut steps);
        if standing == Standing::Holder && takeover {
            self.settle_until = now + TAKEOVER_SETTLE_MS;
        }
        if standing != self.standing {
            for state in &mut self.rules {
                state.standing_reported = false;
            }
        }
        self.standing = standing;
        if standing == Standing::Holder {
            // a stall already due when the lease arrived is this holder's to report
            self.report_stalls(now, &mut steps);
        }
        if standing != Standing::Holder {
            let reason = match standing {
                Standing::Fallback => NotFiredReason::Fallback,
                Standing::Off => NotFiredReason::NoElection,
                Standing::Pending => NotFiredReason::Pending,
                _ => NotFiredReason::Standby,
            };
            for state in &mut self.rules {
                drop_held(state, reason, &mut steps);
                match state.firing.as_mut() {
                    // a claim already out is kept: if it lands, the firing stops there and says so
                    Some(firing) if matches!(firing.stage, FiringStage::Claiming { .. }) => {
                        firing.lost = Some(StopReason::LostLease);
                    }
                    Some(_) => Self::stop_firing(state, StopReason::LostLease, now, &mut steps),
                    None => {}
                }
            }
        }
        steps
    }

    /// The stored rules (each parsed on its own) and the firings read for them. A rule that changed starts
    /// over; one disarmed or removed mid-firing sends nothing more and cancels its resting limits.
    pub fn configure(
        &mut self,
        rules: &[Value],
        firings: &Firings,
        view: &AccountView,
        now: f64,
    ) -> Vec<Step> {
        let mut steps = Vec::new();
        self.expire(now, &mut steps);
        let watched_before = self.watched_keys();
        let mut next: Vec<RuleState> = Vec::new();
        let mut reported = BTreeSet::new();
        for (value, parsed) in rules.iter().zip(parse_rules(rules)) {
            let rule = match parsed {
                Ok(rule) if self.runs(&rule) => rule,
                Ok(rule) => {
                    // written under this label for a venue account whose key has since changed
                    if rule.account == self.account && self.account_key.is_some() {
                        self.report_refusal(
                            &RuleRefusal {
                                rule_id: Some(rule.id.clone()),
                                problem: RuleProblem::KeyChanged,
                            },
                            &mut reported,
                            &mut steps,
                        );
                    }
                    continue;
                }
                Err(refusal) => {
                    if self.reports(value) {
                        self.report_refusal(&refusal, &mut reported, &mut steps);
                    }
                    continue;
                }
            };
            if view
                .market(&rule.symbol)
                .is_some_and(|market| market.is_spot == Some(true))
            {
                self.report_refusal(
                    &RuleRefusal {
                        rule_id: Some(rule.id.clone()),
                        problem: RuleProblem::SpotMarket,
                    },
                    &mut reported,
                    &mut steps,
                );
                continue;
            }
            if !view.markets.is_empty() && view.market(&rule.symbol).is_none() {
                self.report_refusal(
                    &RuleRefusal {
                        rule_id: Some(rule.id.clone()),
                        problem: RuleProblem::UnknownSymbol,
                    },
                    &mut reported,
                    &mut steps,
                );
                continue;
            }
            let spent = matches!(rule.repeat, Repeat::Once {})
                && rule.armed_at.is_some_and(|armed_at| {
                    firings
                        .get(&rule.id)
                        .is_some_and(|list| list.iter().any(|f| f.armed_at == armed_at))
                });
            let previous = self
                .rules
                .iter()
                .position(|state| state.rule.id == rule.id)
                .map(|index| self.rules.swap_remove(index));
            let state = match previous {
                Some(mut state) if state.rule == rule || same_run(&state.rule, &rule) => {
                    state.spent = state.spent || spent;
                    // a newer copy than the one a claim was refused for
                    if rule.updated_at > state.rule.updated_at {
                        state.stale = false;
                    }
                    state.rule = rule;
                    state
                }
                Some(mut state) => {
                    // edited: a running firing stops, and the new rule must see a fresh edge
                    let reason = if rule.armed {
                        StopReason::RuleChanged
                    } else {
                        StopReason::RuleDisarmed
                    };
                    Self::stop_firing(&mut state, reason, now, &mut steps);
                    // a firing landed here for the same arming stays spent, whatever the list says
                    let spent = spent || (state.spent && state.rule.armed_at == rule.armed_at);
                    drop_held(&mut state, NotFiredReason::RuleChanged, &mut steps);
                    RuleState {
                        crossed: true,
                        last_fired_at: state.last_fired_at,
                        spent,
                        stale: false,
                        held: None,
                        settling: None,
                        held_after_move: false,
                        standing_reported: false,
                        firing: state.firing.take(),
                        rule,
                    }
                }
                None => RuleState {
                    crossed: true,
                    last_fired_at: None,
                    spent,
                    stale: false,
                    held: None,
                    settling: None,
                    held_after_move: false,
                    standing_reported: false,
                    firing: None,
                    rule,
                },
            };
            next.push(state);
        }
        for mut removed in std::mem::take(&mut self.rules) {
            drop_held(&mut removed, NotFiredReason::RuleChanged, &mut steps);
            Self::stop_firing(&mut removed, StopReason::RuleRemoved, now, &mut steps);
            if removed.firing.is_some() {
                // keep it until its resting limits are cancelled, but disarmed
                removed.rule.armed = false;
                next.push(removed);
            }
        }
        for state in &mut next {
            if !state.rule.armed {
                drop_held(state, NotFiredReason::RuleChanged, &mut steps);
                Self::stop_firing(state, StopReason::RuleDisarmed, now, &mut steps);
            }
        }
        self.rules = next;
        // a new or edited rule takes the crossing state of the window as it stands, so arming
        // during a move needs that move to fall back before it can fire
        // a window nothing watched had no rows asked for: it starts over, with a fresh first-price wait
        for key in self.watched_keys().difference(&watched_before) {
            self.windows.remove(key);
        }
        for index in 0..self.rules.len() {
            let key = window_key(&self.rules[index].rule);
            if !self.windows.contains_key(&key) {
                self.windows.insert(
                    key.clone(),
                    PriceWindow::new(self.rules[index].rule.trigger.window_ms),
                );
                self.watches.insert(
                    key.clone(),
                    Watch {
                        since: now,
                        reported: false,
                    },
                );
            }
            if self.rules[index].crossed {
                let moves = self.windows.get(&key).and_then(PriceWindow::moves);
                self.rules[index].crossed = moves
                    .is_some_and(|moves| crossing_of(&self.rules[index].rule, &moves).is_some());
            }
        }
        let live: BTreeSet<WindowKey> = self
            .rules
            .iter()
            .filter(|state| state.rule.armed)
            .map(|state| window_key(&state.rule))
            .collect();
        self.windows.retain(|key, _| live.contains(key));
        self.watches.retain(|key, _| live.contains(key));
        self.reported = reported;
        self.advance_all(view, now, &mut steps);
        steps
    }

    fn watched_keys(&self) -> BTreeSet<WindowKey> {
        self.rules
            .iter()
            .filter(|state| state.rule.armed && !state.spent)
            .map(|state| window_key(&state.rule))
            .collect()
    }

    /// Report a refusal unless the last configure already did (a fixed and re-broken rule is
    /// reported again).
    fn report_refusal(
        &self,
        refusal: &RuleRefusal,
        reported: &mut BTreeSet<(Option<String>, String)>,
        steps: &mut Vec<Step>,
    ) {
        let key = (refusal.rule_id.clone(), format!("{:?}", refusal.problem));
        let known = self.reported.contains(&key);
        reported.insert(key);
        if known {
            return;
        }
        let mut event = SpikeEvent::new(
            SpikeEventKind::RuleRefused,
            messages::rule_refused(&refusal.problem),
        );
        event.rule_id = refusal.rule_id.clone();
        steps.push(Step::Event(event));
    }

    /// No more actions for the rule's firing; its resting limits are cancelled now.
    fn stop_firing(state: &mut RuleState, reason: StopReason, now: f64, steps: &mut Vec<Step>) {
        let RuleState { rule, firing, .. } = state;
        let Some(active) = firing.as_mut() else {
            return;
        };
        if let FiringStage::Claiming { .. } = active.stage {
            // nothing was sent; a claim that lands later is ignored
            let mut event = SpikeEvent::new(
                SpikeEventKind::NotFired,
                messages::not_fired(&rule.symbol, NotFiredReason::RuleChanged),
            );
            event.rule_id = Some(rule.id.clone());
            event.firing_id = Some(active.firing.id.clone());
            event.crossing = Some(active.firing.crossing);
            event.not_fired = Some(NotFiredReason::RuleChanged);
            steps.push(Step::Event(event));
            *firing = None;
            return;
        }
        stop(rule, active, reason, steps);
        cancel_running(active, now, steps);
        finish_if_done(state, steps);
    }

    /// A ticker row for `symbol` was delivered, with its last price (`None` when the row has none).
    pub fn observe(
        &mut self,
        symbol: &str,
        last: Option<f64>,
        view: &AccountView,
        now: f64,
    ) -> Vec<Step> {
        let mut steps = Vec::new();
        let mut changed: BTreeSet<WindowKey> = BTreeSet::new();
        // the window as it stands before this row's price, once aged samples are gone: a move
        // that aged out un-crosses the rule even if no call came between the rows
        let mut before: BTreeMap<WindowKey, Option<Moves>> = BTreeMap::new();
        let holder = self.standing == Standing::Holder;
        for (key, window) in self.windows.iter_mut().filter(|(key, _)| key.0 == symbol) {
            if let Some(watch) = self.watches.get_mut(key) {
                // a stall this row ends, unreported because no call came during it: telemetry
                // only, so the feed does not say "not running" just as prices return
                let first_wait_over = window.has_fed() || now >= watch.since + FIRST_PRICE_WAIT_MS;
                if holder
                    && !watch.reported
                    && window.stalled(now)
                    && first_wait_over
                    && let Some(state) = self.rules.iter().find(|state| {
                        state.rule.armed && !state.spent && window_key(&state.rule) == *key
                    })
                {
                    let mut event = SpikeEvent::new(
                        SpikeEventKind::PricesStalled,
                        messages::prices_stalled(&key.0),
                    );
                    event.feed = false;
                    event.rule_id = Some(state.rule.id.clone());
                    steps.push(Step::Event(event));
                }
                watch.reported = false;
            }
            window.feed(now);
            window.evict(now);
            before.insert(key.clone(), window.moves());
            if let Some(price) = last
                && window.sample(now, price)
            {
                changed.insert(key.clone());
            }
        }
        // after the row is recorded, so the row that ends a stall does not report it
        self.expire(now, &mut steps);
        for index in 0..self.rules.len() {
            if self.rules[index].rule.symbol != symbol || !self.rules[index].rule.armed {
                continue;
            }
            let key = window_key(&self.rules[index].rule);
            let Some(moves) = self.windows.get(&key).and_then(PriceWindow::moves) else {
                self.rules[index].crossed = false;
                continue;
            };
            let crossing = crossing_of(&self.rules[index].rule, &moves);
            let was_crossed =
                self.rules[index].crossed
                    && before.get(&key).copied().flatten().is_some_and(|moves| {
                        crossing_of(&self.rules[index].rule, &moves).is_some()
                    });
            self.rules[index].crossed = crossing.is_some();
            let Some(crossing) = crossing else { continue };
            if was_crossed || !changed.contains(&key) {
                continue;
            }
            self.on_crossing(index, crossing, now, &mut steps);
        }
        self.advance_all(view, now, &mut steps);
        steps
    }

    /// Trade provenance for `symbol` was lost (a reconnect, a fall back to the mid): its windows
    /// start over, and the next trade is a new baseline (§3). Nothing that crossed before it sends
    /// again: a held crossing is dropped and a claim still out stops if it lands. A firing already
    /// running opens nothing more, but its closes and reduce-only orders still go, since the
    /// position they reduce may be open. Orders already out are left to report how they end.
    pub fn reset_symbol(&mut self, symbol: &str, now: f64) -> Vec<Step> {
        let mut steps = Vec::new();
        self.expire(now, &mut steps);
        for (key, window) in self.windows.iter_mut().filter(|(key, _)| key.0 == symbol) {
            *window = PriceWindow::new(window.window_ms());
            if let Some(watch) = self.watches.get_mut(key) {
                *watch = Watch {
                    since: now,
                    reported: false,
                };
            }
        }
        for state in self
            .rules
            .iter_mut()
            .filter(|state| state.rule.symbol == symbol)
        {
            state.crossed = false;
            drop_held(state, NotFiredReason::PricesLost, &mut steps);
            let RuleState { rule, firing, .. } = &mut *state;
            let Some(active) = firing.as_mut() else {
                continue;
            };
            if matches!(active.stage, FiringStage::Claiming { .. }) {
                active.lost.get_or_insert(StopReason::PricesLost);
            } else if !active.stopped
                && active.interrupted.is_none()
                && (active
                    .queued
                    .iter()
                    .any(|action| matches!(action, SpikeAction::Open { .. }))
                    || rule.actions[active.next_action..]
                        .iter()
                        .any(|spec| matches!(spec, SpikeActionSpec::Open { .. })))
            {
                active.interrupted = Some(Interrupted {
                    symbol: rule.symbol.clone(),
                    steps: rule.actions.iter().map(messages::step).collect(),
                    withheld: [false; 2],
                    unsent: BTreeSet::new(),
                    trimmed: BTreeSet::new(),
                    unconfirmed: BTreeSet::new(),
                    reported: false,
                });
            }
        }
        steps
    }

    fn eligibility(&self, state: &RuleState, now: f64) -> Result<(), NotFiredReason> {
        match self.standing {
            Standing::Holder => {}
            Standing::Standby => return Err(NotFiredReason::Standby),
            Standing::Pending => return Err(NotFiredReason::Pending),
            Standing::Fallback => return Err(NotFiredReason::Fallback),
            Standing::Off => return Err(NotFiredReason::NoElection),
        }
        if now < self.settle_until {
            // only a rule free to fire keeps its crossing: a firing still out refuses it, as at any time
            return Err(if state.firing.is_some() {
                NotFiredReason::Busy
            } else {
                NotFiredReason::Settling
            });
        }
        if !self.settings_current {
            return Err(NotFiredReason::StaleSettings);
        }
        if state.firing.is_some() {
            return Err(NotFiredReason::Busy);
        }
        if let (Repeat::Repeat { cooldown_ms }, Some(at)) = (state.rule.repeat, state.last_fired_at)
            && now - at < cooldown_ms
        {
            return Err(NotFiredReason::CoolingDown);
        }
        Ok(())
    }

    /// The takeover has settled: a crossing kept from it is claimed if the move still stands on
    /// prices that still arrive, and reported to the trader if not.
    fn release_settled(&mut self, index: usize, now: f64, steps: &mut Vec<Step>) {
        if self.rules[index].settling.is_none() || now < self.settle_until {
            return;
        }
        if !self.rules[index].rule.armed {
            drop_held(&mut self.rules[index], NotFiredReason::RuleChanged, steps);
            return;
        }
        if self.rules[index].spent {
            drop_held(
                &mut self.rules[index],
                NotFiredReason::ClaimedElsewhere,
                steps,
            );
            return;
        }
        let rule = &self.rules[index].rule;
        let standing = self.windows.get_mut(&window_key(rule)).and_then(|window| {
            window.evict(now);
            let moves = window.moves().filter(|_| !window.stalled(now))?;
            crossing_of(rule, &moves)
        });
        match standing {
            Some(crossing) => self.on_crossing(index, crossing, now, steps),
            None => {
                let state = &mut self.rules[index];
                state.held_after_move = false;
                if let Some(crossing) = state.settling.take() {
                    steps.push(not_fired(state, crossing, NotFiredReason::Settling, true));
                }
            }
        }
    }

    fn on_crossing(&mut self, index: usize, crossing: Crossing, now: f64, steps: &mut Vec<Step>) {
        if self.rules[index].spent {
            return;
        }
        // standing first: a host that is not the holder reports nothing to the feed for it
        let eligible = match self.eligibility(&self.rules[index], now) {
            Ok(()) if self.rules[index].stale => Err(NotFiredReason::AwaitingRule),
            other => other,
        };
        if eligible == Err(NotFiredReason::Settling) {
            let state = &mut self.rules[index];
            // a newer crossing replaces a kept one, which is recorded
            drop_held(state, NotFiredReason::Settling, steps);
            state.settling = Some(crossing);
            return;
        }
        // this crossing is the later word on one kept from the settle
        let from_settle = self.rules[index].settling.take().is_some();
        if let Err(reason) = eligible {
            let state = &mut self.rules[index];
            if reason == NotFiredReason::StaleSettings {
                // the read is under way: fire if it lands in time, else report the miss then;
                // a newer crossing replaces a held one, which is recorded
                drop_held(state, NotFiredReason::StaleSettings, steps);
                state.held = Some(Held {
                    crossing,
                    until: now + SETTINGS_WAIT_MS,
                    from_settle,
                });
                return;
            }
            state.held_after_move = false;
            let mut event = SpikeEvent::new(
                SpikeEventKind::NotFired,
                messages::not_fired(&state.rule.symbol, reason),
            );
            // the holder says why it did not act; elsewhere another host acts, unless none can
            event.feed = match reason {
                NotFiredReason::NoElection | NotFiredReason::Fallback => {
                    !std::mem::replace(&mut state.standing_reported, true)
                }
                NotFiredReason::Standby | NotFiredReason::Pending => false,
                _ => true,
            };
            event.rule_id = Some(state.rule.id.clone());
            event.crossing = Some(crossing);
            event.not_fired = Some(reason);
            steps.push(Step::Event(event));
            return;
        }
        self.firing_seq += 1;
        let state = &mut self.rules[index];
        let firing = Firing {
            id: format!(
                "{}:{}:{}:{}:{}",
                self.host,
                self.account,
                state.rule.id,
                state.rule.armed_at.unwrap_or_default(),
                self.firing_seq
            ),
            rule_id: state.rule.id.clone(),
            armed_at: state.rule.armed_at.unwrap_or_default(),
            rule_updated_at: state.rule.updated_at,
            host: self.host.clone(),
            repeat: state.rule.repeat,
            crossing,
            critical_revision: self.revision,
        };
        steps.push(Step::Record(firing.clone()));
        let previous_fired_at = state.last_fired_at.replace(now);
        let after_move = std::mem::take(&mut state.held_after_move);
        state.firing = Some(ActiveFiring {
            firing,
            previous_fired_at,
            lost: None,
            after_move,
            stage: FiringStage::Claiming {
                deadline: now + CLAIM_TIMEOUT_MS,
            },
            next_action: 0,
            queued: Vec::new(),
            orders: Vec::new(),
            placed: BTreeSet::new(),
            stopped: false,
            in_flight: None,
            expected: None,
            opened: [0.0; 2],
            interrupted: None,
            settings_wait_until: None,
        });
    }

    /// The settings route's answer to a firing claim.
    pub fn record_result(
        &mut self,
        firing_id: &str,
        result: RecordResult,
        view: &AccountView,
        now: f64,
    ) -> Vec<Step> {
        let mut steps = Vec::new();
        self.expire(now, &mut steps);
        let Some(index) = self.claiming(firing_id) else {
            return steps;
        };
        match result {
            RecordResult::Landed => {
                let state = &mut self.rules[index];
                if matches!(state.rule.repeat, Repeat::Once {}) {
                    state.spent = true;
                }
                let firing = state.firing.as_mut().expect("claiming");
                firing.stage = FiringStage::Running;
                let crossing = firing.firing.crossing;
                let moved = crossing.moved;
                let mut event = SpikeEvent::new(
                    SpikeEventKind::Fired,
                    messages::fired(
                        &state.rule.symbol,
                        crossing.direction,
                        matches!(state.rule.trigger.threshold, Threshold::Percent { .. }),
                        moved,
                        state.rule.trigger.window_ms / 1_000.0,
                        crossing.price,
                    ),
                );
                event.rule_id = Some(state.rule.id.clone());
                event.firing_id = Some(firing.firing.id.clone());
                event.crossing = Some(crossing);
                steps.push(Step::Event(event));
                if let Some(reason) = firing.lost {
                    // spent on the server, but the lease or live prices were lost while it was out
                    Self::stop_firing(state, reason, now, &mut steps);
                }
                self.advance_all(view, now, &mut steps);
            }
            RecordResult::ClaimedElsewhere | RecordResult::RuleChanged => {
                let reason = if result == RecordResult::RuleChanged {
                    NotFiredReason::RuleChanged
                } else {
                    NotFiredReason::ClaimedElsewhere
                };
                let state = &mut self.rules[index];
                let firing = state.firing.take().expect("claiming");
                if reason == NotFiredReason::RuleChanged {
                    // nothing fired anywhere: no cooldown from this claim
                    state.last_fired_at = firing.previous_fired_at;
                    // stale only if this is still the copy the claim was made from
                    state.stale = state.rule.updated_at <= firing.firing.rule_updated_at;
                } else if matches!(state.rule.repeat, Repeat::Once {}) {
                    state.spent = true;
                }
                let mut event = SpikeEvent::new(
                    SpikeEventKind::NotFired,
                    messages::not_fired(&state.rule.symbol, reason),
                );
                // the account moved to another host while the claim was out: that host reports
                event.feed = firing.lost != Some(StopReason::LostLease);
                event.rule_id = Some(state.rule.id.clone());
                event.firing_id = Some(firing.firing.id);
                event.crossing = Some(firing.firing.crossing);
                event.not_fired = Some(reason);
                steps.push(Step::Event(event));
            }
            RecordResult::SettingsMoved => {
                let state = &mut self.rules[index];
                let firing = state.firing.take().expect("claiming");
                // nothing was claimed: no cooldown
                state.last_fired_at = firing.previous_fired_at;
                let give_up = match firing.lost {
                    Some(StopReason::LostLease) => Some((NotFiredReason::Standby, false)),
                    Some(_) => Some((NotFiredReason::PricesLost, true)),
                    // the settings moved again under the second claim
                    None if firing.after_move => Some((NotFiredReason::StaleSettings, true)),
                    None => None,
                };
                if let Some((reason, feed)) = give_up {
                    let mut event = SpikeEvent::new(
                        SpikeEventKind::NotFired,
                        messages::not_fired(&state.rule.symbol, reason),
                    );
                    event.feed = feed;
                    event.rule_id = Some(state.rule.id.clone());
                    event.firing_id = Some(firing.firing.id);
                    event.crossing = Some(firing.firing.crossing);
                    event.not_fired = Some(reason);
                    steps.push(Step::Event(event));
                } else {
                    // the crossing waits for the re-read, then is claimed once more
                    state.held = Some(Held {
                        crossing: firing.firing.crossing,
                        until: now + SETTINGS_WAIT_MS,
                        from_settle: false,
                    });
                    state.held_after_move = true;
                }
                self.settings_current = false;
                // an older answer never releases a newer latch
                self.moved_at_revision = Some(
                    self.moved_at_revision
                        .map_or(firing.firing.critical_revision, |moved| {
                            moved.max(firing.firing.critical_revision)
                        }),
                );
            }
            RecordResult::Failed => {
                self.claim_failed(index, messages::record_failed(), &mut steps);
            }
        }
        steps
    }

    fn claiming(&self, firing_id: &str) -> Option<usize> {
        self.rules.iter().position(|state| {
            state.firing.as_ref().is_some_and(|firing| {
                firing.firing.id == firing_id
                    && matches!(firing.stage, FiringStage::Claiming { .. })
            })
        })
    }

    fn claim_failed(&mut self, index: usize, message: RuntimeMessage, steps: &mut Vec<Step>) {
        let state = &mut self.rules[index];
        let firing = state.firing.take().expect("claiming");
        // nothing was sent, so the rule may fire on a later crossing
        state.last_fired_at = firing.previous_fired_at;
        let mut event = SpikeEvent::new(SpikeEventKind::RecordFailed, message);
        event.rule_id = Some(state.rule.id.clone());
        event.firing_id = Some(firing.firing.id);
        event.crossing = Some(firing.firing.crossing);
        steps.push(Step::Event(event));
    }

    /// Plan and send the rule's next order, if nothing is awaiting a placement.
    fn advance(&mut self, index: usize, view: &AccountView, now: f64, steps: &mut Vec<Step>) {
        self.release_settled(index, now, steps);
        let settings_current = self.settings_current;
        let holder = self.standing == Standing::Holder;
        loop {
            let RuleState { rule, firing, .. } = &mut self.rules[index];
            let Some(active) = firing.as_mut() else {
                return;
            };
            // remembered whenever it is seen, whatever else is pending; past its deadline with no
            // close left to size it simply lapses
            if let Some(expected) = active.expected {
                let lot = view
                    .market(&rule.symbol)
                    .and_then(|market| view.lot_step(market))
                    .unwrap_or(0.0);
                if expected
                    .legs
                    .is_some_and(|legs| legs_match(legs_of(view, &rule.symbol), legs, lot))
                    || now >= expected.deadline
                {
                    active.expected = None;
                }
            }
            if !matches!(active.stage, FiringStage::Running)
                || active.stopped
                || active.awaiting_placement()
            {
                break;
            }
            if active.queued.is_empty() && active.next_action >= rule.actions.len() {
                break;
            }
            if let Some(interrupted) = active.interrupted.as_mut() {
                let opens = match (active.queued.last(), rule.actions.get(active.next_action)) {
                    (Some(SpikeAction::Open { side, .. }), _) => Some(*side == OrderSide::Buy),
                    (None, Some(SpikeActionSpec::Open { side, .. })) => Some(*side == Side::Buy),
                    _ => None,
                };
                if let Some(long) = opens {
                    interrupted.withheld[usize::from(!long)] = true;
                    if active.queued.pop().is_none() {
                        active.next_action += 1;
                    }
                    interrupted.unsent.insert(active.next_action - 1);
                    continue;
                }
            }
            // checked before every order, a queued close leg included
            if !holder {
                stop(rule, active, StopReason::LostLease, steps);
                cancel_running(active, now, steps);
                break;
            }
            if !settings_current {
                // the read is under way; `expire` stops the firing if it does not land in time
                active
                    .settings_wait_until
                    .get_or_insert(now + SETTINGS_WAIT_MS);
                break;
            }
            active.settings_wait_until = None;
            if active.queued.is_empty() {
                let action_index = active.next_action;
                let spec = &rule.actions[action_index];
                if matches!(spec, SpikeActionSpec::Close { .. }) && active.expected.is_some() {
                    // size the close only once the view shows what the market orders left
                    break;
                }
                active.next_action += 1;
                match plan(
                    spec,
                    &rule.account,
                    &rule.symbol,
                    active.firing.crossing.price,
                    rule.trigger.window_ms,
                    view,
                ) {
                    Ok(mut orders) => {
                        if let SpikeActionSpec::Close { side, .. } = spec {
                            // a hedged `close any` closes the legs it may and says which it skipped
                            for leg in [PositionSide::Long, PositionSide::Short] {
                                let wanted = match side {
                                    CloseSide::Any => true,
                                    CloseSide::Long => leg == PositionSide::Long,
                                    CloseSide::Short => leg == PositionSide::Short,
                                };
                                let held =
                                    legs_of(view, &rule.symbol).is_some_and(|legs| match leg {
                                        PositionSide::Long => legs.long > 0.0,
                                        PositionSide::Short => legs.short > 0.0,
                                    });
                                if wanted && held && view.is_locked(&rule.symbol, leg) {
                                    let mut event = SpikeEvent::new(
                                        SpikeEventKind::Skipped,
                                        messages::skipped(action_index, PlanSkip::Locked),
                                    );
                                    event.rule_id = Some(rule.id.clone());
                                    event.firing_id = Some(active.firing.id.clone());
                                    event.action = Some(action_index);
                                    event.skip = Some(PlanSkip::Locked);
                                    steps.push(Step::Event(event));
                                }
                            }
                        }
                        orders.reverse();
                        active.queued = orders;
                    }
                    Err(skip) => {
                        let mut event = SpikeEvent::new(
                            SpikeEventKind::Skipped,
                            messages::skipped(action_index, skip),
                        );
                        event.rule_id = Some(rule.id.clone());
                        event.firing_id = Some(active.firing.id.clone());
                        event.action = Some(action_index);
                        event.skip = Some(skip);
                        steps.push(Step::Event(event));
                        continue;
                    }
                }
            }
            if active.expected.is_some()
                && active
                    .queued
                    .last()
                    .is_some_and(|next| next.execution() != PlannedExecution::Market)
            {
                // a limit or chase fills at its own pace, which would hide what the market
                // orders before it left: it goes once the view shows that
                break;
            }
            let mut action = active.queued.pop().expect("queued");
            if let SpikeAction::Close { position_side, .. } = &action {
                // each leg of a `close` is sized from the view when it goes, so a leg that waited
                // for the one before it never uses a size read before that leg was answered
                let leg = match position_side {
                    PositionSide::Long => CloseSide::Long,
                    PositionSide::Short => CloseSide::Short,
                };
                if let SpikeActionSpec::Close {
                    percent, execution, ..
                } = &rule.actions[active.next_action - 1]
                {
                    let spec = SpikeActionSpec::Close {
                        percent: *percent,
                        side: leg,
                        execution: *execution,
                    };
                    match plan(
                        &spec,
                        &rule.account,
                        &rule.symbol,
                        active.firing.crossing.price,
                        rule.trigger.window_ms,
                        view,
                    ) {
                        Ok(mut orders) if orders.len() == 1 => action = orders.remove(0),
                        Ok(_) => {}
                        Err(skip) => {
                            let action_index = active.next_action - 1;
                            let mut event = SpikeEvent::new(
                                SpikeEventKind::Skipped,
                                messages::skipped(action_index, skip),
                            );
                            event.rule_id = Some(rule.id.clone());
                            event.firing_id = Some(active.firing.id.clone());
                            event.action = Some(action_index);
                            event.order = Some(action);
                            event.skip = Some(skip);
                            steps.push(Step::Event(event));
                            continue;
                        }
                    }
                }
            }
            if let Err(skip) = recheck(&action, &rule.account, view) {
                // a lock, or Auto SL's labels, changed since the action was planned
                let action_index = active.next_action - 1;
                let mut event = SpikeEvent::new(
                    SpikeEventKind::Skipped,
                    messages::skipped(action_index, skip),
                );
                event.rule_id = Some(rule.id.clone());
                event.firing_id = Some(active.firing.id.clone());
                event.action = Some(action_index);
                event.order = Some(action);
                event.skip = Some(skip);
                steps.push(Step::Event(event));
                continue;
            }
            let leg = leg_of(&action);
            if let SpikeAction::ReduceOnly { size, .. } = &mut action
                && let Some(interrupted) = active.interrupted.as_mut()
                && interrupted.withheld[leg]
                && active.opened[leg] < *size
            {
                // written for a position the withheld opening would have made: reduce only what
                // this firing really opened, never the position the trader already had
                *size = active.opened[leg];
                if *size <= 0.0 {
                    interrupted.unsent.insert(active.next_action - 1);
                    continue;
                }
                interrupted.trimmed.insert(active.next_action - 1);
            }
            let coins = Coins {
                market: view
                    .market(&rule.symbol)
                    .expect("rechecked against it")
                    .clone(),
                measured: active.firing.crossing.price,
            };
            let id = self.next_id;
            self.next_id += 1;
            if action.execution() == PlannedExecution::Market {
                // chain from what the earlier market orders should leave, which the view may not
                // show yet; a limit or chase between them moves the position at its own pace and
                // changes nothing here
                let before = match active.expected {
                    Some(expected) => expected.legs,
                    None => legs_of(view, &rule.symbol),
                };
                active.in_flight = Some(InFlight { order: id, before });
            }
            active.orders.push(Order {
                id,
                rule_id: rule.id.clone(),
                firing_id: active.firing.id.clone(),
                action_index: active.next_action - 1,
                action: action.clone(),
                coins,
                pending: Pending::Placement,
                answer_by: Some(now + ORDER_ANSWER_MS),
                job: None,
            });
            steps.push(Step::Send {
                id,
                rule_id: rule.id.clone(),
                firing_id: active.firing.id.clone(),
                account: rule.account.clone(),
                action,
            });
            break;
        }
        finish_if_done(&mut self.rules[index], steps);
    }

    /// Every firing moves on as far as it can: a deadline met by `expire` may have freed one.
    fn advance_all(&mut self, view: &AccountView, now: f64, steps: &mut Vec<Step>) {
        for index in 0..self.rules.len() {
            self.advance(index, view, now, steps);
        }
    }

    /// The account's positions changed: a firing waiting to size a `close` moves on.
    pub fn on_account(&mut self, view: &AccountView, now: f64) -> Vec<Step> {
        let mut steps = Vec::new();
        self.expire(now, &mut steps);
        for index in 0..self.rules.len() {
            self.advance(index, view, now, &mut steps);
        }
        steps
    }

    /// How a requested order (`Send` or `Cancel`) ended.
    pub fn resolve(
        &mut self,
        id: u64,
        result: ActionResult,
        view: &AccountView,
        now: f64,
    ) -> Vec<Step> {
        let mut steps = Vec::new();
        self.expire(now, &mut steps);
        let Some(index) = self.rules.iter().position(|state| {
            state
                .firing
                .as_ref()
                .is_some_and(|firing| firing.orders.iter().any(|order| order.id == id))
        }) else {
            return steps;
        };
        let state = &mut self.rules[index];
        let rule_id = state.rule.id.clone();
        let firing = state.firing.as_mut().expect("firing");
        let firing_id = firing.firing.id.clone();
        let order_index = firing
            .orders
            .iter()
            .position(|order| order.id == id)
            .expect("order");
        let stopped = firing.stopped;
        let order = &mut firing.orders[order_index];
        let summary = order.summary();
        let coins = order.coins.clone();
        let requested = order.action.size();
        let mut events: Vec<(SpikeEventKind, RuntimeMessage)> = Vec::new();
        let mut placed_action = false;
        let mut accepted_size: Option<f64> = None;
        // what a limit proved filled when it ended
        let mut ended_fill: Option<f64> = None;
        let mut unknown = false;
        let mut done = false;
        let unprotected = match &result {
            ActionResult::Ended { unprotected, .. } => unprotected.filter(|size| *size > 0.0),
            _ => None,
        };
        // a limit left open, which this firing no longer follows
        let mut kept = None;
        match (&order.pending, result) {
            (Pending::Placement, ActionResult::Placed { filled: None, .. })
                if order.action.execution() == PlannedExecution::Market =>
            {
                // a market order's fill is proven from its own fills, never assumed (§5.1)
                events.push((SpikeEventKind::Unknown, messages::fill_unproven(&summary)));
                unknown = true;
                done = true;
            }
            (
                Pending::Placement,
                ActionResult::Placed {
                    order_ids,
                    sent,
                    filled,
                },
            ) if order.action.execution() != PlannedExecution::Chase => {
                placed_action = true;
                order.answer_by = None;
                let filled = filled.unwrap_or(sent);
                accepted_size = Some(match order.action.execution() {
                    PlannedExecution::Market => filled,
                    _ => sent,
                });
                if sent + 1e-12 < requested {
                    events.push((
                        SpikeEventKind::SizedDown,
                        messages::sized(&summary, coins.of(requested), coins.of(sent)),
                    ));
                }
                match order.action.execution() {
                    PlannedExecution::Market if filled + 1e-12 < sent => {
                        events.push((
                            SpikeEventKind::Partial,
                            messages::market_partial(&summary, coins.of(filled), coins.of(sent)),
                        ));
                        done = true;
                    }
                    PlannedExecution::Limit { rest_ms, .. } => {
                        events.push((
                            SpikeEventKind::Resting,
                            messages::resting(&summary, rest_ms / 1_000.0),
                        ));
                        order.pending = Pending::Resting {
                            order_ids,
                            sent,
                            expires_at: now + rest_ms,
                            rest_ms,
                        };
                    }
                    _ => {
                        if sent + 1e-12 >= requested {
                            events.push((SpikeEventKind::Placed, messages::placed(&summary)));
                        }
                        done = true;
                    }
                }
            }
            (Pending::Placement, ActionResult::ChaseStarted { sent, job })
                if order.action.execution() == PlannedExecution::Chase =>
            {
                placed_action = true;
                order.answer_by = None;
                order.job = Some(job);
                if let Some(sent) = sent
                    && sent + 1e-12 < requested
                {
                    events.push((
                        SpikeEventKind::SizedDown,
                        messages::sized(&summary, coins.of(requested), coins.of(sent)),
                    ));
                }
                events.push((SpikeEventKind::Chasing, messages::chasing(&summary)));
                order.pending = Pending::Chasing;
            }
            (Pending::Placement, ActionResult::Ended { filled, .. })
                if matches!(order.action.execution(), PlannedExecution::Limit { .. }) =>
            {
                // a limit that ended (filled, or was cancelled) before its placement was reported
                placed_action = true;
                ended_fill = Some(filled);
                let rest_ms = match order.action.execution() {
                    PlannedExecution::Limit { rest_ms, .. } => rest_ms,
                    _ => 0.0,
                };
                events.push(if filled + 1e-12 >= requested {
                    (SpikeEventKind::Filled, messages::filled(&summary))
                } else if filled > 0.0 {
                    (
                        SpikeEventKind::Partial,
                        messages::partial(&summary, coins.of(filled), rest_ms / 1_000.0),
                    )
                } else {
                    (
                        SpikeEventKind::Expired,
                        messages::expired(&summary, rest_ms / 1_000.0),
                    )
                });
                done = true;
            }
            (Pending::Placement, ActionResult::Ended { filled, .. })
                if order.action.execution() == PlannedExecution::Market =>
            {
                // a market order the host reports as already filled
                placed_action = true;
                accepted_size = Some(filled);
                if filled + 1e-12 < requested {
                    events.push((
                        SpikeEventKind::Partial,
                        messages::market_partial(&summary, coins.of(filled), coins.of(requested)),
                    ));
                } else {
                    events.push((SpikeEventKind::Filled, messages::filled(&summary)));
                }
                done = true;
            }
            (Pending::Placement, ActionResult::Refused { reason }) => {
                events.push((
                    SpikeEventKind::Refused,
                    messages::refused(&summary, &reason),
                ));
                done = true;
            }
            (Pending::Cancelling { .. } | Pending::StoppingChase, ActionResult::Unknown { .. }) => {
                events.push((SpikeEventKind::Unknown, messages::cancel_unknown(&summary)));
                unknown = true;
                done = true;
            }
            (_, ActionResult::Unknown { reason }) => {
                events.push((
                    SpikeEventKind::Unknown,
                    messages::unknown(&summary, reason.as_deref()),
                ));
                unknown = true;
                // a resting limit or a running chase stays, so the stop below cancels it
                done = !matches!(order.pending, Pending::Resting { .. } | Pending::Chasing);
            }
            (Pending::Cancelling { order_ids, .. }, ActionResult::Kept { filled, reason }) => {
                ended_fill = Some(filled);
                kept = Some(RestingLimit {
                    order_ids: order_ids.clone(),
                    order: summary.clone(),
                });
                events.push((
                    SpikeEventKind::Kept,
                    messages::kept(&summary, coins.of(filled), reason.as_deref()),
                ));
                done = true;
            }
            (
                Pending::Resting { sent, rest_ms, .. } | Pending::Cancelling { sent, rest_ms, .. },
                ActionResult::Ended { filled, .. },
            ) => {
                let (sent, rest_ms) = (*sent, *rest_ms);
                ended_fill = Some(filled);
                events.push(if filled + 1e-12 >= sent {
                    (SpikeEventKind::Filled, messages::filled(&summary))
                } else if filled > 0.0 {
                    (
                        SpikeEventKind::Partial,
                        messages::partial(&summary, coins.of(filled), rest_ms / 1_000.0),
                    )
                } else {
                    (
                        SpikeEventKind::Expired,
                        messages::expired(&summary, rest_ms / 1_000.0),
                    )
                });
                done = true;
            }
            (Pending::Cancelling { .. } | Pending::StoppingChase, ActionResult::Refused { .. }) => {
                // the cancel was refused while the order may still rest: not confirmed either way
                events.push((SpikeEventKind::Unknown, messages::cancel_unknown(&summary)));
                unknown = true;
                done = true;
            }
            (
                Pending::Chasing | Pending::StoppingChase,
                ActionResult::Ended { filled, reason, .. },
            ) => {
                events.push((
                    SpikeEventKind::ChaseEnded,
                    messages::chase_ended(&summary, coins.of(filled), reason.as_deref()),
                ));
                done = true;
            }
            (_, _) => {
                // an answer that does not fit what the order was waiting for: not confirmed
                events.push((SpikeEventKind::Unknown, messages::unknown(&summary, None)));
                unknown = true;
                done = !matches!(order.pending, Pending::Resting { .. } | Pending::Chasing);
            }
        }
        if let Some(size) = unprotected {
            events.push((
                SpikeEventKind::Unprotected,
                messages::unprotected(&summary, coins.of(size)),
            ));
        }
        if stopped && !done {
            // stopped while this order was being placed: it goes the way the others went
            cancel_order(order, now, &mut steps);
        }
        if let Some(limit) = kept {
            self.kept.push((firing_id.clone(), limit));
        }
        let action_index = order.action_index;
        let order_action = order.action.clone();
        if done {
            firing.orders.remove(order_index);
        }
        if let Some(in_flight) = firing.in_flight
            && in_flight.order == id
        {
            firing.in_flight = None;
            // a refused order leaves what the earlier orders should leave in place
            if let Some(size) = accepted_size
                && !stopped
            {
                firing.expected = Some(Expected {
                    legs: in_flight
                        .before
                        .map(|before| expected_after(before, &order_action, size)),
                    deadline: now + POSITION_WAIT_MS,
                });
            }
        }
        let leg = leg_of(&order_action);
        if let SpikeAction::Open { .. } = order_action {
            let filled = match order_action.execution() {
                PlannedExecution::Market => accepted_size,
                _ => ended_fill,
            };
            firing.opened[leg] += filled.unwrap_or(0.0);
        } else if placed_action {
            firing.opened[leg] = (firing.opened[leg] - requested).max(0.0);
        }
        if placed_action {
            firing.placed.insert(action_index);
        } else if unknown && let Some(interrupted) = firing.interrupted.as_mut() {
            interrupted.unconfirmed.insert(action_index);
        }
        for (kind, message) in events {
            let mut event = SpikeEvent::new(kind, message);
            event.rule_id = Some(rule_id.clone());
            event.firing_id = Some(firing_id.clone());
            event.action = Some(action_index);
            event.order = Some(order_action.clone());
            steps.push(Step::Event(event));
        }
        if unknown {
            stop(&state.rule, firing, StopReason::Unconfirmed, &mut steps);
            cancel_running(firing, now, &mut steps);
        }
        self.advance_all(view, now, &mut steps);
        steps
    }

    /// Time passes: claim timeouts and limit expiries.
    pub fn tick(&mut self, view: &AccountView, now: f64) -> Vec<Step> {
        let mut steps = Vec::new();
        self.expire(now, &mut steps);
        for window in self.windows.values_mut() {
            window.evict(now);
        }
        // a move that aged out of its window un-crosses the rule, so the next spike can fire
        for state in &mut self.rules {
            if state.crossed {
                let moves = self
                    .windows
                    .get(&window_key(&state.rule))
                    .and_then(PriceWindow::moves);
                state.crossed =
                    moves.is_some_and(|moves| crossing_of(&state.rule, &moves).is_some());
            }
        }
        for index in 0..self.rules.len() {
            self.advance(index, view, now, &mut steps);
        }
        steps
    }

    /// Claims and limits whose time is up. Every call runs it first, so a host whose timers are
    /// throttled (a hidden tab) still meets each deadline at its next frame.
    fn expire(&mut self, now: f64, steps: &mut Vec<Step>) {
        let holder = self.standing == Standing::Holder;
        let settings_current = self.settings_current;
        for index in 0..self.rules.len() {
            let state = &mut self.rules[index];
            if let Some(Held {
                crossing, until, ..
            }) = state.held
                && now >= until
            {
                state.held = None;
                state.held_after_move = false;
                let mut event = SpikeEvent::new(
                    SpikeEventKind::NotFired,
                    messages::not_fired(&state.rule.symbol, NotFiredReason::StaleSettings),
                );
                event.rule_id = Some(state.rule.id.clone());
                event.crossing = Some(crossing);
                event.not_fired = Some(NotFiredReason::StaleSettings);
                steps.push(Step::Event(event));
            }
            let RuleState { rule, firing, .. } = state;
            let Some(firing) = firing.as_mut() else {
                continue;
            };
            if let Some(until) = firing.settings_wait_until
                && now >= until
            {
                firing.settings_wait_until = None;
                if !settings_current {
                    stop(rule, firing, StopReason::StaleSettings, steps);
                    cancel_running(firing, now, steps);
                }
            }
            if let Some(expected) = firing.expected
                && now >= expected.deadline
            {
                // with no close left the wait lapses in `advance`, which can send what it held back
                if firing.close_remains(rule) && !firing.stopped {
                    stop(rule, firing, StopReason::PositionLate, steps);
                    cancel_running(firing, now, steps);
                }
            }
            if let FiringStage::Claiming { deadline } = firing.stage {
                if now >= deadline {
                    self.claim_failed(index, messages::record_unconfirmed(), steps);
                }
                continue;
            }
            for order in &mut firing.orders {
                if let Pending::Resting {
                    order_ids,
                    sent,
                    expires_at,
                    rest_ms,
                } = &order.pending
                    && now >= *expires_at
                {
                    steps.push(Step::Cancel {
                        id: order.id,
                        rule_id: order.rule_id.clone(),
                        firing_id: order.firing_id.clone(),
                        target: CancelTarget::Placement {
                            action: order.id,
                            client_order_ids: Vec::new(),
                            order_ids: order_ids.clone(),
                        },
                    });
                    order.pending = Pending::Cancelling {
                        order_ids: order_ids.clone(),
                        sent: *sent,
                        rest_ms: *rest_ms,
                    };
                    order.answer_by = Some(now + ORDER_ANSWER_MS);
                }
            }
            self.answers_overdue(index, now, steps);
            finish_if_done(&mut self.rules[index], steps);
        }
        if holder {
            self.report_stalls(now, steps);
        }
    }

    /// When a watched symbol's ticker is silent, so its rules cannot fire: reported once by the
    /// holder (a first row may take `FIRST_PRICE_WAIT_MS`), again after the feed returns and stops.
    fn report_stalls(&mut self, now: f64, steps: &mut Vec<Step>) {
        for (key, watch) in self.watches.iter_mut() {
            let Some(window) = self.windows.get(key) else {
                continue;
            };
            if watch.reported || !window.stalled(now) {
                continue;
            }
            if !window.has_fed() && now < watch.since + FIRST_PRICE_WAIT_MS {
                continue;
            }
            let Some(state) = self
                .rules
                .iter()
                .find(|state| state.rule.armed && !state.spent && window_key(&state.rule) == *key)
            else {
                continue;
            };
            watch.reported = true;
            let mut event = SpikeEvent::new(
                SpikeEventKind::PricesStalled,
                messages::prices_stalled(&key.0),
            );
            event.rule_id = Some(state.rule.id.clone());
            steps.push(Step::Event(event));
        }
    }

    /// Symbols whose rules cannot fire because their ticker is silent at `now`.
    pub fn stalled_symbols(&self, now: f64) -> Vec<String> {
        let symbols: BTreeSet<String> = self
            .rules
            .iter()
            .filter(|state| state.rule.armed && !state.spent)
            .filter(|state| {
                self.windows
                    .get(&window_key(&state.rule))
                    .is_some_and(|window| window.stalled(now))
            })
            .map(|state| state.rule.symbol.clone())
            .collect();
        symbols.into_iter().collect()
    }

    /// Sends and cancels the host never answered: their outcome is unknown, and the firing stops.
    fn answers_overdue(&mut self, index: usize, now: f64, steps: &mut Vec<Step>) {
        let state = &mut self.rules[index];
        let Some(firing) = state.firing.as_mut() else {
            return;
        };
        let (overdue, kept): (Vec<Order>, Vec<Order>) = std::mem::take(&mut firing.orders)
            .into_iter()
            .partition(|order| order.answer_by.is_some_and(|by| now >= by));
        firing.orders = kept;
        if overdue.is_empty() {
            return;
        }
        for order in overdue {
            if firing
                .in_flight
                .is_some_and(|in_flight| in_flight.order == order.id)
            {
                firing.in_flight = None;
            }
            let summary = order.summary();
            let message = match order.pending {
                Pending::Cancelling { .. } | Pending::StoppingChase => {
                    messages::cancel_unknown(&summary)
                }
                _ => messages::unknown(&summary, None),
            };
            if order.pending == Pending::Placement
                && let Some(interrupted) = firing.interrupted.as_mut()
            {
                interrupted.unconfirmed.insert(order.action_index);
            }
            let mut event = SpikeEvent::new(SpikeEventKind::Unknown, message);
            event.rule_id = Some(state.rule.id.clone());
            event.firing_id = Some(firing.firing.id.clone());
            event.action = Some(order.action_index);
            event.order = Some(order.action);
            steps.push(Step::Event(event));
        }
        stop(&state.rule, firing, StopReason::Unconfirmed, steps);
        cancel_running(firing, now, steps);
    }

    pub fn next_wake(&self) -> Option<f64> {
        let held = self.rules.iter().filter_map(|state| {
            let settled = state.settling.map(|_| self.settle_until);
            state.held.map(|held| held.until).or(settled)
        });
        let stalls = self.watches.iter().filter_map(|(key, watch)| {
            if self.standing != Standing::Holder || watch.reported {
                return None;
            }
            let watched = self
                .rules
                .iter()
                .any(|state| state.rule.armed && !state.spent && window_key(&state.rule) == *key);
            let window = self.windows.get(key)?;
            watched.then(|| match window.stalls_at() {
                Some(at) => at,
                None => watch.since + FIRST_PRICE_WAIT_MS,
            })
        });
        self.rules
            .iter()
            .filter_map(|state| state.firing.as_ref())
            .flat_map(|firing| {
                let claim = match firing.stage {
                    FiringStage::Claiming { deadline } => Some(deadline),
                    FiringStage::Running => None,
                };
                let expected = firing.expected.map(|expected| expected.deadline);
                claim
                    .into_iter()
                    .chain(expected)
                    .chain(firing.settings_wait_until)
                    .chain(
                        firing
                            .orders
                            .iter()
                            .filter_map(|order| match order.pending {
                                Pending::Resting { expires_at, .. } => Some(expires_at),
                                _ => order.answer_by,
                            }),
                    )
            })
            .chain(held)
            .chain(stalls)
            .reduce(f64::min)
    }

    /// Symbols whose tickers the host must keep subscribed: those of armed rules not yet spent.
    pub fn watched_symbols(&self) -> Vec<String> {
        let symbols: BTreeSet<String> = self
            .rules
            .iter()
            .filter(|state| state.rule.armed && !state.spent)
            .map(|state| state.rule.symbol.clone())
            .collect();
        symbols.into_iter().collect()
    }

    /// What a page closing now would leave undone, per firing (§5.2). A running chase is not in it:
    /// the chaser's own host reports one it lost. A limit answered `kept` stays in it, since only
    /// the venue knows when that ends.
    pub fn unfinished(&self) -> Vec<Unfinished> {
        let mut rows: Vec<Unfinished> = self
            .rules
            .iter()
            .filter_map(|state| {
                let firing = state.firing.as_ref()?;
                let resting = firing
                    .orders
                    .iter()
                    .filter_map(|order| match &order.pending {
                        Pending::Resting { order_ids, .. }
                        | Pending::Cancelling { order_ids, .. } => Some(RestingLimit {
                            order_ids: order_ids.clone(),
                            order: order.summary(),
                        }),
                        _ => None,
                    })
                    .collect();
                Some(Unfinished {
                    firing_id: firing.firing.id.clone(),
                    claimed: matches!(firing.stage, FiringStage::Running),
                    message: closed_message(&state.rule, firing),
                    resting,
                })
            })
            .collect();
        for (firing_id, limit) in &self.kept {
            if let Some(row) = rows.iter_mut().find(|row| row.firing_id == *firing_id) {
                row.resting.push(limit.clone());
            } else {
                rows.push(Unfinished {
                    firing_id: firing_id.clone(),
                    claimed: true,
                    message: None,
                    resting: vec![limit.clone()],
                });
            }
        }
        rows
    }

    /// Whether any firing is still running (claims, placements, resting limits or chases).
    pub fn busy(&self) -> bool {
        self.rules.iter().any(|state| state.firing.is_some())
    }
}

/// Same trigger, actions and arming: a re-read of an unchanged rule (its name or `updatedAt` may
/// differ) keeps its state.
fn same_run(a: &SpikeRule, b: &SpikeRule) -> bool {
    // a new label is a new policy (§6): a running firing stops
    a.account == b.account
        && a.symbol == b.symbol
        && a.armed == b.armed
        && a.armed_at == b.armed_at
        && a.trigger == b.trigger
        && a.repeat == b.repeat
        && a.actions == b.actions
}

/// A held crossing that will not be claimed: never silently lost. It reaches the feed when
/// no host can act on the account, or prices were lost (§7).
fn drop_held(state: &mut RuleState, reason: NotFiredReason, steps: &mut Vec<Step>) {
    let settling = state.settling.take();
    let Some(crossing) = state.held.take().map(|held| held.crossing).or(settling) else {
        return;
    };
    // it belonged to the crossing dropped here; one still on its way to a claim keeps it
    state.held_after_move = false;
    let feed = matches!(
        reason,
        NotFiredReason::Fallback | NotFiredReason::NoElection
    ) && !std::mem::replace(&mut state.standing_reported, true)
        || reason == NotFiredReason::PricesLost;
    steps.push(not_fired(state, crossing, reason, feed));
}

/// A crossing the rule did not act on, and whether the trader reads it.
fn not_fired(state: &RuleState, crossing: Crossing, reason: NotFiredReason, feed: bool) -> Step {
    let mut event = SpikeEvent::new(
        SpikeEventKind::NotFired,
        messages::not_fired(&state.rule.symbol, reason),
    );
    event.feed = feed;
    event.rule_id = Some(state.rule.id.clone());
    event.crossing = Some(crossing);
    event.not_fired = Some(reason);
    Step::Event(event)
}

/// What the trader has not been told, were the firing's page to close now: each step as sent, not
/// confirmed or not sent, split where parts of one went different ways.
fn closed_message(rule: &SpikeRule, firing: &ActiveFiring) -> Option<RuntimeMessage> {
    let placing = |order: &&Order| order.pending == Pending::Placement;
    if firing.stopped {
        // the stop counted what was sent and what was not, but an order still out is in neither
        let orders: Vec<_> = firing
            .orders
            .iter()
            .filter(placing)
            .map(|order| order.summary())
            .collect();
        return (!orders.is_empty()).then(|| messages::page_closed_unconfirmed(orders));
    }
    let interrupted = firing.interrupted.as_ref();
    if interrupted.is_some_and(|interrupted| interrupted.reported) {
        return None;
    }
    let (mut sent, mut unconfirmed, mut unsent) = (Vec::new(), Vec::new(), Vec::new());
    for (index, spec) in rule.actions.iter().enumerate() {
        let is_sent = firing.placed.contains(&index);
        let is_placing = firing
            .orders
            .iter()
            .filter(placing)
            .any(|order| order.action_index == index);
        // a hedged close's other leg still waits its turn
        let is_queued = !firing.queued.is_empty() && index + 1 == firing.next_action;
        let is_unsent = is_queued
            || index >= firing.next_action
            || interrupted.is_some_and(|interrupted| {
                interrupted.unsent.contains(&index) || interrupted.trimmed.contains(&index)
            });
        let mut step = messages::step(spec);
        if [is_sent, is_placing, is_unsent]
            .iter()
            .filter(|part| **part)
            .count()
            > 1
        {
            step = messages::part_of(step);
        }
        for (applies, steps) in [
            (is_sent, &mut sent),
            (is_placing, &mut unconfirmed),
            (is_unsent, &mut unsent),
        ] {
            if applies {
                steps.push(step.clone());
            }
        }
        // in none: refused or skipped, which was reported as it happened
    }
    (!unconfirmed.is_empty() || !unsent.is_empty())
        .then(|| messages::page_closed(&rule.symbol, sent, unconfirmed, unsent))
}

/// The notice of an interrupted firing, once every step it still sends has been answered.
fn report_interrupted(rule_id: &str, firing: &mut ActiveFiring, steps: &mut Vec<Step>) {
    let awaiting = firing.awaiting_placement();
    let Some(interrupted) = firing.interrupted.as_mut() else {
        return;
    };
    let planning = !firing.stopped
        && (firing.next_action < interrupted.steps.len() || !firing.queued.is_empty());
    if interrupted.reported || awaiting || planning {
        return;
    }
    interrupted.reported = true;
    let (mut sent, mut unconfirmed, mut unsent) = (Vec::new(), Vec::new(), Vec::new());
    for (index, step) in interrupted.steps.iter().enumerate() {
        let step = if interrupted.trimmed.contains(&index) {
            messages::part_of(step.clone())
        } else {
            step.clone()
        };
        if interrupted.unconfirmed.contains(&index) {
            unconfirmed.push(step);
        } else if firing.placed.contains(&index) {
            sent.push(step);
        } else {
            unsent.push(interrupted.steps[index].clone());
        }
    }
    let mut event = SpikeEvent::new(
        SpikeEventKind::PartlySent,
        messages::partly_sent(&interrupted.symbol, sent, unconfirmed, unsent),
    );
    event.rule_id = Some(rule_id.to_owned());
    event.firing_id = Some(firing.firing.id.clone());
    steps.push(Step::Event(event));
}

fn finish_if_done(state: &mut RuleState, steps: &mut Vec<Step>) {
    if let Some(firing) = state.firing.as_mut() {
        report_interrupted(&state.rule.id, firing, steps);
    }
    let Some(firing) = state.firing.as_ref() else {
        return;
    };
    if matches!(firing.stage, FiringStage::Claiming { .. }) {
        return;
    }
    let actions_left = !firing.stopped
        && (firing.next_action < state.rule.actions.len() || !firing.queued.is_empty());
    if actions_left || !firing.orders.is_empty() {
        return;
    }
    let firing = state.firing.take().expect("firing");
    if !firing.stopped {
        let mut event = SpikeEvent::new(
            SpikeEventKind::Done,
            messages::done(firing.placed.len(), state.rule.actions.len()),
        );
        // the interrupted notice already named every step
        event.feed = firing.interrupted.is_none();
        event.rule_id = Some(state.rule.id.clone());
        event.firing_id = Some(firing.firing.id);
        steps.push(Step::Event(event));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn legs(long: f64, short: f64, hedged: bool) -> Legs {
        Legs {
            long,
            short,
            hedged,
        }
    }

    fn action(kind: &str, side: OrderSide) -> SpikeAction {
        let symbol = "BTCUSDT".to_owned();
        let execution = PlannedExecution::Market;
        match kind {
            "reduce" => SpikeAction::ReduceOnly {
                symbol,
                side,
                size: 0.0,
                execution,
            },
            "open" => SpikeAction::Open {
                symbol,
                side,
                size: 0.0,
                execution,
            },
            _ => SpikeAction::Close {
                symbol,
                position_side: if side == OrderSide::Sell {
                    PositionSide::Long
                } else {
                    PositionSide::Short
                },
                side,
                size: 0.0,
                execution,
            },
        }
    }

    #[test]
    fn expected_legs_on_a_one_way_account() {
        let long = legs(1.0, 0.0, false);
        assert_eq!(
            expected_after(long, &action("close", OrderSide::Sell), 0.4),
            legs(0.6, 0.0, false)
        );
        // a reduce-only larger than the position stops at flat, never flips
        assert_eq!(
            expected_after(long, &action("reduce", OrderSide::Sell), 3.0),
            legs(0.0, 0.0, false)
        );
        // an opening sell through a long flips it
        assert_eq!(
            expected_after(long, &action("open", OrderSide::Sell), 1.5),
            legs(0.0, 0.5, false)
        );
        assert_eq!(
            expected_after(legs(0.0, 0.0, false), &action("open", OrderSide::Buy), 0.5),
            legs(0.5, 0.0, false)
        );
    }

    #[test]
    fn expected_legs_on_a_hedged_account() {
        let both = legs(2.0, 1.0, true);
        assert_eq!(
            expected_after(both, &action("close", OrderSide::Buy), 1.0),
            legs(2.0, 0.0, true)
        );
        assert_eq!(
            expected_after(both, &action("open", OrderSide::Sell), 0.5),
            legs(2.0, 1.5, true)
        );
        assert_eq!(
            expected_after(both, &action("reduce", OrderSide::Sell), 0.5),
            legs(1.5, 1.0, true)
        );
    }

    #[test]
    fn legs_match_within_half_a_lot() {
        let expected = legs(0.5, 0.0, false);
        assert!(legs_match(Some(legs(0.5004, 0.0, false)), expected, 0.001));
        assert!(!legs_match(Some(legs(0.502, 0.0, false)), expected, 0.001));
        assert!(!legs_match(None, expected, 0.001));
    }
}
