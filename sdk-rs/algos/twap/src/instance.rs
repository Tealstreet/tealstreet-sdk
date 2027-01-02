//! `TwapInstance.ts` as a clock-driven state machine: timers are deadlines the
//! host wakes on, and engine work leaves as [`TwapEffect`]s.

use crate::math::{add, lodash_random, multiply, subtract};
use crate::types::{
    InFlightSlice, LimitSlice, OrderSide, SliceAction, TwapOptions, TwapOrigin, TwapState,
    TwapStatus,
};
use crate::{
    ChaserRequest, OrderKind, SliceFailure, TwapEffect, TwapEnd, TwapEnv, TwapMarketView,
    TwapOrderRequest,
};
use safe_cex_engine::error::{ErrorCause, Outcome, VenueError};
use safe_cex_engine::write_plan::{AppliedEffect, Element, ElementResult, WritePlan};
use serde_json::Map;

/// The chaser a slice spawns gives up after this many reprices, as in TS.
const SLICE_CHASER_MAX_ATTEMPTS: u32 = 1000;
/// How often a timed-out slice looks whether its chase has settled.
const SLICE_SETTLE_POLL_MS: f64 = 250.0;
/// How often a due slice asks whether the account's live updates are back.
#[cfg(not(target_arch = "wasm32"))]
const UPDATES_POLL_MS: f64 = 1_000.0;
/// How long they may be missing before the trader is told (TEAL-1517).
#[cfg(not(target_arch = "wasm32"))]
const UPDATES_MISSING_MS: f64 = 30_000.0;

/// A slice's size on the market's step.
enum SliceSize {
    Whole(f64),
    /// Below one amount step: the venue would refuse it.
    BelowStep {
        size: f64,
        step: f64,
    },
}

/// A slice placement awaiting [`TwapInstance::placement_settled`].
#[derive(Clone, Debug)]
struct PendingSlice {
    schedule_revision: u64,
    token: u64,
    element_index: usize,
    size: f64,
    /// A direct limit slice's `(price, size)`: what lands of it rests on the book.
    limit: Option<(f64, f64)>,
    executed_before: u32,
    next_order_at: f64,
    wait_ms: f64,
}

#[derive(Clone, Debug)]
struct SliceTimeout {
    element_index: usize,
    due_at: f64,
    chaser_id: String,
    /// The chase was told to stop: its remainder goes to market once it has settled.
    market_when_settled: bool,
}

#[derive(Debug)]
pub struct TwapInstance {
    schedule_revision: u64,
    pub id: String,
    pub options: TwapOptions,
    pub state: TwapState,
    tracked_chaser_ids: Vec<String>,
    slice_due_at: Option<f64>,
    /// Since when a due slice waits for live updates, and how the trader who was told hears its end.
    #[cfg(not(target_arch = "wasm32"))]
    waits_for_updates: Option<(f64, Option<&'static str>)>,
    chaser_watch_at: Option<f64>,
    slice_timeouts: Vec<SliceTimeout>,
    pending: Vec<PendingSlice>,
    /// A timed-out chase's remainder sent to market: its element and size.
    pending_remainders: Vec<(usize, f64)>,
    chaser_elements: Vec<usize>,
    next_token: u64,
    state_changed: bool,
    journal: WritePlan,
    terminal_unknown: Option<VenueError>,
    next_element_index: usize,
    elements_per_slice: usize,
    /// How it ended when that was its own doing: every slice handed off, or the user's stop.
    /// None for a halt or a disposal, which report themselves (or must not read as an end).
    end: Option<TwapEnd>,
    /// Definite slice refusals since the last placed slice; see [`REFUSALS_BEFORE_PAUSE`].
    consecutive_refusals: u32,
    /// The read a due slice waits on ([`TwapEffect::ReadPrice`]); any other's answer is late.
    #[cfg(feature = "ticker-interest")]
    awaiting_price: Option<u64>,
    #[cfg(feature = "ticker-interest")]
    price_reads: u64,
}

/// Definite refusals in a row that pause a running TWAP (AGT-286): a plan that cannot
/// place must not refuse, and toast, every remaining slice until it runs out.
pub const REFUSALS_BEFORE_PAUSE: u32 = 5;

impl TwapInstance {
    pub fn new(
        id: String,
        options: TwapOptions,
        state: Option<TwapState>,
        env: &mut dyn TwapEnv,
    ) -> Self {
        let state = state.unwrap_or_else(|| new_state(&options, env));
        let elements_per_slice = if options.use_chaser_orders
            && options.timeout_pct.is_some()
            && (options.timeout_action.unwrap_or(SliceAction::Market) == SliceAction::Market
                || options.fail_action.unwrap_or(SliceAction::Market) == SliceAction::Market)
        {
            2
        } else {
            1
        };
        let restored_in_flight = usize::from(state.in_flight.is_some());
        let elements = (0..state.orders_sizes.len() * elements_per_slice + restored_in_flight)
            .map(|index| Element {
                index,
                client_order_id: if index == 0 {
                    state
                        .in_flight
                        .as_ref()
                        .and_then(|flight| flight.client_order_id.clone())
                } else {
                    None
                },
                role: None,
            })
            .collect();
        Self {
            schedule_revision: 0,
            id,
            options,
            state,
            tracked_chaser_ids: Vec::new(),
            slice_due_at: None,
            #[cfg(not(target_arch = "wasm32"))]
            waits_for_updates: None,
            chaser_watch_at: None,
            slice_timeouts: Vec::new(),
            pending: Vec::new(),
            pending_remainders: Vec::new(),
            chaser_elements: Vec::new(),
            next_token: 0,
            state_changed: false,
            journal: WritePlan::new(elements),
            terminal_unknown: None,
            next_element_index: restored_in_flight,
            elements_per_slice,
            end: None,
            consecutive_refusals: 0,
            #[cfg(feature = "ticker-interest")]
            awaiting_price: None,
            #[cfg(feature = "ticker-interest")]
            price_reads: 0,
        }
    }

