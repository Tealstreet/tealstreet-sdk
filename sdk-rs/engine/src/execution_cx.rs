//! Venue-facing execution groups: one physical execution, several command
//! observers, each sealed once through its own root (RUST_EXECUTION_GROUPS.md).
use super::*;
use crate::execution_group::Sealed;
pub use crate::execution_group::{Joined, Window};
use crate::request_context::{Context, Error, Owner, Policy};

/// Opaque execution authority. Legs are issued with `http_leg_context` on
/// `context()`; it carries no command completion or entry rights.
#[derive(Clone, Debug, PartialEq)]
pub struct ExecutionHandle(Context);

impl ExecutionHandle {
    pub fn context(&self) -> &Context {
        &self.0
    }
}

impl crate::engine::CoreIo<'_> {
    pub(super) fn rearm_execution_timer(&mut self) {
        // Called on every HTTP completion; skip the scan when no group exists.
        let next = if self.core.request_contexts.has_executions() {
            self.core.request_contexts.next_execution_deadline()
        } else {
            None
        };
        if self.core.execution_timer.map(|(_, at)| at) == next {
            return;
        }
        if let Some((timer, _)) = self.core.execution_timer.take() {
            self.core.actions.push(Action::ClearTimer { timer });
        }
        if let Some(at_ms) = next {
            let timer = TimerId(self.next());
            self.core.actions.push(Action::SetTimer { timer, at_ms });
            self.core.execution_timer = Some((timer, at_ms));
        }
    }
}

impl<P> Cx<'_, P> {
    #[inline]
    pub fn begin_execution(
        &mut self,
        founder: &Context,
        policy: Policy,
        window: Window,
        key: &str,
    ) -> Result<ExecutionHandle, Error> {
        self.core().begin_execution(founder, policy, window, key)
    }

    #[inline]
    pub fn begin_background_execution(
        &mut self,
        background: &Context,
        policy: Policy,
        window: Window,
    ) -> Result<ExecutionHandle, Error> {
        self.core()
            .begin_background_execution(background, policy, window)
    }

    #[inline]
    pub fn begin_successor_execution(
        &mut self,
        previous: &ExecutionHandle,
        background: &Context,
        policy: Policy,
    ) -> Result<ExecutionHandle, Error> {
        self.core()
            .begin_successor_execution(previous, background, policy)
    }

    #[inline]
    pub fn join_execution(
        &mut self,
        execution: &ExecutionHandle,
        root: &Context,
        key: &str,
    ) -> Result<Joined, Error> {
        self.core().join_execution(execution, root, key)
    }

    /// Retire only this observer; siblings and shared physical work continue.
    pub fn detach_execution_observer(
        &mut self,
        root: &Context,
        error: impl Into<VenueError>,
    ) -> Result<(), Error> {
        self.validate_preflight_ready_owner(root.owner())?;
        let sealed = self
            .io
            .core
            .request_contexts
            .detach_observer(root, error.into())?;
        self.finish_sealed(vec![sealed]);
        Ok(())
    }

    /// Seal every live observer once with its projected result, in the exact
    /// delivery callback of one of this execution's legs.
    pub fn complete_execution(
        &mut self,
        execution: &ExecutionHandle,
        project: impl FnMut(&str) -> Result<String, VenueError>,
    ) -> Result<(), Error> {
        if self
            .io
            .core
            .http_delivery
            .as_ref()
            .is_none_or(|delivery| delivery.context.owner() != execution.0.owner())
        {
            return Err(Error::Revoked);
        }
        // Owners already past their deadline time out before any projection.
        self.sweep_executions();
        let sealed = self
            .io
            .core
            .request_contexts
            .seal_execution(&execution.0, project)?;
        self.finish_sealed(sealed);
        Ok(())
    }

    #[inline]
    pub fn execution_progress(
        &mut self,
        execution: &ExecutionHandle,
        receipts: Vec<OrderIdentityReceipt>,
    ) -> Result<(), Error> {
        self.core().execution_progress(execution, receipts)
    }

    /// Seal every live observer with one error, outside any delivery or in
    /// one of this execution's own deliveries.
    pub fn abort_execution(
        &mut self,
        execution: &ExecutionHandle,
        error: impl Into<VenueError>,
    ) -> Result<(), Error> {
        self.validate_preflight_ready_owner(execution.0.owner())?;
        if self
            .io
            .core
            .request_contexts
            .planned_execution_root(&execution.0)
        {
            return Err(Error::Invalid);
        }
        if self
            .io
            .core
            .http_delivery
            .as_ref()
            .is_some_and(|delivery| delivery.context.owner() != execution.0.owner())
        {
            return Err(Error::Revoked);
        }
        self.sweep_executions();
        let error = error.into();
        let sealed = self
            .io
            .core
            .request_contexts
            .seal_execution(&execution.0, |_| Err(error.clone()))?;
        self.finish_sealed(sealed);
        Ok(())
    }

    /// Publication gate for this exact execution leg, before any codec,
    /// native-cache or Store change. Grants no send or completion rights.
    pub fn validate_execution_read_delivery(
        &self,
        execution: &ExecutionHandle,
        leg: &Context,
    ) -> Result<(), Error> {
        let delivery = self.io.core.http_delivery.as_ref().ok_or(Error::Revoked)?;
        if delivery.context != *leg
            || leg.owner() != execution.0.owner()
            || !matches!(leg.owner(), Owner::Execution { .. })
        {
            return Err(Error::Revoked);
        }
        self.io.core.request_contexts.validate(leg, self.now)
    }

    #[inline]
    fn finish_sealed(&mut self, sealed: Vec<Sealed>) {
        self.core().finish_sealed(sealed)
    }

    #[inline]
    pub(super) fn sweep_executions(&mut self) {
        self.core().sweep_executions()
    }
}

