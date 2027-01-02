//! Native FIFO planning carries genuine engine owners; only their callbacks can issue work.
#[cfg(test)]
mod tests;
use super::*;
use safe_cex_engine::CredentialSlot;
use safe_cex_engine::credential_selection::CredentialRole;
use safe_cex_engine::request_context::{
    ConditionWait, Context, HttpOwnerRetirement, Plan, Preflight, PreflightPolicy,
    PreflightPurpose,
    plan::{CallAuth, SerialCall, SerialPolicy, Slot},
};
use safe_cex_engine::signing::{Algorithm, KeyUse, Need};
use safe_cex_engine::write_plan::{
    AppliedEffect, Element, ElementOutcomes, ElementResult, WritePlan,
};
use std::borrow::Cow;

pub(super) const REQUESTS_USED_UP: &str = "Too many cumulative requests sent";
/// What a request may need to reach Hyperliquid, so that an expiring one still arrives in time.
#[cfg(not(target_arch = "wasm32"))]
const EXPIRY_LEAD_MS: f64 = 1_000.;
const CANCEL_UNKNOWN: &str =
    "We couldn’t confirm this change. Check your open orders before trying again.";

pub(crate) const PACING: safe_cex_engine::request_context::Pacing =
    safe_cex_engine::request_context::Pacing {
        group: 1,
        minimum_gap_ms: 334.0,
    };
/// A referral write gets its own short bound (`referrer::TIMEOUT_MS`), so a user write
/// that arrives while it is out waits one short round trip at most.
fn call_for(effect: &Effect) -> SerialCall {
    match effect {
        Effect::SetReferrer => SerialCall {
            timeout_ms: super::referrer::TIMEOUT_MS,
            ..call()
        },
        _ => call(),
    }
}
fn call() -> SerialCall {
    SerialCall {
        auth: CallAuth::Preflight,
        pacing: None,
        operation: Operation::Mutation,
        timeout_ms: 20_000,
        attempts: 1,
    }
}
pub(super) struct Custody {
    preflight: Preflight,
    // Captured once from the genuine caller receipt, before queue or read waits.
    intent_deadline: f64,
    intent_timer: Option<TimerId>,
    intent_expired: bool,
    pub(super) plan: Option<Plan>,
    slot: Option<Slot>,
    context: Option<Context>,
    ready: bool,
    wait: Option<ConditionWait>,
    /// The last write is settled with nothing after it yet: the plan may end or continue.
    settled: bool,
}
impl Custody {
    pub(super) fn context(&self) -> Option<&Context> {
        self.context.as_ref()
    }
    pub(super) fn plan(&self) -> Option<&Plan> {
        self.plan.as_ref()
    }
    pub(super) fn take_intent_timer(&mut self) -> Option<TimerId> {
        self.intent_timer.take()
    }
    pub(super) fn times(&self, timer: TimerId) -> bool {
        self.intent_timer == Some(timer)
    }
    pub(super) fn settled(&self) -> bool {
        self.settled
    }
    pub(super) fn owner(&self) -> safe_cex_engine::request_context::Owner {
        self.preflight.owner()
    }
    /// The answered write not settled yet.
    pub(super) fn answered(&self) -> Option<Context> {
        self.context.clone()
    }
    pub(super) fn parked(&self) -> bool {
        self.wait.is_some()
    }
    pub(super) fn amend_deadline(&self, now: f64) -> f64 {
        (now + AMEND_READ_MS).min(self.intent_deadline)
    }
}
/// Plain placements of separate commands sharing one `na` order action (AGT-145).
/// The engine seals each command with its own rows' outcomes.
pub(super) struct Batch {
    /// Each command's rows of the action, the founding job's first.
    pub(super) members: Vec<(CommandId, std::ops::Range<usize>)>,
}

