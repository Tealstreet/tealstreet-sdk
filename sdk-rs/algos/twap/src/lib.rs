//! TWAP for the native exchange server: a port of the TS worker's
//! `TwapHandler`, `TwapInstance`, `TwapManager` and `TwapPostprocessor`.
//!
//! The crate owns no clock, timer, socket or engine handle. A host drives one
//! [`TwapBook`] per account: it passes `twap:*` ops to [`TwapBook::handle`],
//! wakes the book at [`TwapBook::wake_at`], reports slice placements back with
//! [`TwapBook::placement_settled`], and executes the returned [`TwapEffect`]s
//! against the engine and the hosted protocol.

mod amend;
pub mod factory;
mod instance;
mod math;
#[cfg(not(target_arch = "wasm32"))]
mod refusal;
mod types;
mod validate;

pub use validate::{MAX_ORDERS_COUNT, MAX_TWAPS_PER_ACCOUNT, RETIRED_IDS_KEPT, SCHEDULE_GRACE_MS};

pub use amend::{TwapAmendment, TwapUpdate};
pub use instance::TwapInstance;
#[cfg(not(target_arch = "wasm32"))]
pub use refusal::RefusalMarket;
pub use types::{
    InFlightSlice, LimitSlice, OrderSide, PersistedTwap, SliceAction, TwapOptions, TwapOrigin,
    TwapOwner, TwapState, TwapStatus,
};

use std::collections::{HashSet, VecDeque};

use serde_json::{Map, Value};

/// Clock, entropy and ids the host provides; tests substitute fixed values.
pub trait TwapEnv {
    /// Epoch milliseconds (`Date.now()`).
    fn now_ms(&self) -> f64;
    /// A uniform draw in `[0, 1)` (`Math.random()`).
    fn random_unit(&mut self) -> f64;
    /// A fresh TWAP or chaser id (`nanoid()`).
    fn new_id(&mut self) -> String;
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct TickerQuote {
    pub bid: Option<f64>,
    pub ask: Option<f64>,
    pub last: Option<f64>,
}

/// A chaser's progress as the chaser runtime reports it.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct ChaserProgress {
    pub remaining_size: f64,
    pub stopped: bool,
    /// Finished: its cancel has settled and its remainder is final.
    pub ended: bool,
    /// A placement or cancellation has not proved whether an order remains open, or how much
    /// of one filled: `remaining_size` must not be placed again.
    pub order_may_be_open: bool,
    /// It stopped because the account's setup refuses every order.
    pub account_refused: bool,
}