impl crate::engine::CoreCx<'_> {
    /// Begin a read execution founded by this command's genuine entry root.
    /// The execution bound is capped by the founder and never raised later.
    pub fn begin_execution(
        &mut self,
        founder: &Context,
        policy: Policy,
        window: Window,
        key: &str,
    ) -> Result<ExecutionHandle, Error> {
        if !self.entry_callback(founder) {
            return Err(Error::Revoked);
        }
        // A tracked caller-wait root stays a plain Command Read owner.
        if self.io.core.request_contexts.tracked_owner(founder) {
            return Err(Error::Invalid);
        }
        if !self.io.core.next_id.available(1) {
            return Err(Error::Capacity);
        }
        let identity = self.io.reserve_ids(1).ok_or(Error::Capacity)?.start;
        let root = self
            .io
            .core
            .request_contexts
            .begin_execution(identity, founder, policy, window, key, self.now)?;
        self.io.rearm_execution_timer();
        Ok(ExecutionHandle(root))
    }

    /// Begin a read execution rooted in a live background read, which keeps
    /// its own publication rights. Commands may join; none founds it.
    pub fn begin_background_execution(
        &mut self,
        background: &Context,
        policy: Policy,
        window: Window,
    ) -> Result<ExecutionHandle, Error> {
        if self.io.core.http_delivery.is_some() || !self.io.core.next_id.available(1) {
            return Err(if self.io.core.http_delivery.is_some() {
                Error::Revoked
            } else {
                Error::Capacity
            });
        }
        let identity = self.io.reserve_ids(1).ok_or(Error::Capacity)?.start;
        let root = self
            .io
            .core
            .request_contexts
            .begin_background_execution(identity, background, policy, window, self.now)?;
        self.io.rearm_execution_timer();
        Ok(ExecutionHandle(root))
    }

    /// The next read of the same account adopts owners that joined after
    /// `previous` was released; owners already past their deadline time out
    /// once. A retired `previous` (nothing queued) is `Revoked`: begin afresh.
    pub fn begin_successor_execution(
        &mut self,
        previous: &ExecutionHandle,
        background: &Context,
        policy: Policy,
    ) -> Result<ExecutionHandle, Error> {
        if self.io.core.http_delivery.is_some() {
            return Err(Error::Revoked);
        }
        if !self.io.core.next_id.available(1) {
            return Err(Error::Capacity);
        }
        let identity = self.io.reserve_ids(1).ok_or(Error::Capacity)?.start;
        let (root, sealed) = self.io.core.request_contexts.begin_successor_execution(
            identity,
            &previous.0,
            background,
            policy,
            self.now,
        )?;
        self.finish_sealed(sealed);
        Ok(ExecutionHandle(root))
    }

    /// Join with this command's genuine entry root. No new attempt is made and
    /// the execution bound is unchanged.
    pub fn join_execution(
        &mut self,
        execution: &ExecutionHandle,
        root: &Context,
        key: &str,
    ) -> Result<Joined, Error> {
        if !self.entry_callback(root) {
            return Err(Error::Revoked);
        }
        if self.io.core.request_contexts.tracked_owner(root) {
            return Err(Error::Invalid);
        }
        // #4464 CodeRabbit: a joiner with a host send authority holds no guard of a signature
        // already begun, so its revocation could return while that signature is made
        #[cfg(not(target_arch = "wasm32"))]
        if let crate::request_context::Owner::Command { id, .. } = root.owner()
            && self
                .io
                .core
                .request_contexts
                .command_authority(id)
                .is_some()
            && self.io.core.signing_for(execution.0.owner())
        {
            return Err(Error::State);
        }
        self.sweep_executions();
        let joined =
            self.io
                .core
                .request_contexts
                .join_execution(&execution.0, root, key, self.now)?;
        self.io.rearm_execution_timer();
        Ok(joined)
    }

    /// Publish order identities to every live observer, in the exact delivery
    /// callback of one of this execution's legs; late joiners replay them.
    pub fn execution_progress(
        &mut self,
        execution: &ExecutionHandle,
        receipts: Vec<OrderIdentityReceipt>,
    ) -> Result<(), Error> {
        if self
            .io
            .core
            .http_delivery
            .as_ref()
            .is_none_or(|delivery| delivery.context.owner() != execution.0.owner())
        {
            return Err(Error::Revoked);
        }
        // Owners already past their deadline time out before any progress.
        self.sweep_executions();
        let observers = self
            .io
            .core
            .request_contexts
            .execution_progress(&execution.0, receipts)?;
        for (command, _, receipts) in observers {
            self.command_progress(command, receipts);
        }
        Ok(())
    }

    #[inline]
    fn entry_callback(&self, root: &Context) -> bool {
        self.core_ref().entry_callback(root)
    }

    fn finish_sealed(&mut self, sealed: Vec<Sealed>) {
        for seal in sealed {
            // Entry-owned observer roots are retained until this exact seal.
            let root = self
                .io
                .core
                .request_contexts
                .observer_authority(&seal)
                .expect("retained observer root");
            let finished = if seal.projected {
                let (success, projected) =
                    self.io
                        .core
                        .request_contexts
                        .seal_projected(seal.command, &root, seal.result);
                self.finish_sealed_command(seal.command, success, projected)
            } else {
                self.finish_command_as(seal.command, seal.result, Some(&root), true)
            };
            assert!(finished.is_ok(), "observer seal {finished:?}");
        }
        self.io.revoke_unsent_execution_legs();
        self.io.rearm_execution_timer();
    }

    /// Engine-owned expiry and post-callback sweep; one terminal path.
    pub(super) fn sweep_executions(&mut self) {
        if !self.io.core.request_contexts.has_executions() {
            self.io.core.request_contexts.clear_retired_roots();
            return;
        }
        let sealed = self.io.core.request_contexts.expire_executions(self.now);
        self.finish_sealed(sealed);
    }
}