    fn record(&mut self, index: usize, result: ElementResult, effects: &mut Vec<TwapEffect>) {
        if let Err(error) = self.journal.record(index, result) {
            effects.push(TwapEffect::Diagnostic {
                message: format!("TWAP outcome journal: {error}"),
            });
        }
    }

    fn record_success(&mut self, index: usize, ids: &[String], effects: &mut Vec<TwapEffect>) {
        let result = if ids.is_empty() {
            ElementResult::Applied {
                effect: AppliedEffect::DeferredChild,
                target_order_id: None,
                position_key: None,
            }
        } else {
            ElementResult::Placed {
                order_ids: ids.to_vec(),
            }
        };
        self.record(index, result, effects);
    }

    fn halt_unknown(&mut self, index: usize, error: VenueError, effects: &mut Vec<TwapEffect>) {
        let error = crate::unknown_outcome(error);
        self.record(
            index,
            ElementResult::Unknown {
                error: Box::new(error.clone()),
            },
            effects,
        );
        self.terminate();
        for chaser_id in &self.tracked_chaser_ids {
            effects.push(TwapEffect::HaltChaser {
                chaser_id: chaser_id.clone(),
            });
        }
        effects.push(TwapEffect::Log {
            message: error.message.clone(),
        });
        // Its limit slices stay as they are; the user is told which they are.
        let slices = std::mem::take(&mut self.state.limit_slices);
        if !slices.is_empty() {
            effects.push(TwapEffect::Log {
                message: self.resting_message(&slices),
            });
        }
        self.terminal_unknown = Some(error);
        self.report_unknown(effects);
    }

    fn resting_message(&self, slices: &[LimitSlice]) -> String {
        format!(
            "TWAP {} stopped. Its limit orders are still open: {}.",
            self.options.symbol(),
            crate::describe_slices(self.options.side, slices)
        )
    }

    fn report_unknown(&self, effects: &mut Vec<TwapEffect>) {
        let Some(error) = self.terminal_unknown.clone() else {
            return;
        };
        let mut ids = Vec::new();
        for row in self.journal.outcomes() {
            let row_ids = match row.result {
                ElementResult::Placed { order_ids } => order_ids,
                ElementResult::Unknown { error }
                | ElementResult::NotSent { error: Some(error) } => {
                    crate::retained_order_ids(&error)
                }
                _ => Vec::new(),
            };
            for id in row_ids {
                if !ids.contains(&id) {
                    ids.push(id);
                }
            }
        }
        let error = self.journal.attach(error.partial_ids(&ids));
        effects.push(TwapEffect::Outcome {
            twap_id: self.id.clone(),
            error: Box::new(error),
        });
    }

    pub(crate) fn remainder_settled(
        &mut self,
        index: usize,
        result: Result<Vec<String>, SliceFailure>,
        effects: &mut Vec<TwapEffect>,
    ) {
        let size = (self.pending_remainders.iter())
            .position(|(pending, _)| *pending == index)
            .map(|at| self.pending_remainders.remove(at).1);
        match result {
            Ok(ids) => self.record_success(index, &ids, effects),
            Err(error) if crate::known_refusal(&error) => {
                effects.push(TwapEffect::Log {
                    message: format!(
                        "TWAP {} slice remainder failed: {}",
                        self.options.symbol(),
                        error.message
                    ),
                });
                self.record(
                    index,
                    ElementResult::NotSent {
                        error: Some(Box::new(error.clone())),
                    },
                    effects,
                );
                if error.cause_code == Some(ErrorCause::AccountSetup) {
                    if self.keep_refused(size.unwrap_or(0.0), &error, effects) {
                        // Its chase had counted as placed.
                        self.state.orders_executed = self.state.orders_executed.saturating_sub(1);
                    }
                    self.pause_refused(&error.message, effects);
                }
            }
            Err(error) => {
                self.halt_unknown(index, error, effects);
                return;
            }
        }
        self.report_unknown(effects);
    }

    /// Drop the orders `ended` proves terminal: a slice seen filled or cancelled is never
    /// cancelled or reported at the TWAP's end. True when any was dropped.
    pub(crate) fn forget_ended(&mut self, ended: &dyn Fn(&str) -> bool) -> bool {
        let before = self.current_order_ids().len();
        for slice in &mut self.state.limit_slices {
            slice.order_ids.retain(|id| !ended(id));
        }
        self.state
            .limit_slices
            .retain(|slice| !slice.order_ids.is_empty());
        let dropped = self.current_order_ids().len() != before;
        self.state_changed |= dropped;
        // Its last interval with every slice ended: nothing is left to place or cancel.
        let running = matches!(self.state.status, TwapStatus::Running | TwapStatus::Paused);
        if dropped
            && running
            && self.state.orders_sizes.is_empty()
            && self.state.in_flight.is_none()
            && self.state.limit_slices.is_empty()
        {
            self.complete();
        }
        dropped
    }

    /// Direct limit orders this TWAP placed (`currentOrderIds`).
    pub fn current_order_ids(&self) -> Vec<String> {
        self.state
            .limit_slices
            .iter()
            .flat_map(|slice| slice.order_ids.iter().cloned())
            .collect()
    }

    fn track_limit(&mut self, limit: Option<(f64, f64)>, order_ids: Vec<String>) {
        if let Some((price, size)) = limit.filter(|_| !order_ids.is_empty()) {
            self.state.limit_slices.push(LimitSlice {
                order_ids,
                price,
                size,
            });
            self.state_changed = true;
        }
    }