impl Hyperliquid {
    pub(crate) fn sealed_agent(&self) -> Option<String> {
        let (_, identity) = self.credentials.select(CredentialRole::Mutation).ok()?;
        let address = identity.verified_signing_address().ok()?;
        Some(format!("0x{}", safe_cex_crypto::hex(&address)))
    }
    pub(super) fn enqueue_trade(&mut self, cx: &mut Cx<'_, Pending>, mut job: Job) {
        self.trading.last_write = cx.now;
        self.trading.looked_at = cx.now;
        if self.trading.queue.len() >= 256 {
            cx.refuse_command(
                Operation::Mutation,
                job.amend_error(safe_cex_engine::request_context::Error::Capacity.venue_error()),
            );
            return;
        }
        if let Some(error) = self.setup_refusal() {
            cx.refuse_command(Operation::Mutation, job.amend_error(error));
            self.recheck_owner(cx);
            return;
        }
        let selected = self.credentials.select(CredentialRole::Mutation);
        let authority = match selected {
            Ok((selection, identity)) if !self.options.public_data_only => {
                if let Err(error) = identity.verified_signing_address() {
                    let error = self.signing_refusal(error.venue_error(), job.changes_setting());
                    cx.refuse_command(Operation::Mutation, job.amend_error(error));
                    return;
                }
                selection.authority(identity)
            }
            _ => {
                cx.refuse_command(
                    Operation::Mutation,
                    job.amend_error(
                        not_sent("Hyperliquid signing key is missing").kind(ErrorKind::AuthInvalid),
                    ),
                );
                return;
            }
        };
        if let Err(error) = cx.can_sign(
            CredentialSlot::Primary,
            &[Need {
                key: KeyUse::Signing,
                algorithm: Algorithm::Secp256k1Digest,
            }],
        ) {
            let error = self.signing_refusal(error.venue_error(), job.changes_setting());
            cx.refuse_command(Operation::Mutation, job.amend_error(error));
            return;
        }
        let remaining = match cx.command_wait() {
            Some(safe_cex_engine::CommandWait::Remaining(ms)) => ms,
            Some(safe_cex_engine::CommandWait::Expired) => {
                let _ = cx.reject_expired_command(Operation::Mutation);
                return;
            }
            None => {
                let _ = cx.reject_unstamped_command(Operation::Mutation);
                return;
            }
        };
        job.journal = write_plan::Journal::new(&job.steps);
        let intent_deadline = cx.now + f64::from(remaining);
        let preflight = match cx.begin_preflight(PreflightPolicy {
            purpose: PreflightPurpose::WriteAfterReads,
            read_credential: None,
            write_credential: Some(authority),
        }) {
            Ok(owner) => owner,
            Err(_) => return,
        };
        let ready = self.trading.active.is_none()
            && self.trading.beside.is_empty()
            && self.trading.queue.is_empty()
            && !job.waiting()
            && !self.setting_holds(&job, std::iter::empty())
            && !(job.grid && self.gap_left(cx.now) > 0.);
        let intent_timer = cx.set_timer(f64::from(remaining));
        if !ready && let Err(error) = cx.park_preflight_for(&preflight, None) {
            cx.clear_timer(intent_timer);
            let _ = cx.fail_preflight(&preflight, job.amend_error(error.venue_error()));
            return;
        }
        job.custody = Some(Custody {
            preflight,
            intent_deadline,
            intent_timer: Some(intent_timer),
            intent_expired: false,
            plan: None,
            slot: None,
            context: None,
            ready,
            wait: None,
            settled: false,
        });
        self.queue_trade(job);
        self.pump_trades(cx);
    }
    pub(crate) fn trade_preflight_ready(&mut self, cx: &mut Cx<'_, Pending>, owner: &Preflight) {
        self.trading.bring_job(|job| {
            (job.custody.as_ref()).is_some_and(|c| c.preflight.owner() == owner.owner())
        });
        if self.trading.active.is_none() && self.trading.beside.is_empty() {
            // Not `take_next_trade`: a grid's write must not leave the queue before its gap is over.
            self.trading.active = self.next_trade(cx);
        }
        let Some(custody) = self
            .trading
            .active
            .as_mut()
            .and_then(|job| job.custody.as_mut())
        else {
            return;
        };
        if custody.preflight.owner() != owner.owner() || custody.plan.is_some() {
            return;
        }
        custody.ready = true;
        self.pump_trades(cx);
    }
    pub(crate) fn trade_plan_ready(&mut self, cx: &mut Cx<'_, Pending>, owner: &Plan) {
        self.trading.bring_job(|job| {
            (job.custody.as_ref())
                .and_then(|c| c.plan.as_ref())
                .is_some_and(|plan| plan.owner() == owner.owner())
        });
        let Some(custody) = self
            .trading
            .active
            .as_mut()
            .and_then(|job| job.custody.as_mut())
        else {
            return;
        };
        if custody
            .plan
            .as_ref()
            .is_none_or(|plan| plan.owner() != owner.owner())
        {
            return;
        }
        if custody.settled {
            match self.trading.active.as_mut().and_then(Job::take_unplaced) {
                Some(error) => self.finish_trade(cx, Err(error)),
                None => self.pump_trades(cx),
            }
            return;
        }
        match cx.plan_slots(owner).and_then(|slots| {
            slots
                .into_iter()
                .next()
                .ok_or(safe_cex_engine::request_context::Error::State)
        }) {
            Ok(slot) => custody.slot = Some(slot),
            Err(error) => {
                self.finish_trade(cx, Err(error.venue_error()));
                return;
            }
        }
        self.pump_trades(cx);
    }
    pub(super) fn trade_entry_ready(&mut self, cx: &mut Cx<'_, Pending>) -> bool {
        if self.trading.active.as_ref().is_some_and(|job| {
            !job.effective
                && job.custody.as_ref().is_some_and(|custody| {
                    custody.intent_expired || cx.now >= custody.intent_deadline
                })
        }) {
            self.finish_trade(cx, Err(intent_expired()));
            return false;
        }
        let custody = self
            .trading
            .active
            .as_ref()
            .unwrap()
            .custody
            .as_ref()
            .unwrap();
        // A released plan has no entry until its ready callback; a settled one never does.
        let unready = custody.plan.is_some() && custody.slot.is_none() && !custody.settled;
        if custody.wait.is_some() || unready {
            return false;
        }
        if custody.plan.is_none() && !custody.ready {
            if let Err(error) = cx.request_preflight_ready(&custody.preflight) {
                self.finish_trade(cx, Err(error.venue_error()));
            }
            return false;
        }
        true
    }
    pub(super) fn park_trade_builder(
        &mut self,
        cx: &mut Cx<'_, Pending>,
    ) -> Result<(), VenueError> {
        let job = self.trading.active.as_ref().unwrap();
        if !job.effective {
            let remaining = (job.custody.as_ref().unwrap().intent_deadline - cx.now).floor();
            if remaining < 1. || job.custody.as_ref().unwrap().intent_expired {
                return Err(intent_expired());
            }
        }
        let custody = self
            .trading
            .active
            .as_mut()
            .unwrap()
            .custody
            .as_mut()
            .unwrap();
        if custody.plan.is_none() && custody.ready {
            cx.park_preflight_for(&custody.preflight, None)
                .map_err(|e| e.venue_error())?;
            custody.ready = false;
        }
        if let (Some(plan), Some(slot), Some(context)) =
            (&custody.plan, &custody.slot, &custody.context)
        {
            custody.wait = Some(
                cx.serial_plan_condition_wait(plan, slot, context, call(), None)
                    .map_err(|e| e.venue_error())?,
            );
            custody.context = None;
            custody.slot = None;
        }
        Ok(())
    }
    /// Settle the accepted write and park, before knowing whether another one follows.
    pub(super) fn settle_trade_write(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        context: &Context,
        bound: f64,
    ) -> Result<(), VenueError> {
        let custody = self
            .trading
            .active
            .as_mut()
            .and_then(|job| job.custody.as_mut())
            .ok_or_else(|| safe_cex_engine::request_context::Error::State.venue_error())?;
        let (Some(plan), Some(slot)) = (&custody.plan, &custody.slot) else {
            return Err(safe_cex_engine::request_context::Error::State.venue_error());
        };
        // The caller's own bound ends first; the engine's only backs it up.
        let bound = bound as u32 + 1_000;
        let wait = cx
            .serial_plan_settle_wait(plan, slot, context, bound)
            .map_err(|e| e.venue_error())?;
        custody.wait = Some(wait);
        custody.slot = None;
        custody.settled = true;
        Ok(())
    }
    pub(super) fn release_trade_builder(&mut self, cx: &mut Cx<'_, Pending>) {
        let wait = self
            .trading
            .active
            .as_mut()
            .and_then(|job| job.custody.as_mut())
            .and_then(|custody| custody.wait.take());
        if let Some(wait) = wait {
            if let Err(error) = cx.release_condition_wait(&wait) {
                self.finish_trade(cx, Err(error.venue_error()));
            }
        } else {
            self.pump_trades(cx);
        }
    }
    /// Before a plain placement's first write, adopt the plain placements
    /// queued directly behind it into the same order action. Only commands
    /// already waiting join: nothing is held back for later arrivals.
    pub(super) fn batch_queued_placements(&mut self, cx: &mut Cx<'_, Pending>) {
        let Some(job) = self.trading.active.as_ref() else {
            return;
        };
        let Some((class, founder_rows)) = self.batchable(cx, job) else {
            return;
        };
        let custody = job.custody.as_ref().unwrap();
        if custody.plan.is_some() || custody.intent_expired {
            return;
        }
        // The founder's deadline gates the shared release, so a follower
        // must not have an earlier one.
        let deadline = custody.intent_deadline;
        let mut total = founder_rows;
        let mut candidates = Vec::new();
        // A stop that may leave before an order queued ahead of it may join past it as well, or
        // the stops behind that order would still leave one at a time (`take_next_trade`).
        let stops = class & STOPS != 0;
        let held = self.held_jobs();
        let mut passed: Vec<usize> = Vec::new();
        for (index, queued) in self.trading.queue.iter().enumerate() {
            // Beside a write without an answer, only what may pass it joins.
            if !self.may_join_beside(cx.store, queued) {
                if stops {
                    passed.push(index);
                    continue;
                }
                break;
            }
            // Taken in queue order, so everything before this one is already in the batch.
            if self.setting_holds(queued, std::iter::empty()) {
                break;
            }
            let parked = queued.custody.as_ref().is_some_and(|custody| {
                !custody.ready
                    && custody.plan.is_none()
                    && !custody.intent_expired
                    && custody.intent_deadline >= deadline
            });
            match self.batchable(cx, queued) {
                Some((other, rows)) if parked && other == class && total + rows <= MAX_BATCH => {
                    let mut ahead = passed.iter();
                    if ahead.all(|at| held[*at] || queued.independent(&self.trading.queue[*at])) {
                        total += rows;
                        candidates.push(index);
                    } else {
                        passed.push(index);
                    }
                }
                Some((other, _)) if other == class => break,
                _ if stops => passed.push(index),
                _ => break,
            }
        }
        if candidates.is_empty() {
            return;
        }
        let Ok(authority) = self
            .credentials
            .select(CredentialRole::Mutation)
            .map(|(selection, identity)| selection.authority(identity))
        else {
            return;
        };
        let job = self.trading.active.as_mut().unwrap();
        let founder = job.command;
        let custody = job.custody.as_mut().unwrap();
        // A refusal is atomic: the founder then admits its own Plan as before.
        let Ok((plan, slot, _, _)) = cx.begin_serial_row_execution(
            &custody.preflight,
            call(),
            SerialPolicy {
                credential: Some(authority),
                pacing: None,
                refusals_complete: false,
            },
            &founder.to_string(),
            founder_rows,
        ) else {
            return;
        };
        custody.plan = Some(plan.clone());
        custody.slot = Some(slot);
        let mut orders = batch_orders(job.steps.pop_front());
        let mut members = vec![(founder, 0..founder_rows)];
        for (adopted, index) in candidates.into_iter().enumerate() {
            // Each one taken moves those behind it up.
            let index = index - adopted;
            let follower = &self.trading.queue[index];
            let rows = orders.len()..orders.len() + batch_rows(follower);
            if cx
                .adopt_planned_observer(
                    &plan,
                    &follower.custody.as_ref().unwrap().preflight,
                    &follower.command.to_string(),
                    rows.clone(),
                )
                .is_err()
            {
                break;
            }
            let mut follower = self.trading.queue.remove(index).unwrap();
            // The engine now completes it; its own wait no longer applies.
            if let Some(timer) = follower
                .custody
                .as_mut()
                .and_then(|custody| custody.intent_timer.take())
            {
                cx.clear_timer(timer);
            }
            members.push((follower.command, rows));
            orders.extend(batch_orders(follower.steps.pop_front()));
        }
        let job = self.trading.active.as_mut().unwrap();
        job.steps = VecDeque::from([Step::Places(orders)]);
        job.journal = write_plan::Journal::new(&job.steps);
        job.batch = Some(Batch { members });
    }
    /// A job whose only remaining write is plain orders on one DEX, each one
    /// valid `na` row: its DEX class and row count.
    fn batchable(&self, cx: &Cx<'_, Pending>, job: &Job) -> Option<(u32, usize)> {
        if job.custody.is_none()
            || job.batch.is_some()
            || job.effective
            || job.amend_source.is_some()
            || job.protection.is_some()
            || job.replacement.is_some()
            || job.replacing_stop.is_some()
            || job.replacing_order.is_some()
            || job.cover.is_some()
            || job.steps.len() != 1
        {
            return None;
        }
        let orders = match job.steps.front()? {
            Step::Place(order) => std::slice::from_ref(order),
            Step::Places(orders) => orders.as_slice(),
            _ => return None,
        };
        let class = self.batch_class(orders.first()?)?;
        // A row that cannot be built, or whose client ID is now held, would
        // refuse the whole action (TEAL-48): it goes alone.
        orders
            .iter()
            .all(|order| {
                self.batch_class(order) == Some(class)
                    && order
                        .client_order_id
                        .as_deref()
                        .is_none_or(|id| !self.client_id_held(cx, id))
                    && self
                        .wires(cx, order)
                        .is_ok_and(|(wires, grouping)| grouping == "na" && wires.len() == 1)
            })
            .then_some((class, orders.len()))
    }
    pub(super) fn submit_trade(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        action: &Action,
        effect: Effect,
    ) -> Result<(), VenueError> {
        // Queued before the account's owner was known.
        if let Some(refusal) = self.setup_refusal() {
            return Err(refusal);
        }
        let setting = effect.changes_setting();
        let (_, identity, claim) = self
            .credentials
            .select_with_nonce(
                CredentialRole::Mutation,
                &safe_cex_engine::nonce::HYPERLIQUID_AGENT,
            )
            .map_err(|e| self.signing_refusal(e.sign_error().venue_error(), setting))?;
        let expires_after = action.expiry()?;
        let recipe = sign::dispatch::Exchange::new(
            identity,
            claim,
            action,
            // As legacy, an empty saved vault is no vault.
            self.options.vault.clone().filter(|vault| !vault.is_empty()),
            self.options.testnet,
        )
        .map_err(|e| self.signing_refusal(e.venue_error(), setting))?
        .expiring(expires_after);
        let url = recipe.url().to_owned();
        let authority = self
            .credentials
            .select(CredentialRole::Mutation)
            .map(|(selection, identity)| selection.authority(identity))
            .map_err(|_| {
                not_sent("Hyperliquid signing key is missing").kind(ErrorKind::AuthInvalid)
            })?;
        let spot = self.spot
            || matches!(&effect, Effect::Place(records)
            if records.first().is_some_and(|record| self.spot_market(cx, &record.order.symbol)));
        let order_reply = OrderReply::for_action(action, spot);
        let job = self.trading.active.as_mut().unwrap();
        // A refused stop does not end a cancel that goes on without it.
        let refusals_complete = job.cover.is_some();
        let custody = job.custody.as_mut().unwrap();
        match custody.plan.as_ref() {
            None => {
                let (plan, slot) = cx
                    .admit_serial_plan(
                        &custody.preflight,
                        call_for(&effect),
                        SerialPolicy {
                            credential: Some(authority),
                            pacing: None,
                            refusals_complete,
                        },
                    )
                    .map_err(|e| e.venue_error())?;
                custody.plan = Some(plan);
                custody.slot = Some(slot);
            }
            Some(plan) if custody.settled => {
                let context = custody
                    .context
                    .as_ref()
                    .ok_or_else(|| safe_cex_engine::request_context::Error::State.venue_error())?;
                custody.slot = Some(
                    cx.continue_settled_serial_plan(plan, context, call())
                        .map_err(|e| e.venue_error())?,
                );
                custody.context = None;
                custody.settled = false;
            }
            Some(plan) => {
                if let Some(context) = custody.context.take() {
                    custody.slot = Some(
                        cx.continue_serial_plan(
                            plan,
                            custody.slot.as_ref().unwrap(),
                            &context,
                            call_for(&effect),
                        )
                        .map_err(|e| e.venue_error())?,
                    );
                }
            }
        }
        let plan = custody.plan.as_ref().unwrap().clone();
        let slot = custody.slot.as_ref().unwrap().clone();
        let context = if matches!(effect, Effect::Cancel(_)) && job.protection.is_some() {
            cx.plan_protection_cancel_leg_context(&plan, &slot)
        } else if let Effect::Place(records) = &effect
            && job.cover.is_some()
        {
            let orders = records.iter().map(|record| &record.order);
            cx.plan_cancel_cover_leg_context(&plan, &slot, orders)
        } else {
            cx.plan_leg_context_with_intent(
                &plan,
                &slot,
                match &effect {
                    Effect::Place(_) if order_reply == OrderReply::FullPosition => {
                        safe_cex_engine::classify::Intent::Setting
                    }
                    Effect::ScheduleCancel | Effect::SetReferrer | Effect::Leverage { .. } => {
                        safe_cex_engine::classify::Intent::Setting
                    }
                    Effect::Cancel(_) if job.amend_source.is_none() => {
                        safe_cex_engine::classify::Intent::Cancel
                    }
                    Effect::Cancel(_) | Effect::Modify { .. } => {
                        safe_cex_engine::classify::Intent::Amend
                    }
                    // A cancel-replace amend's replacement (or put-back) is a placement:
                    // HL's place refusals apply to it (TEALSTREET-NEXT-EKA).
                    _ => safe_cex_engine::classify::Intent::Place,
                },
            )
        }
        .map_err(|e| e.venue_error())?;
        custody.context = Some(context.clone());
        let committed_effect = effect.clone();
        let command = job.command;
        let intent_deadline =
            (!job.effective).then_some(job.amend_deadline.map_or(custody.intent_deadline, |at| {
                at.min(custody.intent_deadline)
            }));
        // It never leaves once its own expiry is near: Hyperliquid would refuse it, and counts that
        // as five requests.
        #[cfg(not(target_arch = "wasm32"))]
        let intent_deadline = match expires_after {
            Some(at) => {
                let time = cx.store.exchange_time;
                let expired = at as f64 - time.at + time.seen_at - EXPIRY_LEAD_MS;
                Some(intent_deadline.map_or(expired, |deadline| deadline.min(expired)))
            }
            None => intent_deadline,
        };
        // A stop move's cancel follows its listed new stop, not the amend's sizing (TEAL-797).
        let cancel_deadline = if matches!(&effect, Effect::Cancel(_)) && job.stop_move.is_none() {
            job.amend_deadline
        } else {
            None
        };
        self.publish_trade_receipts(cx, command, &committed_effect);
        let pending = Pending::Trade(Request {
            cancel_deadline,
            command,
            effect,
            plan,
            context: context.clone(),
            order_reply,
            intent_deadline,
        });
        match cx.request_signed_managed(
            context,
            None,
            Method::Post,
            url,
            None,
            Box::new(recipe),
            pending,
        ) {
            Ok(_) => {
                self.trading.inflight = true;
                self.trading.sent_at = cx.now;
                self.remember_trade_effect(cx, command, &committed_effect);
                self.trading.active.as_mut().unwrap().write = Some(committed_effect);
                Ok(())
            }
            Err((Pending::Trade(request), error)) => {
                self.restore_cancel(cx, &request.effect);
                Err(error.venue_error())
            }
            Err(_) => unreachable!("trade pending retained"),
        }
    }
    pub(super) fn trade_valid(&self, cx: &Cx<'_, Pending>, request: &Request) -> bool {
        self.trading.active.as_ref().is_some_and(|job| {
            job.command == request.command
                && job.custody.as_ref().and_then(|c| c.context.as_ref()) == Some(&request.context)
        }) && cx
            .validate_plan_delivery(&request.plan, &request.context)
            .is_ok()
    }
    pub(crate) fn present_linked_amend(&self, cx: &mut Cx<'_, Pending>) {
        let linked = (self.trading.under_way())
            .filter(|job| job.effective || (job.steps.is_empty() && job.journal.pending()))
            .filter(|job| {
                (!job.linked_entry || job.journal.pending())
                    && job
                        .amend_source
                        .as_ref()
                        .is_some_and(|id| self.account.native_linked_orders.contains(id))
            });
        for job in linked {
            if let Some(plan) = job.custody.as_ref().and_then(|c| c.plan.as_ref()) {
                let _ = cx.present_plan_failure(plan, LINKED_UNKNOWN_TEXT);
            }
        }
    }
    pub(super) fn finish_trade_owner(
        &self,
        cx: &mut Cx<'_, Pending>,
        job: &Job,
        result: Result<String, VenueError>,
        reporter: UnknownReporter,
    ) {
        let result = result.map_err(|error| {
            let mut error = job.journal.failure(job.amend_error(error));
            // The journal's rows are in write order, so they never stand for the named orders.
            if let Some(cover) = job.cover.as_deref() {
                error.elements = Some(Box::new(ElementOutcomes(cover.outcomes(&job.journal))));
            }
            // The background referral write (`result`) reports no Unknown outcome.
            if matches!(reporter, UnknownReporter::Venue) && job.result.is_none() {
                match &job.batch {
                    Some(batch) => {
                        for (member, rows) in &batch.members {
                            job.journal.report_unknown_rows(cx, *member, rows.clone());
                        }
                    }
                    None => job.journal.report_unknown(cx, job.command),
                }
            }
            error
        });
        let custody = job.custody.as_ref().unwrap();
        if let Some(timer) = custody.intent_timer {
            cx.clear_timer(timer);
        }
        if let Some(plan) = &custody.plan {
            match result {
                Err(error) => {
                    let _ = match &job.stop_note {
                        Some(note) => cx.fail_plan_noted(plan, error, note),
                        None => cx.fail_plan(plan, error),
                    };
                }
                Ok(data) => {
                    if let (Some(slot), Some(context)) = (&custody.slot, &custody.context)
                        && let Err(error) = cx.finish_plan_call(plan, slot, context)
                    {
                        let _ = cx.fail_plan(plan, error.venue_error());
                        return;
                    }
                    let _ = match &job.batch {
                        Some(_) => cx.done_row_plan(plan, job.journal.row_outcomes()),
                        None => cx.done_plan(plan, data),
                    };
                }
            }
        } else {
            let _ = match result {
                Err(error) => cx.fail_preflight(&custody.preflight, error),
                Ok(data) => cx.done_empty_plan(&custody.preflight, data),
            };
        }
    }
    /// The job whose write `request` is, wherever it waits.
    pub(super) fn sent_job(&self, request: &Request) -> Option<&Job> {
        self.trading
            .under_way()
            .chain(self.trading.setting.iter().map(|setting| &setting.job))
            .find(|job| job.sent(request))
    }
    pub(crate) fn check_trade_intent(
        &self,
        request: &Request,
        now: f64,
    ) -> Result<(), safe_cex_engine::request_context::Error> {
        request.check_intent_deadline(now)?;
        if request.intent_deadline.is_some()
            && self
                .sent_job(request)
                .and_then(|job| job.custody.as_ref())
                .is_some_and(|custody| custody.intent_expired)
        {
            return Err(safe_cex_engine::request_context::Error::TimedOut);
        }
        Ok(())
    }
    pub(super) fn expire_trade_intent(&mut self, cx: &mut Cx<'_, Pending>, timer: TimerId) -> bool {
        if let Some(index) = self.trading.queue.iter().position(|job| {
            job.custody
                .as_ref()
                .is_some_and(|custody| custody.intent_timer == Some(timer))
        }) {
            // A stop move waiting for its new stop has already sent one: only its own wait ends it.
            if let Some(job) = self
                .trading
                .queue
                .get_mut(index)
                .filter(|job| job.effective)
            {
                job.custody.as_mut().unwrap().intent_timer = None;
                return true;
            }
            let mut job = self.trading.queue.remove(index).unwrap();
            job.custody.as_mut().unwrap().intent_timer = None;
            self.finish_trade_owner(cx, &job, Err(intent_expired()), UnknownReporter::Venue);
            // Orders may have waited for this change, or the next one may be due.
            if job.changes_setting() {
                self.pump_beside(cx);
            }
            return true;
        }
        let times = |job: &Job| {
            job.custody
                .as_ref()
                .is_some_and(|custody| custody.intent_timer == Some(timer))
        };
        let setting = self.trading.setting.as_mut();
        if let Some(job) = setting.map(|sent| &mut sent.job).filter(|job| times(job)) {
            let custody = job.custody.as_mut().unwrap();
            custody.intent_timer = None;
            custody.intent_expired = true;
            return true;
        }
        let Some(job) = self.trading.active.as_mut().filter(|job| times(job)) else {
            return false;
        };
        let custody = job.custody.as_mut().unwrap();
        custody.intent_timer = None;
        custody.intent_expired = true;
        if !job.effective && !self.trading.inflight {
            self.finish_trade(cx, Err(intent_expired()));
        }
        true
    }
    pub(crate) fn trade_owner_retired(
        &mut self,
        retired: &HttpOwnerRetirement,
    ) -> Option<Preflight> {
        self.trading.queue.retain_mut(|job| {
            let retired = job.custody.as_ref().is_some_and(|c| {
                retired.matches_preflight(&c.preflight)
                    || c.plan
                        .as_ref()
                        .is_some_and(|plan| retired.matches_plan(plan))
            });
            if retired
                && let Some(timer) = job.stop_move.as_mut().and_then(|moving| moving.end_wait())
            {
                self.trading.retired_intent_timers.push(timer);
            }
            if retired && let Some(timer) = job.cover.as_mut().and_then(|cover| cover.end_wait()) {
                self.trading.retired_intent_timers.push(timer);
            }
            if retired && let Some(timer) = job.custody.as_mut().and_then(|c| c.intent_timer.take())
            {
                self.trading.retired_intent_timers.push(timer);
            }
            !retired
        });
        self.retire_setting(retired);
        // A job beside the active one takes its place to be ended there, and then gives it back.
        let returns = self.trading.active.as_ref().map(|job| job.command);
        self.trading.bring_job(|job| {
            job.custody.as_ref().is_some_and(|c| {
                retired.matches_preflight(&c.preflight)
                    || c.plan
                        .as_ref()
                        .is_some_and(|plan| retired.matches_plan(plan))
            })
        });
        if self
            .trading
            .active
            .as_ref()
            .and_then(|job| job.custody.as_ref())
            .is_some_and(|c| {
                retired.matches_preflight(&c.preflight)
                    // A batch's Plan is execution-owned and retires on its own.
                    || c.plan.as_ref().is_some_and(|plan| retired.matches_plan(plan))
            })
        {
            if let Some(timer) = self
                .trading
                .active
                .as_mut()
                .and_then(|job| job.custody.as_mut())
                .and_then(|c| c.intent_timer.take())
            {
                self.trading.retired_intent_timers.push(timer);
            }
            // A 5xx or 429 the engine sealed itself: the venue never saw the answer.
            if self
                .trading
                .active
                .as_ref()
                .is_some_and(|job| job.result.is_some())
                && !self.account.referrer_logged
            {
                self.account.referrer_sealed = true;
            }
            self.trading.active = None;
            self.trading.retired_unstamped = true;
            self.trading.inflight = false;
            self.trading.builder_wait = None;
            self.trading.amend_wait = None;
            if let Some(command) = returns {
                self.trading.bring_job(|job| job.command == command);
            }
        }
        // With others still under way, `resume_after_retirement` looks on in the next turn.
        // So it does with a grid's write, which stays queued until it can leave.
        if self.trading.active.is_none() && self.trading.beside.is_empty() && !self.grid_next() {
            self.trading.active = self.take_next_trade();
        }
        // An amend waiting on its own read is woken by that read, not by another command's end.
        if self.trading.builder_wait.is_some() || self.trading.amend_wait.is_some() {
            return None;
        }
        self.trading
            .active
            .as_ref()
            .and_then(|job| job.custody.as_ref())
            .filter(|c| c.plan.is_none())
            .map(|c| c.preflight.clone())
    }
    pub(super) fn clear_retired_intent_timers(&mut self, cx: &mut Cx<'_, Pending>) {
        // Retirement has no Cx authority; clear its timers at the next trading or timer turn.
        for timer in self.trading.retired_intent_timers.drain(..) {
            cx.clear_timer(timer);
        }
    }
}