impl crate::engine::CoreRef<'_> {
    /// Begin/join run only in the observer command's own genuine callback,
    /// in addition to the registry's exact root/issuer/generation checks.
    fn entry_callback(&self, root: &Context) -> bool {
        matches!(root.owner(), Owner::Command { id, .. } if self.io.entry_bound(id))
            && self.io.core.http_delivery.is_none()
    }
}

#[cfg(feature = "http-plans")]
impl<P> Cx<'_, P> {
    /// Admit the founder's retained Preflight as a Plan owned by a new
    /// execution, in one transaction. The founder becomes that execution's
    /// first observer; the returned root is its own (detach/completion only,
    /// never a send right) and is bounded by the Plan root. Followers join
    /// with `join_execution`. A refusal leaves no Plan, group, root or id.
    pub fn begin_planned_execution(
        &mut self,
        preflight: &crate::request_context::Preflight,
        steps: &[crate::request_context::plan::StepBound<'_>],
        policy: crate::request_context::PlanPolicy,
        window: Window,
        key: &str,
    ) -> Result<(crate::request_context::Plan, ExecutionHandle, Context), Error> {
        if window != Window::UntilTerminal {
            return Err(Error::Invalid);
        }
        let Owner::Command { id: founder, .. } = preflight.owner() else {
            return Err(Error::Invalid);
        };
        // A #1949 receipt cap is command-only: a capped Preflight never founds
        // a shared execution, refused before any group, credit or identity.
        if self
            .io
            .core
            .request_contexts
            .preflight_receipt_cap(preflight)?
            .is_some()
        {
            return Err(Error::Invalid);
        }
        self.io
            .core
            .request_contexts
            .prepare_planned_execution(founder, key)?;
        let shared = policy.clone();
        let (plan, moved) = self.admit_physical_plan(preflight, steps, policy)?;
        let (_, founder_root) = moved.expect("physical admission");
        let root = self
            .io
            .core
            .request_contexts
            .begin_planned_execution(&plan, &shared, &founder_root, key, None, self.now)
            .expect("reserved before Plan admission");
        self.io.core_io().rearm_execution_timer();
        Ok((plan, ExecutionHandle(root), founder_root))
    }

    #[inline]
    // Only some feature combinations call this.
    #[cfg_attr(feature = "http-plans", allow(dead_code))]
    pub(super) fn finish_physical_plan(&mut self, owner: Owner, retired: Vec<RequestId>) {
        self.core().finish_physical_plan(owner, retired)
    }

    #[inline]
    // Only some feature combinations call this.
    #[cfg_attr(feature = "http-plans", allow(dead_code))]
    pub(super) fn seal_planned_execution(
        &mut self,
        plan: &crate::request_context::Plan,
        fanout: Vec<(Result<String, VenueError>, Vec<String>)>,
        sealed: Vec<Sealed>,
    ) {
        self.core().seal_planned_execution(plan, fanout, sealed)
    }

    /// Fail every physical Plan left with no observer, outside any delivery:
    /// its unsent work was already revoked and nothing may be published.
    pub(super) fn fail_orphaned_plans(&mut self) {
        if !self.io.core.request_contexts.has_planned_executions() {
            return;
        }
        while let Some(plan) = self.io.core.request_contexts.orphaned_plan() {
            let failed = self.fail_plan(&plan, VenueError::new("No execution observer remains"));
            assert!(failed.is_ok(), "orphaned Plan seal {failed:?}");
        }
    }
}