    /// The TWAP has ended: cancel its resting limit slices, unless an Unknown halted
    /// it, which issues no write (#3355) and has already named them to the user.
    pub(crate) fn release_slices(&mut self, effects: &mut Vec<TwapEffect>) {
        if self.terminal_unknown.is_some() || self.state.limit_slices.is_empty() {
            return;
        }
        effects.push(TwapEffect::CancelSlices {
            twap_id: self.id.clone(),
            symbol: self.options.symbol().to_owned(),
            side: self.options.side,
            slices: std::mem::take(&mut self.state.limit_slices),
        });
    }

    pub fn tracked_chaser_ids(&self) -> &[String] {
        &self.tracked_chaser_ids
    }

    /// The earliest timer deadline, if any timer is armed.
    pub fn wake_at(&self) -> Option<f64> {
        self.slice_timeouts
            .iter()
            .map(|timeout| timeout.due_at)
            .chain(self.slice_due_at)
            .chain(self.chaser_watch_at)
            .min_by(f64::total_cmp)
    }

    /// True while work started before completion can still produce effects.
    pub fn has_outstanding_work(&self) -> bool {
        !self.pending.is_empty() || !self.pending_remainders.is_empty() || self.wake_at().is_some()
    }

    pub(crate) fn mark_state_changed(&mut self) {
        self.state_changed = true;
    }

    pub(crate) fn take_state_changed(&mut self) -> bool {
        std::mem::take(&mut self.state_changed)
    }

    /// `size` floored to the market's step; the rest rides on the next slice.
    /// A slice below one step is a [`SliceSize::BelowStep`] and carries nothing:
    /// riding it on let sub-step slices pile into one last-slice order (AGT-144).
    fn whole_steps(&mut self, size: f64, view: &dyn TwapMarketView) -> SliceSize {
        let Some(step) = view
            .amount_rules(
                self.options.symbol(),
                self.options.slice_kind(),
                self.options.reduce_only,
                self.options.orders_count,
            )
            .map(|(step, _)| step)
            .filter(|step| step.is_finite() && *step > 0.0)
        else {
            return SliceSize::Whole(size);
        };
        let steps = (size / step + 1e-9).floor();
        if steps < 1.0 && size > 0.0 {
            return SliceSize::BelowStep { size, step };
        }
        let whole = multiply(steps, step);
        if let Some(next) = self.state.orders_sizes.first_mut() {
            *next = add(*next, subtract(size, whole));
        }
        SliceSize::Whole(whole)
    }

    /// Count a definite slice refusal; pause after [`REFUSALS_BEFORE_PAUSE`] in a row.
    fn note_refusal(&mut self, reason: &str, effects: &mut Vec<TwapEffect>) {
        self.consecutive_refusals += 1;
        if self.consecutive_refusals >= REFUSALS_BEFORE_PAUSE
            && self.state.status == TwapStatus::Running
        {
            self.consecutive_refusals = 0;
            self.pause();
            effects.push(TwapEffect::Log {
                message: format!(
                    "TWAP {} paused after 5 refused slices: {reason}",
                    self.options.symbol()
                ),
            });
        }
    }

    /// A setup that refuses this slice refuses every other one, so the first is enough.
    fn pause_refused(&mut self, reason: &str, effects: &mut Vec<TwapEffect>) {
        if self.state.status != TwapStatus::Running {
            return;
        }
        self.consecutive_refusals = 0;
        self.pause();
        effects.push(TwapEffect::Log {
            message: format!("TWAP {} paused: {reason}", self.options.symbol()),
        });
    }

    fn set_status(&mut self, status: TwapStatus) {
        self.state.status = status;
        self.state_changed = true;
    }

    fn slice_interval_ms(&self) -> f64 {
        self.options.duration / f64::from(self.options.orders_count) * 60.0 * 1000.0
    }

    pub(crate) fn amend(
        &mut self,
        update: &crate::TwapUpdate,
        env: &dyn TwapEnv,
        view: &dyn TwapMarketView,
    ) -> Result<(), String> {
        if !matches!(self.state.status, TwapStatus::Running | TwapStatus::Paused)
            || self.terminal_unknown.is_some()
            || self.state.orders_sizes.is_empty()
            || self.tracked_chaser_ids.iter().any(|id| {
                view.chaser(id)
                    .is_some_and(|progress| progress.order_may_be_open)
            })
        {
            return Err("TWAP job is not amendable: finished, stopping, unknown or missing".into());
        }
        let interval = update
            .interval_ms
            .unwrap_or_else(|| self.slice_interval_ms());
        let remaining = update
            .remaining_slices
            .unwrap_or(self.state.orders_sizes.len() as u32);
        let issued = self.state.orders_count - self.state.orders_sizes.len() as u32;
        let total = issued
            .checked_add(remaining)
            .filter(|total| *total <= crate::MAX_ORDERS_COUNT)
            .ok_or("Invalid TWAP amendment: total slice count exceeds its bound")?;
        let next_at = env.now_ms() + interval;
        let duration = interval * f64::from(total) / 60_000.0;
        let quantity: f64 = self.state.orders_sizes.iter().sum();
        if !(interval.is_finite()
            && interval > 0.0
            && next_at.is_finite()
            && next_at <= 9_007_199_254_740_991.0
            && duration.is_finite()
            && duration > 0.0
            && remaining > 0
            && quantity.is_finite()
            && quantity > 0.0)
        {
            return Err("Invalid TWAP amendment".into());
        }
        // Only a changed interval re-anchors the schedule; a slice-count edit keeps it.
        let reschedule = update.interval_ms.is_some();
        let revision = if reschedule {
            self.schedule_revision
                .checked_add(1)
                .ok_or("TWAP job is not amendable")?
        } else {
            self.schedule_revision
        };
        let mut sizes = self.state.orders_sizes.clone();
        if update.remaining_slices.is_some() {
            sizes = vec![quantity / f64::from(remaining); remaining as usize];
            let residue = quantity - sizes.iter().sum::<f64>();
            *sizes.last_mut().ok_or("Invalid TWAP amendment")? += residue;
            if sizes.iter().any(|size| !size.is_finite() || *size <= 0.0) {
                return Err("Invalid TWAP amendment".into());
            }
        }
        self.reissue_journal(sizes.len())
            .map_err(|_| "Invalid TWAP amendment: issued journal differs")?;
        self.state.orders_sizes = sizes;
        self.state.orders_count = total;
        self.options.orders_count = total;
        self.options.duration = duration;
        self.schedule_revision = revision;
        if reschedule && self.pending.is_empty() {
            self.state.next_order_at = next_at;
            self.slice_due_at = (self.state.status == TwapStatus::Running).then_some(next_at);
        }
        self.state_changed = true;
        Ok(())
    }