const NATIVE_ERROR: safe_cex_engine::classify::CodeTable = safe_cex_engine::classify::CodeTable {
    rows: &[
        refusal(WALLET_MISSING, ErrorKind::AuthInvalid),
        refusal(
            "Cannot switch leverage type with open position.",
            ErrorKind::Rejected,
        ),
        refusal(SCHEDULE_VOLUME, ErrorKind::Rejected),
        // Live 2026-12-28: the leverage read back unchanged (TEAL-1325).
        refusal(
            "Cross position does not have sufficient margin available to decrease leverage. To decrease leverage, deposit more collateral.",
            ErrorKind::Rejected,
        ),
        // It came after its `expiresAfter`, and never becomes an order (mainnet, 2026-12-31). That
        // says nothing against the order itself, so it may go again.
        refusal("Action already expired", ErrorKind::Timeout),
    ],
    success: &[],
    unlisted: safe_cex_engine::classify::Verdict::Unknown(None),
    // The request could not be read, so nothing in it was carried out (live 2026-12-30).
    status: &[(
        422,
        safe_cex_engine::classify::Verdict::Refused(ErrorKind::Rejected),
    )],
};
pub(super) const WALLET_MISSING: &str = "User or API Wallet does not exist.";
const SCHEDULE_VOLUME: &str = "Cannot set scheduled cancel time until enough volume traded";
pub(super) const POST_ONLY: &str = "Post only order would have immediately matched";
/// Stands for the text with any whole percentage. It becomes the venue message, so it names
/// no number Hyperliquid did not send.
const PRICE_TOO_FAR: &str = "Order price cannot be more than N% away from the reference price";
const REDUCE_ONLY: &str = "Reduce only order would increase position.";
pub(super) const fn refusal(
    message: &'static str,
    kind: ErrorKind,
) -> safe_cex_engine::classify::Row {
    safe_cex_engine::classify::Row {
        key: safe_cex_engine::classify::Key::Message(message),
        verdict: safe_cex_engine::classify::Verdict::Refused(kind),
        only: None,
    }
}
const fn place_refusal(message: &'static str) -> safe_cex_engine::classify::Row {
    safe_cex_engine::classify::Row {
        key: safe_cex_engine::classify::Key::Message(message),
        verdict: safe_cex_engine::classify::Verdict::Refused(ErrorKind::Rejected),
        only: Some(safe_cex_engine::classify::Intent::Place),
    }
}
/// The user's words for a row refusal. A reduce-only refusal reads as the engine's
/// one text on every venue; Hyperliquid's own words stay the venue message. A post-only
/// refusal keeps its words and ends with the engine's post-only reason.
pub(super) fn refusal_text(error: &str) -> Cow<'_, str> {
    match table_message(error) {
        REDUCE_ONLY => Cow::Borrowed(safe_cex_engine::error::REDUCE_ONLY_REFUSED),
        POST_ONLY => Cow::Owned(safe_cex_engine::error::post_only_refused_text(error)),
        // Only a market order is sent IOC, at 5% from the current price (`wires`).
        NO_MATCH => Cow::Borrowed(MARKET_UNFILLED),
        _ => Cow::Borrowed(error),
    }
}
pub(super) const NO_MATCH: &str = "Order could not immediately match against any resting orders.";
pub(super) const MARKET_UNFILLED: &str = "Your market order was not filled because there were no orders to match within 5% of the current price. It was cancelled. Try a limit order.";
/// Hyperliquid's own words without the asset index it appends.
pub(super) fn without_asset(message: &str) -> &str {
    message
        .split_once(" asset=")
        .map_or(message, |(text, _)| text)
}
/// The fixed text of a venue message: it appends " asset=N" and embeds live values.
pub(super) fn table_message(message: &str) -> &str {
    let message = without_asset(message);
    for fixed in [POST_ONLY, SCHEDULE_VOLUME, REDUCE_ONLY] {
        if message.starts_with(fixed) {
            return fixed;
        }
    }
    if message
        .strip_prefix("Order price cannot be more than ")
        .and_then(|rest| rest.strip_suffix("% away from the reference price"))
        .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
    {
        return PRICE_TOO_FAR;
    }
    if message.starts_with("User or API Wallet ") && message.ends_with(" does not exist.") {
        return WALLET_MISSING;
    }
    message
}
pub(super) const TICK_SIZE: &str = "Price must be divisible by tick size.";
pub(super) const NOT_MODIFIABLE: &str = "Cannot modify canceled or filled order";
/// A modify refused in validation, before HL's cancel ran: the original rests as it was
/// (live 2026-12-01, TEAL-29). Anything else is unproven.
pub(super) const MODIFY: safe_cex_engine::classify::CodeTable =
    safe_cex_engine::classify::CodeTable {
        rows: &[
            refusal(TICK_SIZE, ErrorKind::Rejected),
            refusal(NOT_MODIFIABLE, ErrorKind::Rejected),
        ],
        success: &[],
        unlisted: safe_cex_engine::classify::Verdict::Unknown(Some(ErrorKind::Rejected)),
        status: &[],
    };
