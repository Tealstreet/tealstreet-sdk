//! `SpikeEngine`, the step machine every host drives (`docs/plans/SPIKE_TRIGGERS_v1.md` §4-§7):
//! it watches last prices, decides when a rule fires, claims the firing, plans its actions one at
//! a time against the account the host hands it, and reports every outcome. It sends nothing
//! itself and reads no clock: `now` is the host's monotonic milliseconds.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::messages;
use super::plan::{AccountView, PlanSkip, PlannedExecution, SpikeAction, plan};
use super::rules::{
    Direction, Repeat, RuleProblem, RuleRefusal, SpikeActionSpec, SpikeRule, Threshold, parse_rules,
};
use super::window::{Moves, PriceWindow};
use crate::currency::native_position_size;
use crate::host::messages::RuntimeMessage;
use crate::types::PositionSide;

/// How long a new holder waits after a takeover before it may fire (the maintainer's settle).
pub const TAKEOVER_SETTLE_MS: f64 = 2_000.0;
/// How long a firing waits for its claim to land before it gives up and sends nothing.
pub const CLAIM_TIMEOUT_MS: f64 = 5_000.0;
/// How long a `close` waits for the position to show the previous order before the firing stops.
pub const POSITION_WAIT_MS: f64 = 5_000.0;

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

/// A firing as the settings record stores it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StoredFiring {
    pub id: String,
    pub armed_at: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fired_at: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
}

/// `trade.spikeTriggerFirings`: per rule id, its firings.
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
    pub host: String,
    pub repeat: Repeat,
    pub crossing: Crossing,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum RecordResult {
    Landed,
    /// Another host claimed this spike first.
    ClaimedElsewhere,
    Failed,
}

/// How a requested order ended, as the host's write path reports it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum ActionResult {
    /// Accepted by the venue: a market order placed, a limit resting. `sent` is the size the host's
    /// gate let through, in the order's native unit.
    #[serde(rename_all = "camelCase")]
    Placed { order_ids: Vec<String>, sent: f64 },
    /// A chase started.
    #[serde(rename_all = "camelCase")]
    ChaseStarted {
        #[serde(default)]
        sent: Option<f64>,
    },
    /// A resting limit or a chase finished (filled fully, or ended), with how much filled.
    #[serde(rename_all = "camelCase")]
    Ended {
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

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(tag = "step", rename_all = "camelCase")]
pub enum Step {
    /// Claim this firing; answer with `record_result`. Nothing is sent before it lands.
    Record(Firing),
    Send {
        id: u64,
        action: SpikeAction,
    },
    /// A resting limit's time is up: cancel what remains, then answer `Ended` with its fill.
    #[serde(rename_all = "camelCase")]
    Cancel {
        id: u64,
        order_ids: Vec<String>,
    },
    Event(SpikeEvent),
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
    Chasing,
    ChaseEnded,
    Refused,
    Unknown,
    Skipped,
    Stopped,
    Done,
    NotFired,
    RecordFailed,
    RuleRefused,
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
}