    /// Retains every issued child and result; only the unissued reporting slots change.
    fn reissue_journal(&mut self, slices: usize) -> Result<(), String> {
        let past: Vec<_> = self
            .journal
            .outcomes()
            .into_iter()
            .filter(|row| row.element.index < self.next_element_index)
            .collect();
        let mut elements: Vec<_> = past.iter().map(|row| row.element.clone()).collect();
        elements.extend(
            (self.next_element_index..self.next_element_index + slices * self.elements_per_slice)
                .map(|index| Element {
                    index,
                    client_order_id: None,
                    role: None,
                }),
        );
        let mut journal = WritePlan::new(elements);
        for row in past {
            journal
                .record(row.element.index, row.result)
                .map_err(|error| error.to_string())?;
        }
        self.journal = journal;
        Ok(())
    }

    /// Schedules what was refused before it was sent again, as the next slice.
    fn put_back(&mut self, size: f64, effects: &mut Vec<TwapEffect>) {
        self.state.orders_sizes.insert(0, size);
        self.state_changed = true;
        if let Err(error) = self.reissue_journal(self.state.orders_sizes.len()) {
            effects.push(TwapEffect::Diagnostic {
                message: format!("TWAP outcome journal: {error}"),
            });
        }
    }

    /// Puts a slice the account's setup refused back, unless part of it may have been sent.
    fn keep_refused(
        &mut self,
        size: f64,
        failure: &SliceFailure,
        effects: &mut Vec<TwapEffect>,
    ) -> bool {
        if self.state.status == TwapStatus::Completed || size.is_nan() || size <= 0.0 {
            return false;
        }
        if !crate::surely_unsent(failure) {
            effects.push(TwapEffect::Log {
                message: format!(
                    "TWAP {} may have sent part of the refused slice of {size}, so it won't send that slice again",
                    self.options.symbol()
                ),
            });
            return false;
        }
        self.put_back(size, effects);
        true
    }

    /// A chase the account's setup stopped has named the cause. Once it has ended its remainder is
    /// final and goes back, and a resume must not find it again.
    fn take_refused_chases(&mut self, view: &dyn TwapMarketView, effects: &mut Vec<TwapEffect>) {
        let mut found = false;
        // Backwards: the earliest slice is put back last, so it goes first.
        for at in (0..self.tracked_chaser_ids.len()).rev() {
            let id = &self.tracked_chaser_ids[at];
            let Some(chaser) =
                (view.chaser(id)).filter(|chaser| chaser.account_refused && chaser.ended)
            else {
                continue;
            };
            let id = self.tracked_chaser_ids.remove(at);
            self.chaser_elements.remove(at);
            found = true;
            if self.state.status == TwapStatus::Completed || chaser.remaining_size <= 0.0 {
                continue;
            }
            // Its timeout would send the same remainder to market.
            self.slice_timeouts
                .retain(|timeout| timeout.chaser_id != id);
            self.state.orders_executed = self.state.orders_executed.saturating_sub(1);
            self.put_back(chaser.remaining_size, effects);
        }
        if found {
            self.pause_refused("this account can't send orders", effects);
        }
    }

    pub fn start(
        &mut self,
        env: &mut dyn TwapEnv,
        view: &dyn TwapMarketView,
        effects: &mut Vec<TwapEffect>,
    ) {
        self.start_slice(None, env, view, effects);
    }