/// The same for a waiting TP or SL. Live 2027-01-02 a refused price left it as it was (TEAL-1600).
/// Only for a refusal before HL's cancel, and not shown for a limit.
pub(super) const LEG_MODIFY: safe_cex_engine::classify::CodeTable =
    safe_cex_engine::classify::CodeTable {
        rows: &[
            refusal(TICK_SIZE, ErrorKind::Rejected),
            refusal(NOT_MODIFIABLE, ErrorKind::Rejected),
            refusal("Order has invalid price.", ErrorKind::Rejected),
        ],
        ..MODIFY
    };
// Official Error responses / PerpMargin is a definite per-row rejection.
// https://hyperliquid.gitbook.io/hyperliquid-docs/for-developers/api/error-responses
const PLACE_REFUSALS: [safe_cex_engine::classify::Row; 12] = [
    place_refusal("Insufficient margin to place order."),
    // BadAloPx: the normalized native row message proves post-only would match.
    // https://hyperliquid.gitbook.io/hyperliquid-docs/for-developers/api/error-responses
    safe_cex_engine::classify::Row {
        key: safe_cex_engine::classify::Key::Message(POST_ONLY),
        verdict: safe_cex_engine::classify::Verdict::RefusedCause(
            safe_cex_engine::ErrorCause::PostOnlyWouldTake,
        ),
        only: Some(safe_cex_engine::classify::Intent::Place),
    },
    place_refusal(REDUCE_ONLY),
    place_refusal("Order must have minimum value of $10."),
    place_refusal(NO_MATCH),
    place_refusal("Order has invalid price."),
    place_refusal("Order has invalid size."),
    place_refusal("Order has zero size."),
    place_refusal(super::BUILDER_UNAPPROVED),
    place_refusal("Reduce-only is invalid for spot trading."),
    // AGT-117: a spot bracket (limit or marketable entry) answers this as one row for the
    // whole group, with nothing filled or resting (live 2026-11-21, HYPE/USDC).
    place_refusal("Placing trigger orders is not enabled on spot trading yet."),
    // Live 2026-12-28 for a sized and a whole-position stop; nothing rested (TEAL-1325).
    place_refusal(PRICE_TOO_FAR),
];
const BATCH: safe_cex_engine::classify::CodeTable = safe_cex_engine::classify::CodeTable {
    rows: &PLACE_REFUSALS,
    success: &[],
    unlisted: safe_cex_engine::classify::Verdict::Unknown(Some(ErrorKind::Rejected)),
    status: &[],
};
/// A whole-position stop is sent as a Setting (its answer names no order), and HL refuses it
/// with the same words as any placement (TEAL-1325).
const FULL_POSITION: safe_cex_engine::classify::CodeTable = safe_cex_engine::classify::CodeTable {
    rows: &scoped(PLACE_REFUSALS, safe_cex_engine::classify::Intent::Setting),
    ..BATCH
};
fn row_table(reply: OrderReply) -> &'static safe_cex_engine::classify::CodeTable {
    match reply {
        OrderReply::FullPosition => &FULL_POSITION,
        _ => &BATCH,
    }
}
/// "Error placing new order during modify: …" carries the new order's own placement
/// refusal, after HL's cancel ran: the same rows, read under the modify's Amend intent.
pub(super) const MODIFY_PLACEMENT: safe_cex_engine::classify::CodeTable =
    safe_cex_engine::classify::CodeTable {
        rows: &scoped(PLACE_REFUSALS, safe_cex_engine::classify::Intent::Amend),
        ..BATCH
    };