/// Read-only views of the engine store and the chaser runtime.
pub trait TwapMarketView {
    fn ticker(&self, symbol: &str) -> Option<TickerQuote>;
    /// The stored ticker is too old to quote from (`AlgoStore::is_stale`).
    #[cfg(feature = "ticker-interest")]
    fn is_stale(&self, _symbol: &str) -> bool {
        false
    }
    /// The account's live updates are missing, and this side could open
    /// (`AlgoStore::opens_without_updates`).
    #[cfg(not(target_arch = "wasm32"))]
    fn opens_without_updates(&self, _symbol: &str, _side: OrderSide) -> bool {
        false
    }
    /// The stored price may be old, and this side could open (`AlgoStore::opens_on_old_price`).
    #[cfg(not(target_arch = "wasm32"))]
    fn opens_on_old_price(&self, _symbol: &str, _side: OrderSide) -> bool {
        false
    }
    /// `None` once the chaser runtime has dropped the chaser.
    fn chaser(&self, chaser_id: &str) -> Option<ChaserProgress>;
    /// Start a slice's chaser. Asked, not an effect: the slice's count and the
    /// state that reports it depend on a refusal.
    fn start_chaser(&self, request: &ChaserRequest) -> Result<(), String>;
    /// A caller id the venue honors on `request` (`mintClientOrderId`), or `None`.
    fn client_order_id(&self, _request: &TwapOrderRequest) -> Option<String> {
        None
    }
    /// The venue's `(amount step, minimum)` for a `kind` order, in order units, as
    /// the engine refuses below them (`AlgoStore::order_minimums`). Slices are
    /// floored to the step (a slice the venue would round up overfills), and a start
    /// is refused when a slice is below the larger of the two (AGT-286). One lookup
    /// for both: a second market read costs every venue's wasm budget.
    /// The minimum includes the venue's minimum order value at the current price,
    /// which most venues do not hold a `reduce_only` slice to (TEAL-121).
    fn amount_rules(
        &self,
        _symbol: &str,
        _kind: OrderKind,
        _reduce_only: bool,
        _slices: u32,
    ) -> Option<(f64, f64)> {
        None
    }
    /// What a native start refusal says the amounts are worth; without it, amounts only.
    #[cfg(not(target_arch = "wasm32"))]
    fn refusal_market(&self, _symbol: &str, _kind: OrderKind) -> Option<RefusalMarket> {
        None
    }
    /// The symbol is an option market (`AlgoStore::is_option`): a TWAP neither
    /// starts nor restores on it (TEAL-426).
    #[cfg(feature = "options")]
    fn is_option(&self, _symbol: &str) -> bool {
        false
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OrderKind {
    Limit,
    Market,
}

#[derive(Clone, Debug, PartialEq)]
pub struct TwapOrderRequest {
    pub symbol: String,
    pub side: OrderSide,
    pub kind: OrderKind,
    pub price: Option<f64>,
    pub amount: f64,
    pub reduce_only: bool,
    /// The caller id a direct slice carries, so a restore can look it up.
    pub client_order_id: Option<String>,
}

/// Why a slice placement failed, and whether that proves no order exists.
pub type SliceFailure = safe_cex_engine::error::VenueError;

fn unknown_outcome(mut error: SliceFailure) -> SliceFailure {
    error.message =
        "We couldn’t confirm this change. Check your open orders before trying again.".to_owned();
    error.outcome = Some(safe_cex_engine::error::Outcome::Unknown);
    error
}

fn has_unknown_outcome(error: &SliceFailure) -> bool {
    use safe_cex_engine::write_plan::ElementResult;
    error.outcome == Some(safe_cex_engine::error::Outcome::Unknown)
        || error.elements.as_ref().is_some_and(|rows| {
            rows.iter().any(|row| match &row.result {
                ElementResult::Unknown { .. } => true,
                ElementResult::NotSent { error: Some(error) } => has_unknown_outcome(error),
                _ => false,
            })
        })
}

// A fully known native journal can omit the aggregate outcome after partial success.
// Actual Unknown facts take precedence over aggregate refusal hints.
fn known_refusal(error: &SliceFailure) -> bool {
    !has_unknown_outcome(error)
        && (matches!(
            error.outcome,
            Some(
                safe_cex_engine::error::Outcome::NotSent
                    | safe_cex_engine::error::Outcome::Rejected
            )
        ) || error.elements.as_ref().is_some_and(|rows| !rows.is_empty()))
}

/// Nothing of this refused slice can have reached the exchange.
fn surely_unsent(error: &SliceFailure) -> bool {
    use safe_cex_engine::write_plan::ElementResult;
    error.outcome == Some(safe_cex_engine::error::Outcome::NotSent)
        && retained_order_ids(error).is_empty()
        && (error.elements.as_ref()).is_none_or(|rows| {
            (rows.iter()).all(|row| matches!(row.result, ElementResult::NotSent { .. }))
        })
}

fn retained_order_ids(error: &SliceFailure) -> Vec<String> {
    use safe_cex_engine::write_plan::ElementResult;
    let mut ids = error
        .partial
        .as_ref()
        .map_or_else(Vec::new, |partial| partial.order_ids.clone());
    if let Some(rows) = &error.elements {
        for row in rows.iter() {
            let row_ids = match &row.result {
                ElementResult::Placed { order_ids } => order_ids.clone(),
                ElementResult::Unknown { error }
                | ElementResult::NotSent { error: Some(error) } => retained_order_ids(error),
                _ => Vec::new(),
            };
            for id in row_ids {
                if !ids.contains(&id) {
                    ids.push(id);
                }
            }
        }
    }
    ids
}

/// `buy 0.001 at 49900 (order o1)`, for each slice: enough to find it among open orders.
pub fn describe_slices(side: OrderSide, slices: &[LimitSlice]) -> String {
    let side = match side {
        OrderSide::Buy => "buy",
        OrderSide::Sell => "sell",
    };
    slices
        .iter()
        .map(|slice| {
            let at = if slice.price > 0.0 {
                format!(" at {}", slice.price)
            } else {
                String::new()
            };
            format!(
                "{side} {}{at} (order {})",
                slice.size,
                slice.order_ids.join(", ")
            )
        })
        .collect::<Vec<_>>()
        .join("; ")
}

/// The chaser a `useChaserOrders` slice starts, with the id TWAP tracks it by.
#[derive(Clone, Debug, PartialEq)]
pub struct ChaserRequest {
    pub id: String,
    pub symbol: String,
    pub size: f64,
    pub side: OrderSide,
    pub max_attempts: u32,
    pub reduce_only: bool,
    pub delay: f64,
    /// The TWAP this slice belongs to.
    pub twap_id: String,
}

#[derive(Clone, Debug, PartialEq)]
pub enum TwapEffect {
    Outcome {
        twap_id: String,
        error: Box<safe_cex_engine::error::VenueError>,
    },
    /// Halt a child chaser without canceling or replacing its resting order.
    HaltChaser { chaser_id: String },
    /// Place through the engine. With a `settle_token`, report the outcome to
    /// [`TwapBook::placement_settled`]; without one report it to [`TwapBook::remainder_settled`].
    PlaceOrder {
        twap_id: String,
        settle_token: Option<u64>,
        element_index: usize,
        request: TwapOrderRequest,
    },
    /// A limit slice is due and its stored price is old: read it, then report to
    /// `TwapBook::price_read`. The slice stays scheduled until then.
    #[cfg(feature = "ticker-interest")]
    ReadPrice {
        twap_id: String,
        read: u64,
        symbol: String,
    },
    /// Stop the chaser and cancel its open order.
    RemoveChaser { twap_id: String, chaser_id: String },
    /// The TWAP ended: cancel whatever of its direct limit slices still rests. A
    /// cancel that cannot be confirmed is told to the user, never sent again.
    CancelSlices {
        twap_id: String,
        symbol: String,
        side: OrderSide,
        slices: Vec<LimitSlice>,
    },
    /// A user-facing error log (`LogSeverity.Error`).
    Log { message: String },
    /// A user-facing warning.
    #[cfg(not(target_arch = "wasm32"))]
    Warn { message: String },
    /// Send `{ op: 'twap:stateUpdate', data }` to the account's clients.
    StateUpdate { data: Value },
    /// Host-side diagnostics the TS worker wrote to `console.error`.
    Diagnostic { message: String },
    /// A TWAP left `activeTWAPs` by its own end. Hosts send it as `twap:complete`: no
    /// Completed row is ever listed, so without it a normal end reads as a lost TWAP.
    Ended {
        twap_id: String,
        end: TwapEnd,
        orders_executed: u32,
        orders_count: u32,
    },
}

/// Why a TWAP ended on its own (`twap:complete`'s `end`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum TwapEnd {
    /// Every slice was handed off.
    Completed,
    /// The user's `twap:stop`.
    Stopped,
}

/// One account's TWAPs, in insertion order like the TS `Map`.
#[derive(Debug)]
pub struct TwapBook {
    #[cfg(not(target_arch = "wasm32"))]
    owner_id: Option<String>,
    /// The `accountName` every TWAP here must carry; `activeTWAPs` lists by it.
    account_name: String,
    owner: Option<TwapOwner>,
    legacy_restore: bool,
    entries: Vec<Entry>,
    /// Completed or stopped ids, oldest first, that a restore must not revive.
    retired: VecDeque<String>,
    retired_set: HashSet<String>,
}

#[derive(Debug)]
struct Entry {
    instance: TwapInstance,
    owner_id: Option<String>,
    owner_generation: Option<u64>,
    /// False once removed from the TS manager; the entry lingers only while
    /// in-flight placements or slice timeouts can still act.
    managed: bool,
}

impl TwapBook {
    /// Unbound books can start new TWAPs but cannot adopt persisted rows.
    pub fn new(account_name: impl Into<String>) -> Self {
        Self {
            #[cfg(not(target_arch = "wasm32"))]
            owner_id: None,
            account_name: account_name.into(),
            owner: None,
            legacy_restore: false,
            entries: Vec::new(),
            retired: VecDeque::new(),
            retired_set: HashSet::new(),
        }
    }