    /// `unread` is why the slice's price could not be read: it is then not sent.
    fn start_slice(
        &mut self,
        unread: Option<String>,
        env: &mut dyn TwapEnv,
        view: &dyn TwapMarketView,
        effects: &mut Vec<TwapEffect>,
    ) {
        if matches!(
            self.state.status,
            TwapStatus::Completed | TwapStatus::Paused
        ) {
            return;
        }
        // The last limit slices' interval is over (`finish_slice`).
        if self.state.status == TwapStatus::Running && self.state.orders_sizes.is_empty() {
            self.complete();
            self.report_shortfall(effects);
            return;
        }
        let now = env.now_ms();
        if self.state.status == TwapStatus::Idle {
            self.state.status = TwapStatus::Running;
            self.state.next_order_at = now;
            self.state.started_at = Some(now);
            self.state_changed = true;
        }
        // The first part too, which no timer wakes.
        #[cfg(not(target_arch = "wasm32"))]
        if self.waits_for_updates(now, view, effects) {
            self.slice_due_at = Some(now + UPDATES_POLL_MS);
            return;
        }
        // Read before the slice leaves the schedule: until then it is plainly unsent, for a
        // pause, a stop or a restore alike.
        #[cfg(feature = "ticker-interest")]
        {
            self.awaiting_price = None;
        }
        #[cfg(feature = "ticker-interest")]
        if unread.is_none()
            && self.options.use_limit_orders
            && !self.options.use_chaser_orders
            && view.is_stale(self.options.symbol())
        {
            self.price_reads += 1;
            self.awaiting_price = Some(self.price_reads);
            effects.push(TwapEffect::ReadPrice {
                twap_id: self.id.clone(),
                read: self.price_reads,
                symbol: self.options.symbol().to_owned(),
            });
            return;
        }
        let order_size =
            (!self.state.orders_sizes.is_empty()).then(|| self.state.orders_sizes.remove(0));
        let order_size = order_size.map(|size| self.whole_steps(size, view));
        let slice_number = self.state.orders_count as usize - self.state.orders_sizes.len();
        let randomness = self.options.randomness_percentage;
        let rand = multiply(
            lodash_random(-randomness, randomness, env.random_unit()),
            0.01,
        );
        let wait_ms = self.slice_interval_ms();
        let wait_ms = wait_ms + wait_ms * rand;
        let next_order_at = now + wait_ms;

        let executed_before = self.state.orders_executed;
        let element_index = self.next_element_index;
        self.next_element_index += self.elements_per_slice;
        // Legacy TS sends a sub-step slice and the venue refuses it: a definite
        // refusal for this slice that leaves later slices scheduled.
        let refusal = match (unread, &order_size) {
            (Some(reason), _) => Some((
                format!("TWAP {} slice failed: {reason}", self.options.symbol()),
                reason,
            )),
            (None, Some(SliceSize::BelowStep { size, step })) => Some((
                format!(
                    "TWAP {} slice {slice_number} of {} not sent: {size} is below the market's amount step of {step}",
                    self.options.symbol(),
                    self.state.orders_count,
                ),
                "below the market's amount step".to_owned(),
            )),
            _ => None,
        };
        if let Some((message, reason)) = refusal {
            self.record(
                element_index,
                ElementResult::NotSent {
                    error: Some(Box::new(
                        VenueError::new(message.clone()).outcome(Outcome::NotSent),
                    )),
                },
                effects,
            );
            effects.push(TwapEffect::Log { message });
            self.finish_slice(executed_before, next_order_at, wait_ms, now);
            self.report_shortfall(effects);
            self.note_refusal(&reason, effects);
            return;
        }
        let order_size = order_size.and_then(|size| match size {
            SliceSize::Whole(size) => Some(size),
            SliceSize::BelowStep { .. } => None,
        });
        // TS tests `if (orderSize)`: a zero or NaN slice places nothing.
        let Some(order_size) = order_size.filter(|size| *size != 0.0 && !size.is_nan()) else {
            self.finish_slice(executed_before, next_order_at, wait_ms, now);
            return;
        };

        if self.options.use_chaser_orders {
            let refused = self
                .start_slice_chaser(order_size, element_index, env, view, effects)
                .err();
            let started = refused.is_none();
            self.record(
                element_index,
                if started {
                    ElementResult::Applied {
                        effect: AppliedEffect::DeferredChild,
                        target_order_id: None,
                        position_key: None,
                    }
                } else {
                    ElementResult::NotSent {
                        error: Some(Box::new(
                            VenueError::new("chaser refused").outcome(Outcome::NotSent),
                        )),
                    }
                },
                effects,
            );
            self.finish_slice(
                executed_before + u32::from(started),
                next_order_at,
                wait_ms,
                now,
            );
            self.report_shortfall(effects);
            match refused {
                None => self.consecutive_refusals = 0,
                Some(reason) => self.note_refusal(&reason, effects),
            }
            return;
        }

        let symbol = self.options.symbol().to_owned();
        let price = if self.options.use_limit_orders {
            view.ticker(&symbol)
                .map_or(0.0, |ticker| match self.options.side {
                    OrderSide::Buy => truthy(ticker.bid).or(truthy(ticker.last)).unwrap_or(0.0),
                    OrderSide::Sell => truthy(ticker.ask).or(truthy(ticker.last)).unwrap_or(0.0),
                })
        } else {
            0.0
        };
        let priced = truthy(Some(price)).is_some();
        let token = self.next_token;
        self.next_token += 1;
        self.pending.push(PendingSlice {
            schedule_revision: self.schedule_revision,
            token,
            element_index,
            size: order_size,
            limit: priced.then_some((price, order_size)),
            executed_before,
            next_order_at,
            wait_ms,
        });
        let mut request = TwapOrderRequest {
            symbol,
            side: self.options.side,
            kind: if priced {
                OrderKind::Limit
            } else {
                OrderKind::Market
            },
            price: priced.then_some(price),
            amount: order_size,
            reduce_only: self.options.reduce_only,
            client_order_id: None,
        };
        request.client_order_id = view.client_order_id(&request);
        // Persisted before the order goes out: a host that dies before the slice
        // is counted leaves a restore something to look up instead of re-placing.
        self.state.in_flight = Some(InFlightSlice {
            size: order_size,
            client_order_id: request.client_order_id.clone(),
            price: request.price,
        });
        self.state_changed = true;
        self.record(
            element_index,
            ElementResult::Unknown {
                error: Box::new(crate::unknown_outcome(VenueError::new("pending child"))),
            },
            effects,
        );
        effects.push(TwapEffect::PlaceOrder {
            twap_id: self.id.clone(),
            settle_token: Some(token),
            element_index,
            request,
        });
    }