const fn scoped<const N: usize>(
    mut rows: [safe_cex_engine::classify::Row; N],
    intent: safe_cex_engine::classify::Intent,
) -> [safe_cex_engine::classify::Row; N] {
    let mut index = 0;
    while index < N {
        rows[index].only = Some(intent);
        index += 1;
    }
    rows
}
impl Request {
    pub(crate) fn reconciliation(
        &self,
    ) -> Result<
        safe_cex_engine::request_context::ReconciliationData,
        safe_cex_engine::request_context::Error,
    > {
        let entries: Vec<_> = match &self.effect {
            Effect::Place(rows) => rows
                .iter()
                .map(|row| (row.order.symbol.clone(), row.order.client_order_id.clone()))
                .collect(),
            Effect::Cancel(rows) => rows
                .iter()
                .map(|row| (row.symbol.clone(), Some(row.id.clone())))
                .collect(),
            Effect::Modify { source, record, .. } => vec![
                (source.symbol.clone(), Some(source.id.clone())),
                (source.symbol.clone(), record.order.client_order_id.clone()),
            ],
            Effect::Leverage { symbol, .. } => vec![(symbol.clone(), None)],
            Effect::ScheduleCancel | Effect::SetReferrer => vec![],
        };
        safe_cex_engine::request_context::ReconciliationData::new(
            serde_json::to_string(&entries)
                .map_err(|_| safe_cex_engine::request_context::Error::Invalid)?,
        )
    }
}
impl Hyperliquid {
    pub(crate) fn trade_failed(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        request: Request,
        mut error: VenueError,
    ) {
        if self.takes_setting_slot(&request) {
            self.settle_setting(cx, |venue, cx| venue.trade_failed(cx, request, error));
            return;
        }
        self.trading.bring_job(|job| job.sent(&request));
        if self
            .trading
            .active
            .as_ref()
            .and_then(|job| job.custody.as_ref())
            .and_then(|c| c.context.as_ref())
            != Some(&request.context)
        {
            return;
        }
        self.restore_cancel(cx, &request.effect);
        error = self.signing_refusal(error, request.effect.changes_setting());
        if error.outcome.is_none()
            && matches!(error.kind, Some(ErrorKind::Network | ErrorKind::Timeout))
        {
            error.outcome = Some(Outcome::Unknown);
        }
        if matches!(error.outcome, Some(Outcome::NotSent | Outcome::Rejected)) {
            self.release_client_ids(&request.effect, |_| true);
        }
        if request.effect.is_referral() {
            // An account control with no order rows: nothing to reconcile.
            self.referrer_answered(cx, &Err(error.clone()));
        } else if error.outcome == Some(Outcome::Unknown) {
            self.mark_settings_uncertain(cx, &request.effect);
            self.schedule_orders(cx);
        } else if let Effect::Leverage { symbol, before, .. } = &request.effect {
            self.setting_refused(symbol, *before);
        }
        // Released transport failures are reported by the engine hook. Signing
        // failures before release remain NotSent and produce no Unknown event.
        self.finish_trade_with_reporter(cx, Err(error), UnknownReporter::Engine);
    }
    pub(crate) fn unproven_trade_evidence(
        &self,
        request: &Request,
        response: Response<'_>,
        evidence: &mut safe_cex_engine::request_context::UnprovenEvidence,
    ) {
        if let Some(job) = self.sent_job(request) {
            job.journal.evidence(job.cover.as_deref(), evidence);
        }
        if let Ok(reply) = serde_json::from_str::<Reply<'_>>(response.body)
            && reply.status == "err"
            && let Ok(message) = serde_json::from_str::<String>(reply.response.get())
        {
            evidence.venue_message(&message);
        }
    }
    pub(super) fn report_trade_failure(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        request: &Request,
        error: &ReplyError,
        native_message: Option<&str>,
    ) -> Result<(), safe_cex_engine::request_context::Error> {
        let native = safe_cex_engine::classify::Native {
            code: safe_cex_engine::classify::NativeCode::None,
            message: table_message(native_message.unwrap_or(&error.message)),
        };
        let table = if !error.uncertain
            && (self.protective_replacement_active() && known_protective_refusal(&error.message))
        {
            &PROTECTIVE_REFUSAL
        } else if request.effect.is_referral() {
            &super::referrer::REFUSALS
        } else {
            &NATIVE_ERROR
        };
        let mut fact = cx.classify_write(
            &request.context,
            table,
            Some(&native),
            error.message.clone(),
        )?;
        // HL refused the whole modify action, so its cancel never ran.
        if let Effect::Modify { source, .. } = &request.effect
            && matches!(
                fact.error().outcome,
                Some(Outcome::Rejected | Outcome::NotSent)
            )
        {
            let told = super::modify::unchanged(&source.symbol, &error.message);
            fact = cx.classify_write(&request.context, table, Some(&native), told)?;
        }
        // A refused referral code is no failure the user caused or can act on.
        let reports = request
            .effect
            .is_referral()
            .then(safe_cex_engine::request_context::RejectionReports::default);
        cx.http_write_fact(
            &request.context,
            safe_cex_engine::classify::WriteFact::Failed {
                fact: fact.clone(),
                known_effects: false,
            },
            reports,
        )?;
        if let Some(job) = self.trading.active.as_mut() {
            job.journal.record_failure(fact.error().clone());
        }
        Ok(())
    }
    pub(super) fn settle_write_rows(
        &mut self,
        request: &Request,
        statuses: &[Status],
        status: Option<u16>,
    ) {
        use safe_cex_engine::classify::{self, Intent, Native, NativeCode, Released};
        use safe_cex_engine::write_plan::{AppliedEffect, ElementResult};
        let Some(job) = self.trading.active.as_ref() else {
            return;
        };
        if !job.journal.pending() {
            return;
        }
        let idempotent_cancel = !self.spot;
        let intent = match &request.effect {
            Effect::Place(_) if request.order_reply == OrderReply::FullPosition => Intent::Setting,
            Effect::Place(_) => Intent::Place,
            Effect::Cancel(_) if idempotent_cancel || job.protection.is_some() => Intent::Cancel,
            Effect::Cancel(_) | Effect::Modify { .. } => Intent::Amend,
            Effect::ScheduleCancel | Effect::SetReferrer | Effect::Leverage { .. } => {
                Intent::Setting
            }
        };
        let count = match &request.effect {
            Effect::Place(records) => records.len(),
            Effect::Cancel(orders) => orders.len(),
            Effect::ScheduleCancel
            | Effect::SetReferrer
            | Effect::Leverage { .. }
            | Effect::Modify { .. } => 1,
        };
        let Some(status) = status else {
            if let Some(job) = self.trading.active.as_mut() {
                job.journal.record_failure(unproven("Missing native reply"));
            }
            return;
        };
        let response = Response {
            status,
            headers: "",
            body: "",
        };
        let applied = |effect, target_order_id, position_key| ElementResult::Applied {
            effect,
            target_order_id,
            position_key,
        };
        let amending = self
            .trading
            .active
            .as_ref()
            .is_some_and(|job| job.amend_source.is_some());
        let plain = self.trading.active.as_ref().is_some_and(Job::plain_cancel);
        let mut results = Vec::new();
        for row in 0..count {
            let status = if let Effect::Place(_) = &request.effect
                && matches!(statuses, [Status::Error { .. }])
            {
                statuses.first()
            } else {
                statuses.get(row)
            };
            let result = match (&request.effect, status) {
                (Effect::ScheduleCancel | Effect::SetReferrer, _) => {
                    applied(AppliedEffect::Settings, None, None)
                }
                (Effect::Leverage { symbol, .. }, _) => {
                    applied(AppliedEffect::Settings, None, Some(symbol.clone()))
                }
                (Effect::Cancel(orders), Some(Status::Text(text))) if text == "success" => {
                    applied(AppliedEffect::Cancel, Some(orders[row].id.clone()), None)
                }
                // Unproven until the order's final status is read (`cancel_check`).
                (Effect::Cancel(_), Some(Status::Error { error }))
                    if idempotent_cancel && only_terminal_cancel(error) && plain =>
                {
                    ElementResult::Unknown {
                        error: Box::new(unproven(error)),
                    }
                }
                (Effect::Cancel(orders), Some(Status::Error { error }))
                    if idempotent_cancel && only_terminal_cancel(error) && !amending =>
                {
                    applied(AppliedEffect::Cancel, Some(orders[row].id.clone()), None)
                }
                // An amend's original already ended, filled or cancelled; HL cannot say
                // which, so its journal claims no cancel.
                (Effect::Cancel(_), Some(Status::Error { error }))
                    if idempotent_cancel && only_terminal_cancel(error) =>
                {
                    ElementResult::NotSent {
                        error: Some(Box::new(
                            VenueError::new(error.as_str())
                                .kind(ErrorKind::Rejected)
                                .outcome(Outcome::Rejected)
                                .venue_message(table_message(error)),
                        )),
                    }
                }
                (_, Some(Status::Error { error })) => {
                    let native = Native {
                        code: NativeCode::None,
                        message: table_message(error),
                    };
                    let table = if self.protective_replacement_active()
                        && statuses.iter().all(|status| matches!(status, Status::Error { error } if known_protective_refusal(error)))
                    { &PROTECTIVE_REFUSAL } else { row_table(request.order_reply) };
                    // Native batch rows use table.verdict, matching classify::batch.
                    let error = Box::new(classify::error(
                        table.verdict(&native, intent),
                        intent,
                        Released::Response(&response),
                        Some(&native),
                        refusal_text(error),
                    ));
                    if matches!(error.outcome, Some(Outcome::NotSent | Outcome::Rejected)) {
                        ElementResult::NotSent { error: Some(error) }
                    } else {
                        ElementResult::Unknown { error }
                    }
                }
                (Effect::Place(_), Some(Status::Resting { resting })) => ElementResult::Placed {
                    order_ids: vec![resting.oid.to_string()],
                },
                (Effect::Place(_), Some(Status::Filled { filled })) => ElementResult::Placed {
                    order_ids: vec![filled.oid.to_string()],
                },
                (Effect::Place(records), Some(Status::Text(text)))
                    if request.order_reply == OrderReply::FullPosition
                        && text == "waitingForTrigger" =>
                {
                    applied(
                        AppliedEffect::PositionTrigger,
                        None,
                        Some(records[row].order.symbol.clone()),
                    )
                }
                (Effect::Place(_), Some(Status::Text(text)))
                    if request.order_reply == OrderReply::Attached
                        && row > 0
                        && deferred_child(text) =>
                {
                    let parent = match statuses.first() {
                        Some(Status::Resting { resting }) => Some(resting.oid.to_string()),
                        Some(Status::Filled { filled }) => Some(filled.oid.to_string()),
                        _ => None,
                    };
                    match parent {
                        Some(parent) => applied(AppliedEffect::DeferredChild, Some(parent), None),
                        None => ElementResult::Unknown {
                            error: Box::new(unproven("Deferred child has no accepted parent")),
                        },
                    }
                }
                _ => ElementResult::Unknown {
                    error: Box::new(unproven("Unknown Hyperliquid write status")),
                },
            };
            results.push(result);
        }
        let refused: Vec<bool> = results
            .iter()
            .map(|result| matches!(result, ElementResult::NotSent { .. }))
            .collect();
        self.release_client_ids(&request.effect, |row| refused[row]);
        if let Some(job) = self.trading.active.as_mut() {
            job.journal.settle(results);
        }
    }