    /// Bind restore authority at construction, never from a persisted row.
    pub fn with_owner(account_name: impl Into<String>, owner: TwapOwner) -> Self {
        Self {
            owner: Some(owner),
            ..Self::new(account_name)
        }
    }

    /// Native identity books permit a label change only after matching both owner tags.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn new_with_owner(account_name: impl Into<String>, owner: TwapOwner) -> Self {
        Self {
            owner_id: Some(owner.owner_id.clone()),
            owner: Some(owner),
            ..Self::new(account_name)
        }
    }

    /// Interim WASM compatibility only: callers without an owner retain account-name checks.
    pub fn with_legacy_restore(account_name: impl Into<String>) -> Self {
        Self {
            legacy_restore: true,
            ..Self::new(account_name)
        }
    }

    /// A host binding changed: drop its pending schedule without relabelling saved rows.
    pub fn rebind_owner(&mut self, owner: Option<TwapOwner>) -> bool {
        if self.owner == owner {
            return false;
        }
        #[cfg(not(target_arch = "wasm32"))]
        if self.owner_id.is_some() {
            self.owner_id = owner.as_ref().map(|owner| owner.owner_id.clone());
        }
        self.owner = owner;
        self.legacy_restore = false;
        self.entries.clear();
        true
    }

    /// Apply one `twap:*` op from the hosted protocol.
    pub fn handle(
        &mut self,
        op: &str,
        data: &Value,
        env: &mut dyn TwapEnv,
        view: &dyn TwapMarketView,
    ) -> Vec<TwapEffect> {
        let mut effects = Vec::new();
        match op {
            "twap:amend" => match TwapAmendment::parse(data) {
                Ok(amendment) => {
                    let (result, amended) = self.amend(amendment, env, view);
                    effects.extend(amended);
                    if let Err(message) = result {
                        effects.push(TwapEffect::Log { message });
                    }
                }
                Err(message) => effects.push(TwapEffect::Log {
                    message: message.into(),
                }),
            },
            "twap:start" => match serde_json::from_value::<TwapOptions>(data.clone()) {
                Ok(options) => {
                    if let Err(message) = self.start_with(options, env, view, &mut effects) {
                        effects.push(TwapEffect::Log { message });
                    }
                }
                Err(error) => effects.push(TwapEffect::Diagnostic {
                    message: format!("twap:start options rejected: {error}"),
                }),
            },
            "twap:resume" => self.with_id(data, |instance| instance.resume(env)),
            "twap:cleanup" => self.with_id(data, TwapInstance::cleanup),
            "twap:pause" => self.with_id(data, TwapInstance::pause),
            "twap:stop" => self.with_id(data, TwapInstance::stop),
            "twap:state" => self.restore(data, env, view, &mut effects),
            _ => {}
        }
        self.settle(&mut effects);
        effects
    }