    /// A restored slice a previous host was placing when it died that the
    /// restoring host did not reconcile: counted, never placed again (TS
    /// `reconcileInFlight` when the order cannot be confirmed).
    pub(crate) fn count_unconfirmed_in_flight(&mut self, effects: &mut Vec<TwapEffect>) {
        let Some(in_flight) = self.state.in_flight.take() else {
            return;
        };
        self.state.orders_executed += 1;
        self.state_changed = true;
        self.halt_unknown(
            0,
            VenueError::new(format!("unconfirmed {} slice", in_flight.size)),
            effects,
        );
    }

    /// The answer to [`TwapEffect::ReadPrice`]. A TWAP paused, stopped or rescheduled
    /// meanwhile starts its slice from its own timer instead, which asks again if need be.
    #[cfg(feature = "ticker-interest")]
    pub(crate) fn price_read(
        &mut self,
        read: u64,
        outcome: Result<(), String>,
        env: &mut dyn TwapEnv,
        view: &dyn TwapMarketView,
        effects: &mut Vec<TwapEffect>,
    ) {
        let awaited = self.awaiting_price == Some(read);
        if awaited && self.state.status == TwapStatus::Running && self.slice_due_at.is_none() {
            self.start_slice(outcome.err(), env, view, effects);
        }
    }

    /// The engine's answer to a slice [`TwapEffect::PlaceOrder`]: the order ids,
    /// or the failure. Definite refusals continue without counting the slice;
    /// genuine uncertainty halts further writes for this TWAP.
    pub fn placement_settled(
        &mut self,
        token: u64,
        outcome: Result<Vec<String>, SliceFailure>,
        env: &mut dyn TwapEnv,
        effects: &mut Vec<TwapEffect>,
    ) {
        let Some(index) = self
            .pending
            .iter()
            .position(|pending| pending.token == token)
        else {
            return;
        };
        let pending = self.pending.remove(index);
        // `finish_slice` reports the cleared marker; a stopped TWAP is no longer persisted.
        if self.pending.is_empty() {
            self.state.in_flight = None;
        }
        let mut executed = pending.executed_before + 1;
        let mut refusal = None;
        match outcome {
            Ok(order_ids) => {
                self.consecutive_refusals = 0;
                self.record_success(pending.element_index, &order_ids, effects);
                self.track_limit(pending.limit, order_ids);
            }
            Err(failure) => {
                if !crate::known_refusal(&failure) {
                    self.state.orders_executed = executed;
                    // Its accepted part rests like any slice; halting names it.
                    self.track_limit(pending.limit, crate::retained_order_ids(&failure));
                    self.halt_unknown(pending.element_index, failure, effects);
                    return;
                }
                let placed_ids = crate::retained_order_ids(&failure);
                let placed_some = !placed_ids.is_empty();
                if !placed_some {
                    executed = pending.executed_before;
                }
                self.track_limit(pending.limit, placed_ids);
                self.record(
                    pending.element_index,
                    ElementResult::NotSent {
                        error: Some(Box::new(failure.clone())),
                    },
                    effects,
                );
                effects.push(TwapEffect::Log {
                    message: format!(
                        "TWAP {} slice failed: {}",
                        self.options.symbol(),
                        failure.message
                    ),
                });
                // A partial failure that placed orders is a placed slice, not a refusal.
                let setup = failure.cause_code == Some(ErrorCause::AccountSetup);
                if setup {
                    self.keep_refused(pending.size, &failure, effects);
                }
                if placed_some && !setup {
                    self.consecutive_refusals = 0;
                } else {
                    refusal = Some(failure);
                }
            }
        }
        // terminate() may have run while the placement was in flight: what
        // landed is past the end's cancel, so it is cancelled (or named) now.
        if self.state.status == TwapStatus::Completed {
            if self.terminal_unknown.is_some() && !self.state.limit_slices.is_empty() {
                let slices = std::mem::take(&mut self.state.limit_slices);
                effects.push(TwapEffect::Log {
                    message: self.resting_message(&slices),
                });
            }
            self.release_slices(effects);
            self.report_unknown(effects);
            return;
        }
        let now = env.now_ms();
        let (next_at, wait_ms) = if pending.schedule_revision == self.schedule_revision {
            (pending.next_order_at, pending.wait_ms)
        } else {
            let interval = self.slice_interval_ms();
            (now + interval, interval)
        };
        self.finish_slice(executed, next_at, wait_ms, now);
        self.report_shortfall(effects);
        if let Some(failure) = refusal {
            if failure.cause_code == Some(ErrorCause::AccountSetup) {
                self.pause_refused(&failure.message, effects);
            } else {
                self.note_refusal(&failure.message, effects);
            }
        }
    }

    /// `Completed` alone must not read as done: say how few slices were placed.
    fn report_shortfall(&self, effects: &mut Vec<TwapEffect>) {
        let state = &self.state;
        if state.status == TwapStatus::Completed && state.orders_executed < state.orders_count {
            effects.push(TwapEffect::Log {
                message: format!(
                    "TWAP {} ended with {} of {} slices placed",
                    self.options.symbol(),
                    state.orders_executed,
                    state.orders_count
                ),
            });
        }
    }

    fn finish_slice(&mut self, orders_executed: u32, next_order_at: f64, wait_ms: f64, now: f64) {
        self.state.orders_executed = orders_executed;
        self.state_changed = true;
        // Resting limit slices get one slice interval after the last placement settles
        // to fill; the wake then finds no slice left and completes.
        if self.state.orders_sizes.is_empty() {
            if self.state.limit_slices.is_empty() {
                self.complete();
                return;
            }
            // Saved as the timer's own deadline, so a restore waits the same interval.
            self.state.next_order_at = now + wait_ms;
        } else {
            self.state.next_order_at = next_order_at;
        }
        self.slice_due_at = Some(now + wait_ms);
    }

    fn complete(&mut self) {
        self.state.status = TwapStatus::Completed;
        self.end.get_or_insert(TwapEnd::Completed);
        self.slice_due_at = None;
        self.state_changed = true;
    }