impl NotFiredReason {
    fn text(self) -> &'static str {
        match self {
            NotFiredReason::Standby => "another device runs this account",
            NotFiredReason::Pending => "waiting for the account's automation lease",
            NotFiredReason::Fallback => "the automation lease is unreachable",
            NotFiredReason::NoElection => "no automation lease for this account",
            NotFiredReason::Settling => "this device only just took over the account",
            NotFiredReason::StaleSettings => "settings are being refreshed",
            NotFiredReason::CoolingDown => "the rule is cooling down",
            NotFiredReason::Busy => "the rule's previous firing is still running",
            NotFiredReason::ClaimedElsewhere => "another device already acted on this spike",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SpikeEvent {
    pub kind: SpikeEventKind,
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
    pub message: RuntimeMessage,
}

impl SpikeEvent {
    fn new(kind: SpikeEventKind, message: RuntimeMessage) -> Self {
        Self {
            kind,
            rule_id: None,
            firing_id: None,
            action: None,
            order: None,
            crossing: None,
            not_fired: None,
            skip: None,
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
    Cancelling { sent: f64, rest_ms: f64 },
    /// A running chase.
    Chasing,
}

#[derive(Clone, Debug)]
struct Order {
    id: u64,
    action_index: usize,
    action: SpikeAction,
    pending: Pending,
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
    stage: FiringStage,
    /// The next action to plan.
    next_action: usize,
    /// Planned orders of the current action not yet sent (a close's other legs).
    queued: Vec<SpikeAction>,
    orders: Vec<Order>,
    /// Actions whose orders were placed (or started).
    placed: usize,
    /// No more actions are planned: an unknown outcome, a disarm or stale settings.
    stopped: bool,
    /// The position before the last market order, which a following `close` waits to see move.
    basis: Option<PositionBasis>,
}

#[derive(Clone, Debug)]
struct PositionBasis {
    order: u64,
    positions: Vec<(PositionSide, Option<f64>)>,
    /// Set once the order is accepted; past it the close stops instead of waiting.
    deadline: Option<f64>,
}

/// The symbol's legs as the view shows them, for comparing before and after an order.
fn positions_of(view: &AccountView, symbol: &str) -> Vec<(PositionSide, Option<f64>)> {
    let Some(market) = view.market(symbol) else {
        return Vec::new();
    };
    view.positions
        .iter()
        .filter(|position| position.symbol == symbol)
        .map(|position| (position.side, native_position_size(position, market)))
        .collect()
}

/// Mark the firing stopped (no more actions) and report it once.
fn stop(rule: &SpikeRule, firing: &mut ActiveFiring, reason: &str, steps: &mut Vec<Step>) {
    if firing.stopped {
        return;
    }
    firing.stopped = true;
    firing.queued.clear();
    firing.basis = None;
    let mut event = SpikeEvent::new(
        SpikeEventKind::Stopped,
        messages::stopped(firing.placed, rule.actions.len(), reason),
    );
    event.rule_id = Some(rule.id.clone());
    event.firing_id = Some(firing.firing.id.clone());
    steps.push(Step::Event(event));
}

impl ActiveFiring {
    fn awaiting_placement(&self) -> bool {
        self.orders
            .iter()
            .any(|order| order.pending == Pending::Placement)
    }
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
    firing: Option<ActiveFiring>,
}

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
    let up_crosses = up >= value && rule.trigger.direction != Direction::Down;
    let down_crosses = down >= value && rule.trigger.direction != Direction::Up;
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

fn direction_word(direction: Direction) -> &'static str {
    match direction {
        Direction::Up => "up",
        Direction::Down => "down",
        Direction::Either => "either way",
    }
}

pub struct SpikeEngine {
    host: String,
    account: String,
    rules: Vec<RuleState>,
    windows: BTreeMap<WindowKey, PriceWindow>,
    standing: Standing,
    settle_until: f64,
    settings_current: bool,
    next_id: u64,
    firing_seq: u64,
    /// Refusals already reported, so a re-read does not repeat them.
    reported: BTreeSet<(Option<String>, String)>,
}

impl SpikeEngine {
    /// `host` names this host instance in the firings it claims; `account` is the account the
    /// engine runs (rules for other accounts are ignored).
    pub fn new(host: &str, account: &str) -> Self {
        Self {
            host: host.to_owned(),
            account: account.to_owned(),
            rules: Vec::new(),
            windows: BTreeMap::new(),
            standing: Standing::Pending,
            settle_until: f64::NEG_INFINITY,
            settings_current: false,
            next_id: 1,
            firing_seq: 0,
            reported: BTreeSet::new(),
        }
    }

    pub fn set_settings_current(&mut self, current: bool) {
        self.settings_current = current;
    }

    pub fn set_standing(&mut self, standing: Standing, takeover: bool, now: f64) {
        if standing == Standing::Holder && takeover {
            self.settle_until = now + TAKEOVER_SETTLE_MS;
        }
        self.standing = standing;
    }

    /// The stored rules (each parsed on its own) and the firing record. A rule that changed starts
    /// over; one disarmed or removed mid-firing sends nothing more and cancels its resting limits.
    pub fn configure(
        &mut self,
        rules: &[Value],
        firings: &Firings,
        view: &AccountView,
        _now: f64,
    ) -> Vec<Step> {
        let mut steps = Vec::new();
        let mut next: Vec<RuleState> = Vec::new();
        for parsed in parse_rules(rules) {
            let rule = match parsed {
                Ok(rule) if rule.account == self.account => rule,
                Ok(_) => continue,
                Err(refusal) => {
                    self.report_refusal(&refusal, &mut steps);
                    continue;
                }
            };
            if !view.markets.is_empty() && view.market(&rule.symbol).is_none() {
                self.report_refusal(
                    &RuleRefusal {
                        rule_id: Some(rule.id.clone()),
                        problem: RuleProblem::UnknownSymbol,
                    },
                    &mut steps,
                );
                continue;
            }
            let spent = rule.repeat == Repeat::Once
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
                    state.rule = rule;
                    state
                }
                Some(mut state) => {
                    // edited: a running firing stops, and the new rule must see a fresh edge
                    Self::stop_firing(&mut state, "the rule was changed", &mut steps);
                    RuleState {
                        crossed: true,
                        last_fired_at: state.last_fired_at,
                        spent,
                        firing: state.firing.take(),
                        rule,
                    }
                }
                None => RuleState {
                    crossed: true,
                    last_fired_at: None,
                    spent,
                    firing: None,
                    rule,
                },
            };
            next.push(state);
        }
        for mut removed in std::mem::take(&mut self.rules) {
            Self::stop_firing(&mut removed, "the rule was removed", &mut steps);
            if removed.firing.is_some() {
                // keep it until its resting limits are cancelled, but disarmed
                removed.rule.armed = false;
                next.push(removed);
            }
        }
        for state in &mut next {
            if !state.rule.armed {
                Self::stop_firing(state, "the rule was disarmed", &mut steps);
            }
        }
        self.rules = next;
        // a new or edited rule takes the crossing state of the window as it stands, so arming
        // during a move needs that move to fall back before it can fire
        for index in 0..self.rules.len() {
            let key = window_key(&self.rules[index].rule);
            if !self.windows.contains_key(&key) {
                self.windows.insert(
                    key.clone(),
                    PriceWindow::new(self.rules[index].rule.trigger.window_ms),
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
        steps
    }

    fn report_refusal(&mut self, refusal: &RuleRefusal, steps: &mut Vec<Step>) {
        let key = (refusal.rule_id.clone(), format!("{:?}", refusal.problem));
        if !self.reported.insert(key) {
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
    fn stop_firing(state: &mut RuleState, reason: &str, steps: &mut Vec<Step>) {
        let RuleState { rule, firing, .. } = state;
        let Some(active) = firing.as_mut() else {
            return;
        };
        if let FiringStage::Claiming { .. } = active.stage {
            // nothing was sent; a claim that lands later is ignored
            *firing = None;
            return;
        }
        stop(rule, active, reason, steps);
        for order in &mut active.orders {
            if let Pending::Resting {
                order_ids,
                sent,
                rest_ms,
                ..
            } = &order.pending
            {
                steps.push(Step::Cancel {
                    id: order.id,
                    order_ids: order_ids.clone(),
                });
                order.pending = Pending::Cancelling {
                    sent: *sent,
                    rest_ms: *rest_ms,
                };
            }
        }
        finish_if_done(state, steps);
    }

    /// A ticker row for `symbol` was delivered, with its last price (`None` when the row has none).
    pub fn observe(
        &mut self,
        symbol: &str,
        last: Option<f64>,
        _view: &AccountView,
        now: f64,
    ) -> Vec<Step> {
        let mut steps = Vec::new();
        let mut changed: BTreeSet<WindowKey> = BTreeSet::new();
        for (key, window) in self.windows.iter_mut().filter(|(key, _)| key.0 == symbol) {
            window.feed(now);
            window.evict(now);
            if let Some(price) = last
                && window.sample(now, price)
            {
                changed.insert(key.clone());
            }
        }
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
            let was_crossed = self.rules[index].crossed;
            self.rules[index].crossed = crossing.is_some();
            let Some(crossing) = crossing else { continue };
            if was_crossed || !changed.contains(&key) {
                continue;
            }
            self.on_crossing(index, crossing, now, &mut steps);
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
            return Err(NotFiredReason::Settling);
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

    fn on_crossing(&mut self, index: usize, crossing: Crossing, now: f64, steps: &mut Vec<Step>) {
        if self.rules[index].spent {
            return;
        }
        if let Err(reason) = self.eligibility(&self.rules[index], now) {
            let state = &self.rules[index];
            let mut event = SpikeEvent::new(
                SpikeEventKind::NotFired,
                messages::not_fired(&state.rule.symbol, reason.text()),
            );
            event.rule_id = Some(state.rule.id.clone());
            event.crossing = Some(crossing);
            event.not_fired = Some(reason);
            steps.push(Step::Event(event));
            return;
        }
        self.firing_seq += 1;
        let state = &mut self.rules[index];
        let firing = Firing {
            id: format!("{}:{}:{}", self.host, state.rule.id, self.firing_seq),
            rule_id: state.rule.id.clone(),
            armed_at: state.rule.armed_at.unwrap_or_default(),
            host: self.host.clone(),
            repeat: state.rule.repeat,
            crossing,
        };
        steps.push(Step::Record(firing.clone()));
        state.last_fired_at = Some(now);
        state.firing = Some(ActiveFiring {
            firing,
            stage: FiringStage::Claiming {
                deadline: now + CLAIM_TIMEOUT_MS,
            },
            next_action: 0,
            queued: Vec::new(),
            orders: Vec::new(),
            placed: 0,
            stopped: false,
            basis: None,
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
        let Some(index) = self.claiming(firing_id) else {
            return steps;
        };
        match result {
            RecordResult::Landed => {
                let state = &mut self.rules[index];
                if state.rule.repeat == Repeat::Once {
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
                        direction_word(crossing.direction),
                        moved,
                        state.rule.trigger.window_ms / 1_000.0,
                        crossing.price,
                    ),
                );
                event.rule_id = Some(state.rule.id.clone());
                event.firing_id = Some(firing.firing.id.clone());
                event.crossing = Some(crossing);
                steps.push(Step::Event(event));
                self.advance(index, view, now, &mut steps);
            }
            RecordResult::ClaimedElsewhere => {
                let state = &mut self.rules[index];
                let firing = state.firing.take().expect("claiming");
                if state.rule.repeat == Repeat::Once {
                    state.spent = true;
                }
                let mut event = SpikeEvent::new(
                    SpikeEventKind::NotFired,
                    messages::not_fired(
                        &state.rule.symbol,
                        NotFiredReason::ClaimedElsewhere.text(),
                    ),
                );
                event.rule_id = Some(state.rule.id.clone());
                event.firing_id = Some(firing.firing.id);
                event.crossing = Some(firing.firing.crossing);
                event.not_fired = Some(NotFiredReason::ClaimedElsewhere);
                steps.push(Step::Event(event));
            }
            RecordResult::Failed => self.claim_failed(index, &mut steps),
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

    fn claim_failed(&mut self, index: usize, steps: &mut Vec<Step>) {
        let state = &mut self.rules[index];
        let firing = state.firing.take().expect("claiming");
        // nothing was sent, so the rule may fire on a later crossing
        state.last_fired_at = None;
        let mut event = SpikeEvent::new(SpikeEventKind::RecordFailed, messages::record_failed());
        event.rule_id = Some(state.rule.id.clone());
        event.firing_id = Some(firing.firing.id);
        event.crossing = Some(firing.firing.crossing);
        steps.push(Step::Event(event));
    }

    /// Plan and send the rule's next order, if nothing is awaiting a placement.
    fn advance(&mut self, index: usize, view: &AccountView, now: f64, steps: &mut Vec<Step>) {
        let settings_current = self.settings_current;
        loop {
            let RuleState { rule, firing, .. } = &mut self.rules[index];
            let Some(active) = firing.as_mut() else {
                return;
            };
            if !matches!(active.stage, FiringStage::Running)
                || active.stopped
                || active.awaiting_placement()
            {
                break;
            }
            if active.queued.is_empty() {
                if active.next_action >= rule.actions.len() {
                    break;
                }
                if !settings_current {
                    stop(rule, active, "settings are being refreshed", steps);
                    break;
                }
                let action_index = active.next_action;
                let spec = &rule.actions[action_index];
                if matches!(spec, SpikeActionSpec::Close { .. })
                    && let Some(basis) = &active.basis
                {
                    if positions_of(view, &rule.symbol) != basis.positions {
                        active.basis = None;
                    } else if basis.deadline.is_some_and(|deadline| now >= deadline) {
                        stop(rule, active, "the position did not update in time", steps);
                        break;
                    } else {
                        break;
                    }
                }
                active.next_action += 1;
                match plan(
                    spec,
                    &rule.symbol,
                    active.firing.crossing.price,
                    rule.trigger.window_ms,
                    view,
                ) {
                    Ok(mut orders) => {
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
            let action = active.queued.pop().expect("queued");
            let id = self.next_id;
            self.next_id += 1;
            if action.execution() == PlannedExecution::Market {
                active.basis = Some(PositionBasis {
                    order: id,
                    positions: positions_of(view, &rule.symbol),
                    deadline: None,
                });
            }
            active.orders.push(Order {
                id,
                action_index: active.next_action - 1,
                action: action.clone(),
                pending: Pending::Placement,
            });
            steps.push(Step::Send { id, action });
            break;
        }
        finish_if_done(&mut self.rules[index], steps);
    }

    /// The account's positions changed: a firing waiting to size a `close` moves on.
    pub fn on_account(&mut self, view: &AccountView, now: f64) -> Vec<Step> {
        let mut steps = Vec::new();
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
        let order = &mut firing.orders[order_index];
        let summary = messages::order_summary(&order.action);
        let requested = order.action.size();
        let mut events: Vec<(SpikeEventKind, RuntimeMessage)> = Vec::new();
        let mut placed_action = false;
        let mut unknown = false;
        let mut done = false;
        match (&order.pending, result) {
            (Pending::Placement, ActionResult::Placed { order_ids, sent }) => {
                placed_action = true;
                if sent + 1e-12 < requested {
                    events.push((
                        SpikeEventKind::SizedDown,
                        messages::sized(&summary, requested, sent),
                    ));
                }
                match order.action.execution() {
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
            (Pending::Placement, ActionResult::ChaseStarted { .. }) => {
                placed_action = true;
                events.push((SpikeEventKind::Chasing, messages::chasing(&summary)));
                order.pending = Pending::Chasing;
            }
            (Pending::Placement, ActionResult::Ended { filled, .. }) => {
                // a market order the host reports as already filled
                placed_action = true;
                if filled + 1e-12 < requested {
                    events.push((
                        SpikeEventKind::SizedDown,
                        messages::sized(&summary, requested, filled),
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
            (_, ActionResult::Unknown { .. }) => {
                events.push((SpikeEventKind::Unknown, messages::unknown(&summary)));
                unknown = true;
                done = true;
            }
            (
                Pending::Resting { sent, rest_ms, .. } | Pending::Cancelling { sent, rest_ms },
                ActionResult::Ended { filled, .. },
            ) => {
                let (sent, rest_ms) = (*sent, *rest_ms);
                events.push(if filled + 1e-12 >= sent {
                    (SpikeEventKind::Filled, messages::filled(&summary))
                } else if filled > 0.0 {
                    (
                        SpikeEventKind::Partial,
                        messages::partial(&summary, filled, rest_ms / 1_000.0),
                    )
                } else {
                    (
                        SpikeEventKind::Expired,
                        messages::expired(&summary, rest_ms / 1_000.0),
                    )
                });
                done = true;
            }
            (Pending::Cancelling { .. }, ActionResult::Refused { .. }) => {
                // the cancel was refused while the order may still rest: not confirmed either way
                events.push((SpikeEventKind::Unknown, messages::unknown(&summary)));
                unknown = true;
                done = true;
            }
            (Pending::Chasing, ActionResult::Ended { filled, reason }) => {
                events.push((
                    SpikeEventKind::ChaseEnded,
                    messages::chase_ended(&summary, filled, reason.as_deref()),
                ));
                done = true;
            }
            _ => return steps,
        }
        let action_index = order.action_index;
        let order_action = order.action.clone();
        if done {
            firing.orders.remove(order_index);
        }
        if let Some(basis) = firing.basis.as_mut()
            && basis.order == id
        {
            if placed_action {
                basis.deadline = Some(now + POSITION_WAIT_MS);
            } else {
                // refused or unknown: nothing to wait for
                firing.basis = None;
            }
        }
        if placed_action {
            firing.placed += 1;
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
            stop(
                &state.rule,
                firing,
                "an order's outcome is not confirmed",
                &mut steps,
            );
        }
        self.advance(index, view, now, &mut steps);
        steps
    }

    /// Time passes: claim timeouts and limit expiries.
    pub fn tick(&mut self, view: &AccountView, now: f64) -> Vec<Step> {
        let mut steps = Vec::new();
        for index in 0..self.rules.len() {
            let Some(firing) = self.rules[index].firing.as_mut() else {
                continue;
            };
            if let FiringStage::Claiming { deadline } = firing.stage {
                if now >= deadline {
                    self.claim_failed(index, &mut steps);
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
                        order_ids: order_ids.clone(),
                    });
                    order.pending = Pending::Cancelling {
                        sent: *sent,
                        rest_ms: *rest_ms,
                    };
                }
            }
        }
        for window in self.windows.values_mut() {
            window.evict(now);
        }
        for index in 0..self.rules.len() {
            self.advance(index, view, now, &mut steps);
        }
        steps
    }

    pub fn next_wake(&self) -> Option<f64> {
        self.rules
            .iter()
            .filter_map(|state| state.firing.as_ref())
            .flat_map(|firing| {
                let claim = match firing.stage {
                    FiringStage::Claiming { deadline } => Some(deadline),
                    FiringStage::Running => None,
                };
                let basis = firing.basis.as_ref().and_then(|basis| basis.deadline);
                claim
                    .into_iter()
                    .chain(basis)
                    .chain(
                        firing
                            .orders
                            .iter()
                            .filter_map(|order| match order.pending {
                                Pending::Resting { expires_at, .. } => Some(expires_at),
                                _ => None,
                            }),
                    )
            })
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

    /// Whether any firing is still running (claims, placements, resting limits or chases).
    pub fn busy(&self) -> bool {
        self.rules.iter().any(|state| state.firing.is_some())
    }
}

/// Same trigger, actions and arming: a re-read of an unchanged rule (its name or `updatedAt` may
/// differ) keeps its state.
fn same_run(a: &SpikeRule, b: &SpikeRule) -> bool {
    a.symbol == b.symbol
        && a.armed == b.armed
        && a.armed_at == b.armed_at
        && a.trigger == b.trigger
        && a.repeat == b.repeat
        && a.actions == b.actions
}

fn finish_if_done(state: &mut RuleState, steps: &mut Vec<Step>) {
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
            messages::done(firing.placed, state.rule.actions.len()),
        );
        event.rule_id = Some(state.rule.id.clone());
        event.firing_id = Some(firing.firing.id);
        steps.push(Step::Event(event));
    }
}