    /// `twap:start` for a typed caller (the exec `twap` command): the new id,
    /// or the refusal that `twap:start` would log.
    pub fn start(
        &mut self,
        options: TwapOptions,
        env: &mut dyn TwapEnv,
        view: &dyn TwapMarketView,
    ) -> (Result<String, String>, Vec<TwapEffect>) {
        let mut effects = Vec::new();
        let started = self.start_with(options, env, view, &mut effects);
        self.settle(&mut effects);
        (started, effects)
    }

    /// `twap:stop` for a typed caller; false when no running TWAP has `id`.
    pub fn stop(&mut self, id: &str) -> (bool, Vec<TwapEffect>) {
        let mut effects = Vec::new();
        let found = match self.managed_mut(id) {
            Some(instance) => {
                instance.stop();
                true
            }
            None => false,
        };
        self.settle(&mut effects);
        (found, effects)
    }

    pub fn amend(
        &mut self,
        amendment: TwapAmendment,
        env: &mut dyn TwapEnv,
        view: &dyn TwapMarketView,
    ) -> (Result<(), String>, Vec<TwapEffect>) {
        if let Err(message) = amendment.validate() {
            return (Err(message.into()), Vec::new());
        }
        let result = self
            .managed_mut(&amendment.id)
            .ok_or_else(|| {
                "TWAP job is not amendable: finished, stopping, unknown or missing".to_owned()
            })
            .and_then(|instance| instance.amend(&amendment.update, env, view));
        let mut effects = Vec::new();
        self.settle(&mut effects);
        (result, effects)
    }