#[cfg(feature = "http-plans")]
impl crate::engine::CoreCx<'_> {
    /// Retire a sealed physical Plan owner. It has no command: no notice,
    /// order lock or entry completion; observers are sealed separately.
    pub(super) fn finish_physical_plan(&mut self, owner: Owner, retired: Vec<RequestId>) {
        self.io.retire_physical_owner(owner, retired);
        if !self.io.core.request_contexts.finish_physical(owner) {
            self.io.core.http_owner_poison = true;
            panic!("HTTP physical owner retirement bookkeeping failed");
        }
    }

    /// Called once from the Plan seal: every surviving observer receives the
    /// terminal and reports prepared for it before the seal (observers past
    /// their own bound already timed out then).
    pub(super) fn seal_planned_execution(
        &mut self,
        plan: &crate::request_context::Plan,
        mut fanout: Vec<(Result<String, VenueError>, Vec<String>)>,
        mut sealed: Vec<Sealed>,
    ) {
        self.io
            .core
            .request_contexts
            .seal_planned_execution(plan, &mut fanout, &mut sealed);
        for (seal, (_, reports)) in sealed.iter().zip(fanout) {
            for report in reports {
                self.command_error(seal.command, report);
            }
        }
        self.finish_sealed(sealed);
    }
}

#[cfg(feature = "serial-plans")]
impl<P> Cx<'_, P> {
    /// `admit_serial_plan` as the physical Plan of a new row-attributed
    /// execution whose founder owns rows `0..rows` of its first write. Before
    /// that write is issued, `adopt_planned_observer` adds parked commands'
    /// rows; every observer is sealed with only its own rows' outcomes.
    pub fn begin_serial_row_execution(
        &mut self,
        preflight: &crate::request_context::Preflight,
        first: crate::request_context::plan::SerialCall,
        policy: crate::request_context::plan::SerialPolicy,
        key: &str,
        rows: usize,
    ) -> Result<
        (
            crate::request_context::Plan,
            crate::request_context::plan::Slot,
            ExecutionHandle,
            Context,
        ),
        Error,
    > {
        let Owner::Command { id: founder, .. } = preflight.owner() else {
            return Err(Error::Invalid);
        };
        if rows == 0
            || rows > crate::execution_group::MAX_ROWS
            || self
                .io
                .core
                .request_contexts
                .preflight_receipt_cap(preflight)?
                .is_some()
            || self.io.core.request_contexts.inherits_uncertainty(founder)
        {
            return Err(Error::Invalid);
        }
        self.io
            .core
            .request_contexts
            .prepare_planned_execution(founder, key)?;
        let (plan, slot, moved) = self.admit_serial_plan_owned(preflight, first, policy, true)?;
        let (_, founder_root) = moved.expect("physical admission");
        let shared = self
            .io
            .core
            .request_contexts
            .unissued_plan_policy(&plan, self.now)
            .expect("admitted above");
        let root = self
            .io
            .core
            .request_contexts
            .begin_planned_execution(&plan, &shared, &founder_root, key, Some(0..rows), self.now)
            .expect("reserved before Plan admission");
        self.io.core_io().rearm_execution_timer();
        Ok((plan, slot, ExecutionHandle(root), founder_root))
    }

    /// In the founder's custody, before the Plan's first write is issued:
    /// move `follower`'s exact parked write Preflight (holding nothing, same
    /// credential and intent, no earlier evidence) into this execution as the
    /// observer of the next `rows`. Its returned root completes nothing itself.
    pub fn adopt_planned_observer(
        &mut self,
        plan: &crate::request_context::Plan,
        follower: &crate::request_context::Preflight,
        key: &str,
        rows: std::ops::Range<usize>,
    ) -> Result<Context, Error> {
        self.validate_preflight_ready_owner(plan.owner())?;
        if self.io.core.http_delivery.is_some() || !self.now.is_finite() {
            return Err(Error::Revoked);
        }
        // Every refusal precedes the root's identity.
        self.io.core.request_contexts.adoptable_observer(
            plan,
            follower,
            key,
            rows.clone(),
            self.now,
        )?;
        if !self.io.core.next_id.available(1) {
            return Err(Error::Capacity);
        }
        let leg = self.io.reserve_ids(1).ok_or(Error::Capacity)?.start;
        let (root, timer) = self
            .io
            .core
            .request_contexts
            .adopt_observer(plan, follower, key, rows, leg, self.now)?;
        if let Some(timer) = timer {
            self.io
                .core
                .actions
                .push(crate::Action::ClearTimer { timer });
        }
        self.io.core_io().rearm_execution_timer();
        Ok(root)
    }

    /// `done_plan` for a row-attributed Plan: the venue's complete per-row
    /// outcomes, each accepted, from which every observer takes its own IDs.
    pub fn done_row_plan(
        &mut self,
        plan: &crate::request_context::Plan,
        rows: Vec<crate::write_plan::ElementOutcome>,
    ) -> Result<(), Error> {
        let total = self
            .io
            .core
            .request_contexts
            .planned_observer_rows(plan)
            .map(|(_, total)| total)
            .ok_or(Error::Invalid)?;
        let mut ids = Vec::new();
        for row in &rows {
            match &row.result {
                crate::write_plan::ElementResult::Placed { order_ids } => {
                    ids.extend(order_ids.iter().cloned())
                }
                crate::write_plan::ElementResult::Applied { .. } => {}
                _ => return Err(Error::Invalid),
            }
        }
        if rows.len() != total {
            return Err(Error::Invalid);
        }
        let data = serde_json::to_string(&ids).map_err(|_| Error::Invalid)?;
        self.io
            .core
            .request_contexts
            .stage_row_success(plan, Some(rows));
        let result = self.done_plan(plan, data);
        self.io.core.request_contexts.stage_row_success(plan, None);
        result
    }
}