    /// The chaser runtime's reason when it refused: nothing runs for this slice.
    fn start_slice_chaser(
        &mut self,
        size: f64,
        element_index: usize,
        env: &mut dyn TwapEnv,
        view: &dyn TwapMarketView,
        effects: &mut Vec<TwapEffect>,
    ) -> Result<(), String> {
        let chaser_id = env.new_id();
        let request = ChaserRequest {
            id: chaser_id.clone(),
            symbol: self.options.symbol().to_owned(),
            size,
            side: self.options.side,
            max_attempts: SLICE_CHASER_MAX_ATTEMPTS,
            reduce_only: self.options.reduce_only,
            delay: self.options.chaser_delay,
            twap_id: self.id.clone(),
        };
        if let Err(message) = view.start_chaser(&request) {
            effects.push(TwapEffect::Log {
                message: message.clone(),
            });
            return Err(message);
        }
        self.tracked_chaser_ids.push(chaser_id.clone());
        self.chaser_elements.push(element_index);
        self.chaser_watch_at = Some(env.now_ms() + SLICE_SETTLE_POLL_MS);
        // `twap chase` policy: settle the chaser at `timeoutPct%` of the slice.
        if self.options.timeout_pct.is_some() {
            let pct = self.options.timeout_pct.unwrap_or(50.0);
            let timeout_ms = (self.slice_interval_ms() * (pct / 100.0)).max(0.0);
            self.slice_timeouts.push(SliceTimeout {
                element_index: element_index + 1,
                due_at: env.now_ms() + timeout_ms,
                chaser_id,
                market_when_settled: false,
            });
        }
        Ok(())
    }

    fn fire_slice_timeout(
        &mut self,
        timeout: SliceTimeout,
        now: f64,
        view: &dyn TwapMarketView,
        effects: &mut Vec<TwapEffect>,
    ) {
        let chaser = view.chaser(&timeout.chaser_id);
        if chaser.is_some_and(|chaser| chaser.order_may_be_open) {
            self.halt_unknown(
                timeout.element_index.saturating_sub(1),
                VenueError::new("The chase order’s result wasn’t confirmed"),
                effects,
            );
            return;
        }
        if timeout.market_when_settled {
            match chaser {
                Some(chaser) if !chaser.ended => self.slice_timeouts.push(SliceTimeout {
                    due_at: now + SLICE_SETTLE_POLL_MS,
                    ..timeout
                }),
                Some(chaser) if chaser.remaining_size > 0.0 => {
                    self.place_slice_market(chaser.remaining_size, timeout.element_index, effects)
                }
                Some(_) => {}
                None => self.halt_unknown(
                    timeout.element_index.saturating_sub(1),
                    VenueError::new("The chase completion wasn’t confirmed"),
                    effects,
                ),
            }
            return;
        }
        let Some(chaser) = chaser.filter(|chaser| !chaser.ended) else {
            return;
        };
        if chaser.remaining_size <= 0.0 {
            return;
        }
        let action = if chaser.stopped {
            self.options.fail_action.unwrap_or(SliceAction::Market)
        } else {
            self.options.timeout_action.unwrap_or(SliceAction::Market)
        };
        effects.push(TwapEffect::RemoveChaser {
            twap_id: self.id.clone(),
            chaser_id: timeout.chaser_id.clone(),
        });
        if action == SliceAction::Market {
            // A market beside an order still being cancelled could overfill.
            self.slice_timeouts.push(SliceTimeout {
                due_at: now + SLICE_SETTLE_POLL_MS,
                market_when_settled: true,
                ..timeout
            });
        }
    }

    /// Definite remainder refusal continues; uncertainty stops this action.
    fn place_slice_market(
        &mut self,
        amount: f64,
        element_index: usize,
        effects: &mut Vec<TwapEffect>,
    ) {
        self.pending_remainders.push((element_index, amount));
        self.record(
            element_index,
            ElementResult::Unknown {
                error: Box::new(crate::unknown_outcome(VenueError::new("pending remainder"))),
            },
            effects,
        );
        effects.push(TwapEffect::PlaceOrder {
            twap_id: self.id.clone(),
            settle_token: None,
            element_index,
            request: TwapOrderRequest {
                symbol: self.options.symbol().to_owned(),
                side: self.options.side,
                kind: OrderKind::Market,
                price: None,
                amount,
                reduce_only: self.options.reduce_only,
                client_order_id: None,
            },
        });
    }

    /// Fire every timer due at `env.now_ms()`, earliest first.
    pub fn wake(
        &mut self,
        env: &mut dyn TwapEnv,
        view: &dyn TwapMarketView,
        effects: &mut Vec<TwapEffect>,
    ) {
        if let Some(index) = self
            .tracked_chaser_ids
            .iter()
            .zip(&self.chaser_elements)
            .find_map(|(id, index)| {
                view.chaser(id)
                    .filter(|progress| progress.order_may_be_open)
                    .map(|_| *index)
            })
        {
            self.halt_unknown(
                index,
                VenueError::new("The chase order’s result wasn’t confirmed"),
                effects,
            );
            return;
        }
        self.take_refused_chases(view, effects);
        let now = env.now_ms();
        if self.chaser_watch_at.is_some_and(|due| due <= now) {
            self.chaser_watch_at = self
                .tracked_chaser_ids
                .iter()
                .any(|id| view.chaser(id).is_some_and(|progress| !progress.ended))
                .then_some(now + SLICE_SETTLE_POLL_MS);
        }
        loop {
            let timeout = self
                .slice_timeouts
                .iter()
                .enumerate()
                .filter(|(_, timeout)| timeout.due_at <= now)
                .min_by(|(_, a), (_, b)| a.due_at.total_cmp(&b.due_at))
                .map(|(index, timeout)| (index, timeout.due_at));
            let slice_due = self.slice_due_at.filter(|due_at| *due_at <= now);
            #[cfg(not(target_arch = "wasm32"))]
            if (timeout.is_some() || slice_due.is_some())
                && self.waits_for_updates(now, view, effects)
            {
                let later = now + UPDATES_POLL_MS;
                if slice_due.is_some() {
                    self.slice_due_at = Some(later);
                }
                for timeout in &mut self.slice_timeouts {
                    timeout.due_at = timeout.due_at.max(later);
                }
                return;
            }
            match (timeout, slice_due) {
                (Some((index, due_at)), slice) if slice.is_none_or(|slice| due_at <= slice) => {
                    let timeout = self.slice_timeouts.remove(index);
                    self.fire_slice_timeout(timeout, now, view, effects);
                }
                (_, Some(_)) => {
                    self.slice_due_at = None;
                    self.start(env, view, effects);
                }
                _ => return,
            }
        }
    }