    pub(super) fn report_trade_batch(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        request: &Request,
        statuses: &[Status],
        message: &str,
        idempotent_cancel: bool,
    ) -> Result<(), safe_cex_engine::request_context::Error> {
        use safe_cex_engine::classify::{BatchItem, Native, NativeCode, WriteFact};
        if let Effect::Leverage { .. } | Effect::ScheduleCancel | Effect::SetReferrer =
            &request.effect
        {
            return cx
                .http_write_fact(
                    &request.context,
                    WriteFact::Accepted { order_ids: vec![] },
                    None,
                )
                .map(drop);
        }
        if request.order_reply == OrderReply::FullPosition
            && matches!(statuses, [Status::Text(text)] if text == "waitingForTrigger")
        {
            return cx
                .http_write_fact(
                    &request.context,
                    WriteFact::Accepted { order_ids: vec![] },
                    None,
                )
                .map(drop);
        }
        if request.order_reply == OrderReply::Attached
            && matches!(
                statuses.first(),
                Some(Status::Resting { .. } | Status::Filled { .. })
            )
            && statuses
                .iter()
                .skip(1)
                .any(|status| matches!(status, Status::Text(text) if deferred_child(text)))
        {
            return self.report_attached_order(cx, request, statuses, message);
        }
        if let Effect::Cancel(_) = &request.effect
            && statuses.iter().all(|status| matches!(status, Status::Text(text) if text == "success")
                || matches!(status, Status::Error { error } if idempotent_cancel && only_terminal_cancel(error)))
        {
            // An already-gone row proves no cancel: the write stays pending for `cancel_check`.
            if self.trading.active.as_ref().is_some_and(Job::checks_gone)
                && statuses.iter().any(|status| matches!(status, Status::Error { .. }))
            {
                self.trading.gone_receipt = Some(cx.http_pending_cancel(&request.context)?);
                return Ok(());
            }
            return cx.http_write_fact(&request.context, WriteFact::Accepted { order_ids: vec![] }, None).map(drop);
        }
        let ids: Vec<_> = statuses
            .iter()
            .enumerate()
            .map(|(index, status)| match status {
                Status::Resting { resting } => resting.oid.to_string(),
                Status::Filled { filled } => filled.oid.to_string(),
                _ => match &request.effect {
                    Effect::Cancel(orders) => orders[index].id.clone(),
                    _ => String::new(),
                },
            })
            .collect();
        let items: Vec<_> = statuses
            .iter()
            .enumerate()
            .map(|(index, status)| match status {
                Status::Error { error } if !(idempotent_cancel && only_terminal_cancel(error)) => {
                    BatchItem::Native(Native {
                        code: NativeCode::None,
                        message: table_message(error),
                    })
                }
                Status::Text(text) => match &request.effect {
                    Effect::Cancel(_) => BatchItem::Accepted(ids[index].as_str()),
                    _ => BatchItem::Native(Native {
                        code: NativeCode::None,
                        message: if text == "waitingForFill" || text == "waitingForTrigger" {
                            "Hyperliquid pending order acknowledgement has no native order ID"
                        } else {
                            "Unknown Hyperliquid order status"
                        },
                    }),
                },
                _ => BatchItem::Accepted(ids[index].as_str()),
            })
            .collect();
        let table = if statuses.iter().all(|s| matches!(s, Status::Error { .. }))
            && (self.protective_replacement_active()
                && statuses.iter().all(
                    |s| matches!(s, Status::Error { error } if known_protective_refusal(error)),
                )) {
            &PROTECTIVE_REFUSAL
        } else {
            row_table(request.order_reply)
        };
        let message = if message.is_empty()
            && statuses
                .iter()
                .any(|status| matches!(status, Status::Text(_)))
        {
            if statuses.iter().any(|status| matches!(status, Status::Text(text) if text != "waitingForFill" && text != "waitingForTrigger")) {
                "Unknown Hyperliquid order status"
            } else {
                "Hyperliquid pending order acknowledgement has no native order ID"
            }
        } else {
            message
        };
        // Cancellation targets are existing orders, never created-order evidence.
        match &request.effect {
            Effect::Cancel(orders) => {
                let mut journal = WritePlan::new(
                    (0..orders.len())
                        .map(|index| Element {
                            index,
                            client_order_id: None,
                            role: None,
                        })
                        .collect(),
                );
                let plain = self.trading.active.as_ref().is_some_and(Job::plain_cancel);
                for (index, item) in items.iter().enumerate() {
                    let result = match item {
                        // Already gone, and the refused sibling ends the command unread.
                        BatchItem::Accepted(_)
                            if plain && matches!(statuses[index], Status::Error { .. }) =>
                        {
                            ElementResult::Unknown {
                                error: Box::new(unproven(CANCEL_UNKNOWN)),
                            }
                        }
                        BatchItem::Accepted(_) => ElementResult::Applied {
                            effect: AppliedEffect::Cancel,
                            target_order_id: Some(orders[index].id.clone()),
                            position_key: None,
                        },
                        BatchItem::Native(native) => {
                            let fact = cx.classify_write(
                                &request.context,
                                table,
                                Some(native),
                                native.message,
                            )?;
                            let mut error = fact.error().clone();
                            // The account's own limit: the next cancel would get the same answer.
                            if native.message.starts_with(REQUESTS_USED_UP) {
                                error.kind = Some(ErrorKind::RateLimited);
                            }
                            if error.outcome == Some(Outcome::Unknown) {
                                error.message = CANCEL_UNKNOWN.into();
                                ElementResult::Unknown {
                                    error: Box::new(error),
                                }
                            } else {
                                ElementResult::NotSent {
                                    error: Some(Box::new(error)),
                                }
                            }
                        }
                    };
                    journal
                        .record(index, result)
                        .map_err(|_| safe_cex_engine::request_context::Error::State)?;
                }
                let result = cx.http_write_applied_batch(
                    &request.context,
                    table,
                    statuses.len(),
                    &items,
                    message,
                    None,
                )?;
                if !matches!(
                    result,
                    safe_cex_engine::request_context::WriteResult::Accepted { .. }
                ) {
                    let job = self
                        .trading
                        .active
                        .as_mut()
                        .filter(|job| job.command == request.command && job.custody.is_some())
                        .ok_or(safe_cex_engine::request_context::Error::State)?;
                    // Keep native cancellation proof in the command's one passive journal.
                    // A later aggregate failure must not overwrite confirmed sibling rows.
                    job.journal.settle_native(journal);
                }
                Ok(result)
            }
            _ => cx.http_write_batch(
                &request.context,
                table,
                statuses.len(),
                &items,
                message,
                None,
            ),
        }
        .map(drop)
    }