    fn start_with(
        &mut self,
        options: TwapOptions,
        env: &mut dyn TwapEnv,
        view: &dyn TwapMarketView,
        effects: &mut Vec<TwapEffect>,
    ) -> Result<String, String> {
        #[cfg(feature = "options")]
        if view.is_option(options.symbol()) {
            return Err(safe_cex_algos::option_refusal("TWAP", options.symbol()));
        }
        validate::options(&options)
            .and_then(|()| self.owns_account(&options))
            .and_then(|()| self.has_capacity())
            .and_then(|()| validate::slice_minimum(&options, view))
            .map_err(|reason| format!("TWAP {} rejected: {reason}", options.symbol()))?;
        let id = env.new_id();
        let instance = TwapInstance::new(id.clone(), options, None, env);
        self.add(
            instance,
            self.owner.as_ref().map(|owner| owner.owner_id.clone()),
            self.owner.as_ref().map(|owner| owner.generation),
        );
        if let Some(instance) = self.managed_mut(&id) {
            instance.start(env, view, effects);
        }
        Ok(id)
    }

    /// Every limit slice order a TWAP here still holds, ended or not.
    pub fn limit_order_ids(&self) -> Vec<String> {
        self.entries
            .iter()
            .flat_map(|entry| entry.instance.current_order_ids())
            .collect()
    }

    /// Forget the slice orders `ended` proves terminal, and persist the change.
    pub fn forget_ended_orders(&mut self, ended: impl Fn(&str) -> bool) -> Vec<TwapEffect> {
        let mut effects = Vec::new();
        for entry in &mut self.entries {
            entry.instance.forget_ended(&ended);
        }
        self.settle(&mut effects);
        effects
    }

    /// Each managed TWAP's resting limit slices, for a report that cannot cancel them.
    pub fn resting_slices(&self) -> Vec<(String, OrderSide, Vec<LimitSlice>)> {
        self.managed_entries()
            .map(|entry| &entry.instance)
            .filter(|instance| !instance.state.limit_slices.is_empty())
            .map(|instance| {
                (
                    instance.options.symbol().to_owned(),
                    instance.options.side,
                    instance.state.limit_slices.clone(),
                )
            })
            .collect()
    }

    /// The managed TWAPs that have not completed.
    pub fn running_ids(&self) -> Vec<String> {
        self.managed_entries()
            .filter(|entry| entry.instance.state.status != TwapStatus::Completed)
            .map(|entry| entry.instance.id.clone())
            .collect()
    }

    /// `twap:stop` for every TWAP, as on account disposal.
    pub fn terminate_all(&mut self) -> Vec<TwapEffect> {
        let mut effects = Vec::new();
        for entry in self.entries.iter_mut().filter(|entry| entry.managed) {
            entry.instance.terminate();
        }
        self.settle(&mut effects);
        effects
    }

    /// Fire every timer due now across the account's TWAPs.
    pub fn wake(&mut self, env: &mut dyn TwapEnv, view: &dyn TwapMarketView) -> Vec<TwapEffect> {
        let mut effects = Vec::new();
        let now = env.now_ms();
        for entry in &mut self.entries {
            if entry.instance.wake_at().is_some_and(|due_at| due_at <= now) {
                entry.instance.wake(env, view, &mut effects);
            }
        }
        self.settle(&mut effects);
        effects
    }

    #[cfg(feature = "ticker-interest")]
    pub(crate) fn price_read(
        &mut self,
        twap_id: &str,
        read: u64,
        outcome: Result<(), String>,
        env: &mut dyn TwapEnv,
        view: &dyn TwapMarketView,
    ) -> Vec<TwapEffect> {
        let mut effects = Vec::new();
        let mut entries = self.entries.iter_mut();
        if let Some(entry) = entries.find(|entry| entry.instance.id == twap_id) {
            entry
                .instance
                .price_read(read, outcome, env, view, &mut effects);
        }
        self.settle(&mut effects);
        effects
    }