    /// Nobody would hear of a fill while the account's live updates are missing, and a part priced
    /// from the quote needs a current one, so a TWAP that opens sends nothing until they are back.
    #[cfg(not(target_arch = "wasm32"))]
    fn waits_for_updates(
        &mut self,
        now: f64,
        view: &dyn TwapMarketView,
        effects: &mut Vec<TwapEffect>,
    ) -> bool {
        let (symbol, side) = (self.options.symbol(), self.options.side);
        let quotes = self.options.use_limit_orders || self.options.use_chaser_orders;
        let account = view.opens_without_updates(symbol, side);
        let missing = account || quotes && view.opens_on_old_price(symbol, side);
        if self.options.reduce_only || !missing {
            if let Some((_, Some(back))) = self.waits_for_updates.take() {
                effects.push(TwapEffect::Warn {
                    message: format!("TWAP on {symbol} goes on: {back}."),
                });
            }
            return false;
        }
        let (since, told) = self.waits_for_updates.get_or_insert((now, None));
        if now - *since >= UPDATES_MISSING_MS && told.is_none() {
            let (lacks, once, back) = if account {
                ("no live updates", "they are back", "live updates are back")
            } else {
                (
                    "no current price",
                    "there is one",
                    "its price is current again",
                )
            };
            *told = Some(back);
            effects.push(TwapEffect::Warn {
                message: format!(
                    "TWAP on {symbol} is paused: {lacks} from the exchange for {} seconds. It goes on by itself once {once}.",
                    UPDATES_MISSING_MS / 1000.0
                ),
            });
        }
        true
    }

    pub fn pause(&mut self) {
        if self.state.status == TwapStatus::Running {
            self.set_status(TwapStatus::Paused);
            self.slice_due_at = None;
            #[cfg(feature = "ticker-interest")]
            {
                self.awaiting_price = None;
            }
        }
    }

    pub fn resume(&mut self, env: &mut dyn TwapEnv) {
        if self.state.status == TwapStatus::Paused {
            let now = env.now_ms();
            self.slice_due_at = Some(self.state.next_order_at.max(now));
            self.set_status(TwapStatus::Running);
        }
    }

    pub fn terminate(&mut self) {
        if self.state.status != TwapStatus::Completed {
            self.set_status(TwapStatus::Completed);
        }
        self.slice_due_at = None;
        self.slice_timeouts.clear();
        self.chaser_watch_at = None;
    }

    /// The user's `twap:stop`: unlike [`Self::terminate`] (halts, disposal), an end clients hear.
    pub fn stop(&mut self) {
        if self.state.status != TwapStatus::Completed {
            self.end = Some(TwapEnd::Stopped);
        }
        self.terminate();
    }

    pub fn end(&self) -> Option<TwapEnd> {
        self.end
    }

    pub fn cleanup(&mut self) {
        self.state.mark_for_cleanup = Some(true);
        self.state_changed = true;
    }
}

/// JS truthiness of an optional number.
fn truthy(value: Option<f64>) -> Option<f64> {
    value.filter(|value| *value != 0.0 && !value.is_nan())
}

/// `createNewState`: paired slices skew by a random percentage in opposite
/// directions so the total stays exact; the last slice absorbs any residue.
fn new_state(options: &TwapOptions, env: &mut dyn TwapEnv) -> TwapState {
    let orders_count = f64::from(options.orders_count);
    let base_size = options.size / orders_count;
    let mut orders_sizes = Vec::with_capacity(options.orders_count as usize);
    for _ in 0..options.orders_count / 2 {
        let size_mod = multiply(
            lodash_random(0.0, options.randomness_percentage, env.random_unit()),
            0.01,
        );
        let diff = multiply(base_size, size_mod).abs();
        orders_sizes.push(add(base_size, diff));
        orders_sizes.push(subtract(base_size, diff));
    }
    if !options.orders_count.is_multiple_of(2) {
        orders_sizes.push(base_size);
    }
    let remaining = options.size - orders_sizes.iter().fold(0.0, |sum, size| sum + size);
    if let Some(last) = orders_sizes.last_mut() {
        *last += remaining;
    }
    TwapState {
        account_name: options.account_name.clone(),
        active_market: options.active_market.clone(),
        size: options.size,
        orders_sizes,
        side: options.side,
        status: TwapStatus::Idle,
        orders_count: options.orders_count,
        orders_executed: 0,
        next_order_at: 0.0,
        mark_for_cleanup: None,
        origin: Some(options.origin.unwrap_or(TwapOrigin::Web)),
        created_at: Some(env.now_ms()),
        started_at: None,
        in_flight: None,
        limit_slices: Vec::new(),
        extra: Map::new(),
    }
}