    fn report_attached_order(
        &self,
        cx: &mut Cx<'_, Pending>,
        request: &Request,
        statuses: &[Status],
        message: &str,
    ) -> Result<(), safe_cex_engine::request_context::Error> {
        use safe_cex_engine::classify::{Native, NativeCode, Verdict, WriteFact};
        let ids: Vec<_> = statuses
            .iter()
            .filter_map(|status| match status {
                Status::Resting { resting } => Some(resting.oid.to_string()),
                Status::Filled { filled } => Some(filled.oid.to_string()),
                _ => None,
            })
            .collect();
        let mut failure = None;
        for (index, status) in statuses.iter().enumerate() {
            let error = match status {
                Status::Error { error } => error.as_str(),
                Status::Text(text) if index > 0 && deferred_child(text) => continue,
                Status::Text(_) => "Unknown Hyperliquid order status",
                _ => continue,
            };
            let native = Native {
                code: NativeCode::None,
                message: table_message(error),
            };
            let fact = cx.classify_write(
                &request.context,
                &BATCH,
                Some(&native),
                if message.is_empty() {
                    refusal_text(error)
                } else {
                    Cow::Borrowed(message)
                },
            )?;
            let unknown = matches!(fact.verdict(), Verdict::Unknown(_));
            if failure.is_none() || unknown {
                failure = Some(fact);
            }
            if unknown {
                break;
            }
        }
        let fact = match failure {
            Some(fact) => WriteFact::Failed {
                fact: fact.with_order_ids(&ids),
                known_effects: true,
            },
            None => WriteFact::Accepted { order_ids: ids },
        };
        cx.http_write_fact(&request.context, fact, None).map(drop)
    }
}