    pub fn placement_settled(
        &mut self,
        twap_id: &str,
        token: u64,
        outcome: Result<Vec<String>, SliceFailure>,
        env: &mut dyn TwapEnv,
    ) -> Vec<TwapEffect> {
        let mut effects = Vec::new();
        if let Some(entry) = self
            .entries
            .iter_mut()
            .find(|entry| entry.instance.id == twap_id)
        {
            entry
                .instance
                .placement_settled(token, outcome, env, &mut effects);
        }
        self.settle(&mut effects);
        effects
    }

    pub fn remainder_settled(
        &mut self,
        id: &str,
        index: usize,
        outcome: Result<Vec<String>, SliceFailure>,
    ) -> Vec<TwapEffect> {
        let mut effects = Vec::new();
        if let Some(entry) = self
            .entries
            .iter_mut()
            .find(|entry| entry.instance.id == id)
        {
            entry
                .instance
                .remainder_settled(index, outcome, &mut effects);
        }
        self.settle(&mut effects);
        effects
    }

    /// The earliest timer deadline across the account's TWAPs.
    pub fn wake_at(&self) -> Option<f64> {
        self.entries
            .iter()
            .filter_map(|entry| entry.instance.wake_at())
            .min_by(f64::total_cmp)
    }

    pub fn get(&self, id: &str) -> Option<&TwapInstance> {
        self.entries
            .iter()
            .find(|entry| entry.managed && entry.instance.id == id)
            .map(|entry| &entry.instance)
    }

    /// Every TWAP in the book: managed ones, and ended ones whose work is outstanding.
    pub fn entry_ids(&self) -> Vec<String> {
        self.entries
            .iter()
            .map(|entry| entry.instance.id.clone())
            .collect()
    }

    /// The TWAPs, ended ones included, whose slices can only reduce a position.
    #[cfg(not(target_arch = "wasm32"))]
    fn reduce_only_ids(&self) -> std::collections::HashSet<String> {
        self.entries
            .iter()
            .filter(|entry| entry.instance.options.reduce_only)
            .map(|entry| entry.instance.id.clone())
            .collect()
    }

    pub fn ids(&self) -> impl Iterator<Item = &str> {
        self.entries
            .iter()
            .filter(|entry| entry.managed)
            .map(|entry| entry.instance.id.as_str())
    }

    /// `TwapManager.serializeState`: the `twap:stateUpdate` payload clients persist.
    pub fn serialize_state(&self) -> Value {
        let mut result = Map::new();
        for entry in self.managed_entries() {
            let instance = &entry.instance;
            if instance.state.status != TwapStatus::Completed {
                let mut row =
                    serde_json::json!({ "options": instance.options, "state": instance.state });
                if let Some(owner_id) = &entry.owner_id {
                    row["ownerId"] = Value::String(owner_id.clone());
                }
                if let Some(generation) = entry.owner_generation {
                    row["ownerGeneration"] = Value::from(generation);
                }
                result.insert(instance.id.clone(), row);
            }
        }
        Value::Object(result)
    }

    /// `TwapPostprocessor`: the store's `activeTWAPs` for `account_name`.
    pub fn active_twaps(&self, account_name: &str) -> Vec<Value> {
        self.managed_entries()
            .map(|entry| &entry.instance)
            .filter(|instance| {
                !instance.options.active_market.is_null()
                    && instance.options.account_name == account_name
                    && instance.state.status != TwapStatus::Completed
            })
            .map(active_twap)
            .collect()
    }

    /// `TwapOrderEnrichmentPostprocessor`: the TWAP owning a direct limit order.
    pub fn order_owner(&self, account_name: &str, order_id: &str) -> Option<&str> {
        self.managed_entries()
            .map(|entry| &entry.instance)
            .filter(|instance| {
                !instance.options.active_market.is_null()
                    && instance.options.account_name == account_name
                    && instance.state.status != TwapStatus::Completed
            })
            .filter(|instance| instance.current_order_ids().iter().any(|id| id == order_id))
            .last()
            .map(|instance| instance.id.as_str())
    }

    /// A TWAP naming another account would trade here yet never be listed.
    fn owns_account(&self, options: &TwapOptions) -> Result<(), String> {
        if options.account_name != self.account_name {
            return Err(format!(
                "it names account {:?}, not {:?}",
                options.account_name, self.account_name
            ));
        }
        Ok(())
    }