/// A child still waiting on its parent: an unfilled parent's child says
/// waitingForFill, a filled parent's says waitingForTrigger.
fn deferred_child(text: &str) -> bool {
    text == "waitingForFill" || text == "waitingForTrigger"
}

const PROTECTIVE_REFUSAL: safe_cex_engine::classify::CodeTable =
    safe_cex_engine::classify::CodeTable {
        rows: &[],
        success: &[],
        status: &[],
        unlisted: safe_cex_engine::classify::Verdict::Refused(ErrorKind::Rejected),
    };
pub(super) fn known_protective_refusal(message: &str) -> bool {
    let message = table_message(message);
    matches!(
        message,
        "Invalid TP/SL price." | "Price must be divisible by tick size."
    ) || BATCH.rows.iter().any(
        |row| matches!(row.key, safe_cex_engine::classify::Key::Message(text) if text == message),
    )
}

fn batch_rows(job: &Job) -> usize {
    match job.steps.front() {
        Some(Step::Places(orders)) => orders.len(),
        _ => 1,
    }
}

fn batch_orders(step: Option<Step>) -> Vec<PlaceOrderOpts> {
    match step {
        Some(Step::Place(order)) => vec![order],
        Some(Step::Places(orders)) => orders,
        _ => unreachable!("batchable jobs hold one placement step"),
    }
}