    fn owns(&self, entry: &PersistedTwap) -> Result<(), String> {
        self.owns_account(&entry.options)?;
        if self.legacy_restore {
            return Ok(());
        }
        let Some(owner) = self
            .owner
            .as_ref()
            .filter(|owner| !owner.owner_id.is_empty())
        else {
            return Err("current TWAP owner is unavailable".into());
        };
        if entry.owner_id.as_deref() != Some(owner.owner_id.as_str())
            || entry.owner_generation != Some(owner.generation)
        {
            return Err("persisted TWAP owner or generation does not match".into());
        }
        Ok(())
    }

    fn has_capacity(&self) -> Result<(), String> {
        let running = self
            .managed_entries()
            .filter(|entry| entry.instance.state.status != TwapStatus::Completed)
            .count();
        if running >= validate::MAX_TWAPS_PER_ACCOUNT {
            return Err(format!(
                "at most {} TWAPs can run per account",
                validate::MAX_TWAPS_PER_ACCOUNT
            ));
        }
        Ok(())
    }

    fn retire(&mut self, id: String) {
        if !self.retired_set.insert(id.clone()) {
            return;
        }
        self.retired.push_back(id);
        if self.retired.len() > validate::RETIRED_IDS_KEPT
            && let Some(oldest) = self.retired.pop_front()
        {
            self.retired_set.remove(&oldest);
        }
    }

    fn managed_entries(&self) -> impl Iterator<Item = &Entry> {
        self.entries.iter().filter(|entry| entry.managed)
    }

    fn managed_mut(&mut self, id: &str) -> Option<&mut TwapInstance> {
        self.entries
            .iter_mut()
            .find(|entry| entry.managed && entry.instance.id == id)
            .map(|entry| &mut entry.instance)
    }

    fn with_id(&mut self, data: &Value, apply: impl FnOnce(&mut TwapInstance)) {
        if let Some(instance) = data.as_str().and_then(|id| self.managed_mut(id)) {
            apply(instance);
        }
    }

    /// `Map.set`: a known id keeps its position and takes the new instance.
    fn add(
        &mut self,
        instance: TwapInstance,
        owner_id: Option<String>,
        owner_generation: Option<u64>,
    ) {
        let entry = Entry {
            instance,
            owner_id,
            owner_generation,
            managed: true,
        };
        match self
            .entries
            .iter_mut()
            .find(|existing| existing.instance.id == entry.instance.id)
        {
            Some(existing) => *existing = entry,
            None => self.entries.push(entry),
        }
    }

    fn restore(
        &mut self,
        data: &Value,
        env: &mut dyn TwapEnv,
        #[cfg_attr(not(feature = "options"), allow(unused_variables))] view: &dyn TwapMarketView,
        effects: &mut Vec<TwapEffect>,
    ) {
        let Some(persisted) = data.as_array() else {
            effects.push(TwapEffect::Diagnostic {
                message: "twap:state expects an array".to_owned(),
            });
            return;
        };
        for value in persisted {
            // TS restores inside one try: the first bad entry ends the restore.
            let entry = match serde_json::from_value::<PersistedTwap>(value.clone()) {
                Ok(entry) => entry,
                Err(error) => {
                    effects.push(TwapEffect::Diagnostic {
                        message: format!("twap:state entry rejected: {error}"),
                    });
                    return;
                }
            };
            #[cfg(not(target_arch = "wasm32"))]
            let entry = {
                let mut entry = entry;
                if self.owner_id.is_some() && entry.owner_id != self.owner_id {
                    effects.push(TwapEffect::Log {
                        message: format!(
                            "TWAP {} not restored: persisted TWAP owner or generation does not match{}",
                            entry.options.symbol(),
                            still_open(&entry)
                        ),
                    });
                    continue;
                }
                if self.owner_id.is_some() {
                    if entry.state.account_name != entry.options.account_name {
                        effects.push(TwapEffect::Log {
                            message:
                                "TWAP not restored: state names another account than its options"
                                    .into(),
                        });
                        continue;
                    }
                    entry.options.account_name = self.account_name.clone();
                    entry.state.account_name = self.account_name.clone();
                }
                entry
            };
            // Another holder already restored or started it: one TWAP per id.
            if self
                .entries
                .iter()
                .any(|known| known.instance.id == entry.id)
            {
                continue;
            }
            if self.retired_set.contains(&entry.id) {
                effects.push(TwapEffect::Diagnostic {
                    message: format!("TWAP {} not restored: it already finished", entry.id),
                });
                continue;
            }
            #[cfg(feature = "options")]
            if view.is_option(entry.options.symbol()) {
                effects.push(TwapEffect::Log {
                    message: format!(
                        "TWAP {} not restored: {}{}",
                        entry.options.symbol(),
                        safe_cex_algos::option_refusal("TWAP", entry.options.symbol()),
                        still_open(&entry)
                    ),
                });
                continue;
            }
            if let Err(reason) = validate::restored(&entry.options, &entry.state, env.now_ms())
                .and_then(|()| self.owns(&entry))
                .and_then(|()| self.has_capacity())
            {
                effects.push(TwapEffect::Log {
                    message: format!(
                        "TWAP {} not restored: {reason}{}",
                        entry.options.symbol(),
                        still_open(&entry)
                    ),
                });
                continue;
            }
            let running = entry.state.status == TwapStatus::Running;
            let id = entry.id.clone();
            self.add(
                TwapInstance::new(entry.id, entry.options, Some(entry.state), env),
                entry.owner_id,
                entry.owner_generation,
            );
            if let Some(instance) = self.managed_mut(&id) {
                // Persisted at once, so the host sees which rows it adopted.
                instance.mark_state_changed();
                // A host that looks the slice up settles it before restoring.
                instance.count_unconfirmed_in_flight(effects);
                if running {
                    instance.pause();
                    instance.resume(env);
                }
            }
        }
    }

    /// Drop completed TWAPs from the manager, retire drained entries, and emit
    /// one state update when any state changed.
    fn settle(&mut self, effects: &mut Vec<TwapEffect>) {
        let mut changed = false;
        let mut finished = Vec::new();
        for entry in &mut self.entries {
            changed |= entry.instance.take_state_changed();
            if entry.managed && entry.instance.state.status == TwapStatus::Completed {
                entry.managed = false;
                finished.push(entry.instance.id.clone());
                entry.instance.release_slices(effects);
                if let Some(end) = entry.instance.end() {
                    effects.push(TwapEffect::Ended {
                        twap_id: entry.instance.id.clone(),
                        end,
                        orders_executed: entry.instance.state.orders_executed,
                        orders_count: entry.instance.state.orders_count,
                    });
                }
            }
        }
        for id in finished {
            self.retire(id);
        }
        self.entries
            .retain(|entry| entry.managed || entry.instance.has_outstanding_work());
        if changed {
            effects.push(TwapEffect::StateUpdate {
                data: self.serialize_state(),
            });
        }
    }
}

/// How long a limit-slice cancel may go unanswered before it is reported unconfirmed.
/// Under the hosts' 10 s shutdown deadline, so disposal still names the slices.
pub const CANCEL_BOUND_MS: u64 = 8_000;

/// A row that is not restored leaves its limit slices to the user: name them.
fn still_open(entry: &PersistedTwap) -> String {
    if entry.state.limit_slices.is_empty() {
        return String::new();
    }
    format!(
        ". Its limit orders are still open: {}",
        describe_slices(entry.options.side, &entry.state.limit_slices)
    )
}

fn active_twap(instance: &TwapInstance) -> Value {
    let mut object = Map::new();
    object.insert("id".to_owned(), Value::String(instance.id.clone()));
    for source in [
        serde_json::to_value(&instance.options),
        serde_json::to_value(&instance.state),
    ] {
        if let Ok(Value::Object(fields)) = source {
            object.extend(fields);
        }
    }
    object.insert(
        "currentOrderIds".to_owned(),
        Value::from(instance.current_order_ids()),
    );
    let size = match instance.options.side {
        OrderSide::Sell => -instance.options.size,
        OrderSide::Buy => instance.options.size,
    };
    object.insert(
        "size".to_owned(),
        serde_json::to_value(size).unwrap_or(Value::Null),
    );
    let symbol = match instance.options.symbol() {
        "" => "Unknown",
        symbol => symbol,
    };
    object.insert("symbol".to_owned(), Value::String(symbol.to_owned()));
    Value::Object(object)
}
