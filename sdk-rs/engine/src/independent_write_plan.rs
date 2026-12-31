//! Bounded independent cancellation work under the original command journal.
use super::*;
use crate::{Action, TimerId};

pub(super) struct IndependentWrites {
    deadline: f64,
    remaining: usize,
    timer: TimerId,
    pub(super) native_requests: Option<Vec<crate::RequestId>>,
}

impl ContextRegistry {
    pub(in crate::engine) fn independent_timer_deadline(&self, timer: TimerId) -> Option<f64> {
        self.commands.values().find_map(|owner| {
            #[cfg(feature = "http-plans")]
            if matches!(owner.phase, CommandPhase::Retiring(_)) {
                return None;
            }
            let plan = owner.independent.as_ref()?;
            (plan.timer == timer).then_some(plan.deadline)
        })
    }

    pub(in crate::engine) fn native_request_deadline(
        &self,
        request: crate::RequestId,
    ) -> Option<f64> {
        self.commands.values().find_map(|owner| {
            let plan = owner.independent.as_ref()?;
            plan.native_requests
                .as_ref()?
                .contains(&request)
                .then_some(plan.deadline)
        })
    }

    pub(in crate::engine) fn independent_deadline(&self, owner: Owner) -> Option<f64> {
        self.owner_entry(owner)?
            .independent
            .as_ref()
            .map(|plan| plan.deadline)
    }

    pub(in crate::engine) fn validate_independent_deadline(
        &self,
        owner: Owner,
        now: f64,
    ) -> Result<(), Error> {
        if self
            .independent_deadline(owner)
            .is_some_and(|deadline| now >= deadline)
        {
            return Err(Error::TimedOut);
        }
        Ok(())
    }

    pub(in crate::engine) fn independent_failure(&self, delivery: &Delivery) -> Option<VenueError> {
        let owner = self.owner_entry(delivery.context.owner())?;
        owner.independent.as_ref()?;
        owner
            .writes
            .as_ref()?
            .failed_attempt_error(delivery.attempt.request)
            .ok()
    }

    #[cfg(feature = "serial-plans")]
    pub(in crate::engine) fn independent_live(&self, owner: Owner) -> bool {
        self.owner_entry(owner)
            .is_some_and(|owner| owner.independent.is_some())
    }

    pub(in crate::engine) fn independent_timer(
        &self,
        command: crate::CommandId,
    ) -> Option<TimerId> {
        Some(self.commands.get(&command)?.independent.as_ref()?.timer)
    }

    pub(in crate::engine) fn native_independent_requests(
        &self,
        command: crate::CommandId,
    ) -> &[crate::RequestId] {
        self.commands
            .get(&command)
            .and_then(|owner| owner.independent.as_ref())
            .and_then(|plan| plan.native_requests.as_deref())
            .unwrap_or(&[])
    }

    pub(in crate::engine) fn native_independent(&self, owner: Owner) -> bool {
        self.owner_entry(owner)
            .and_then(|owner| owner.independent.as_ref())
            .is_some_and(|plan| plan.native_requests.is_some())
    }

    pub(in crate::engine) fn expired_independent(&self, now: f64) -> Option<Owner> {
        self.commands.iter().find_map(|(id, owner)| {
            #[cfg(feature = "http-plans")]
            if matches!(owner.phase, CommandPhase::Retiring(_)) {
                return None;
            }
            let plan = owner.independent.as_ref()?;
            (now >= plan.deadline).then_some(Owner::Command {
                id: *id,
                generation: owner.generation,
            })
        })
    }

    pub(in crate::engine) fn validate_independent_credit(
        &self,
        context: &Context,
        now: f64,
    ) -> Result<(), Error> {
        self.validate_independent_deadline(context.owner(), now)?;
        if let Some(plan) = self
            .owner_entry(context.owner())
            .and_then(|owner| owner.independent.as_ref())
        {
            if plan.native_requests.is_some() {
                return Err(Error::Invalid);
            }
            if plan.remaining == 0 {
                return Err(Error::Capacity);
            }
        }
        Ok(())
    }

    /// Whether the bounded work, if any, still has a physical call to give.
    #[cfg(feature = "http-plans")]
    pub(in crate::engine) fn independent_credit_left(&self, owner: Owner) -> Result<(), Error> {
        self.owner_entry(owner)
            .and_then(|owner| owner.independent.as_ref())
            .is_none_or(|plan| plan.remaining > 0)
            .then_some(())
            .ok_or(Error::Capacity)
    }

    pub(in crate::engine) fn spend_independent(&mut self, context: &Context) {
        if let Some(plan) = self
            .owner_entry_mut(context.owner())
            .and_then(|owner| owner.independent.as_mut())
        {
            plan.remaining -= 1;
        }
    }
}

impl<P> Cx<'_, P> {
    /// Bound a native cancellation queue without changing its wire/signing codec.
    /// Admission is restricted to original Cancel dispatch; native journals retain
    /// their write facts, while the engine owns deadline, credits and retirement.
    pub fn admit_native_independent_writes(
        &mut self,
        calls: usize,
        timeout_ms: u32,
    ) -> Result<Context, Error> {
        // a raw request under the command root that no host authority guards (TEAL-872)
        if self.io.core.fences_command_writes
            || !self.io.core.native_independent_write_plans
            || !self.io.core.independent_write_plans
            || !self
                .io
                .core
                .request_contexts
                .dispatch
                .is_some_and(|(_, intent)| intent == crate::classify::Intent::Cancel)
            || calls == 0
            || calls > 120
            || timeout_ms == 0
            || timeout_ms > 120_000
        {
            return Err(Error::Invalid);
        }
        let root = self
            .admit_http_command(Policy {
                operation: Operation::Mutation,
                credential: None,
                timeout_ms,
                pacing: None,
                retry: crate::request_context::RetryPolicy::Never,
            })
            .map_err(|_| Error::Invalid)?;
        let mut requests = Vec::new();
        if requests.try_reserve_exact(calls).is_err() {
            let _ = self.fail_context(&root, Error::Capacity.venue_error());
            return Err(Error::Capacity);
        }
        let timer = TimerId(self.io.next());
        let deadline = root.deadline();
        self.io
            .core
            .request_contexts
            .owner_entry_mut(root.owner())
            .unwrap()
            .independent = Some(Box::new(IndependentWrites {
            deadline,
            remaining: calls,
            timer,
            native_requests: Some(requests),
        }));
        self.io.core.actions.push(Action::SetTimer {
            timer,
            at_ms: deadline,
        });
        Ok(root)
    }

    /// Check before every native send, including deferred login and pacing work.
    pub fn validate_native_independent_writes(&self, root: &Context) -> Result<(), Error> {
        self.io.core.request_contexts.validate(root, self.now)?;
        let plan = self
            .io
            .core
            .request_contexts
            .owner_entry(root.owner())
            .and_then(|owner| owner.independent.as_ref())
            .ok_or(Error::Revoked)?;
        if plan.native_requests.is_none() {
            return Err(Error::Invalid);
        }
        if self.now >= plan.deadline {
            return Err(Error::TimedOut);
        }
        if plan.remaining == 0 {
            return Err(Error::Capacity);
        }
        Ok(())
    }

    /// Queue one exact native physical attempt under the retained lease. Native
    /// signing may decorate this request afterward; no other owner's ID can bind.
    #[allow(clippy::too_many_arguments)]
    pub fn request_native_independent(
        &mut self,
        root: &Context,
        method: crate::Method,
        url: String,
        headers: Vec<(&'static str, String)>,
        body: Option<String>,
        pending: P,
    ) -> Result<crate::RequestId, (P, Error)> {
        if let Err(error) = self.validate_native_independent_writes(root) {
            return Err((pending, error));
        }
        let request = self.request(method, url, headers, body, pending);
        let plan = self
            .io
            .core
            .request_contexts
            .owner_entry_mut(root.owner())
            .unwrap()
            .independent
            .as_mut()
            .unwrap();
        plan.native_requests.as_mut().unwrap().push(request);
        plan.remaining -= 1;
        let timeout = (plan.deadline - self.now).floor().max(1.) as u32;
        self.request_timeout(request, timeout);
        Ok(request)
    }

    /// Retain a finite cancellation cleanup plan on this exact command. Repeated
    /// calls keep the first deadline and credits; they never replenish either.
    /// Activate only from a native delivery: an entry proven cancelled unfilled, or one found no
    /// longer open, whose fill must be read before its stops are touched. End it afterwards
    /// with `end_independent_writes`.
    pub fn plan_independent_writes(
        &mut self,
        context: &Context,
        calls: usize,
        timeout_ms: u32,
    ) -> Result<(), Error> {
        self.core()
            .plan_independent_writes(context, calls, timeout_ms)
    }

    /// Let a placement's serial Plan go on after an unconfirmed write, for calls that do not
    /// depend on that answer. Take it before the write is sent, while nothing is uncertain.
    /// Bounded and never replenished as above; it grants no resend of the unconfirmed write.
    #[cfg(feature = "serial-plans")]
    pub fn plan_independent_placements(
        &mut self,
        plan: &crate::request_context::Plan,
        calls: usize,
        timeout_ms: u32,
    ) -> Result<(), Error> {
        self.core()
            .plan_independent_placements(plan, calls, timeout_ms)
    }

    /// Give the bounded work back once its cleanup, or the read it was taken for, has settled:
    /// the calls after it are the caller's own again, under the command's own bounds. Kept while
    /// any write is uncertain, because only independent siblings may follow one.
    pub fn end_independent_writes(&mut self, context: &Context) -> bool {
        self.core().end_independent_writes(context)
    }

    /// Whether this exact engine-issued owner retains bounded independent work.
    pub fn independent_write_plan_active(&self, context: &Context) -> bool {
        context.issued_by(&self.io.core.request_contexts.issuer)
            && self
                .io
                .core
                .request_contexts
                .independent_deadline(context.owner())
                .is_some()
    }

    pub(in crate::engine) fn with_independent_write_failure(
        &mut self,
        error: VenueError,
        callback: impl FnOnce(&mut Self, VenueError),
    ) {
        let delivery = self.io.core.http_delivery.clone().expect("failure custody");
        #[cfg(feature = "http-plans")]
        if let Some(plan) = self
            .io
            .core
            .request_contexts
            .plan_from_context(&delivery.context)
        {
            let _ = self.with_independent_plan_failure(&plan, error, callback);
            return;
        }
        // Retire the failed leg before lending the callback fresh sibling work.
        // Its journal row remains, and its old retry handle is now revoked.
        self.io.retire_http_leg(&delivery.context);
        self.io
            .core
            .request_contexts
            .contexts
            .remove(&delivery.context.leg());
        callback(self, error.clone());
        let owner = self
            .io
            .core
            .request_contexts
            .owner_entry(delivery.context.owner());
        if let Some(owner) = owner.filter(|owner| owner.pending == 0) {
            let root = owner
                .context_root()
                .expect("legacy independent root")
                .clone();
            let _ = self.fail_context(&root, error);
        }
    }
}

impl crate::engine::CoreCx<'_> {
    pub(in crate::engine) fn plan_independent_writes(
        &mut self,
        context: &Context,
        calls: usize,
        timeout_ms: u32,
    ) -> Result<(), Error> {
        self.io.core.request_contexts.validate(context, self.now)?;
        if !self.io.core.independent_write_plans {
            return Err(Error::Invalid);
        }
        if !matches!(context.owner(), Owner::Command { .. }) {
            return Err(Error::Invalid);
        }
        let delivery = self.io.core.http_delivery.as_ref().ok_or(Error::Revoked)?;
        if delivery.context != *context || !context.same_issuer(&delivery.context) {
            return Err(Error::Revoked);
        }
        let owner = self
            .io
            .core
            .request_contexts
            .owner_entry(context.owner())
            .ok_or(Error::Revoked)?;
        if owner.intent != Some(crate::classify::Intent::Cancel)
            || calls == 0
            || calls > 120
            || timeout_ms == 0
            || timeout_ms > 120_000
        {
            return Err(Error::Invalid);
        }
        if owner.independent.is_some() {
            return self
                .io
                .core
                .request_contexts
                .validate_independent_deadline(context.owner(), self.now);
        }
        if context.operation() == Operation::Mutation {
            owner
                .writes
                .as_ref()
                .ok_or(Error::State)?
                .validate_independent_origin(delivery.attempt.request)?;
        }
        let bound = owner.context_root().map_or(f64::MAX, Context::deadline);
        #[cfg(feature = "http-plans")]
        let bound = self
            .io
            .core
            .request_contexts
            .plan_from_context(context)
            .map_or(bound, |plan| bound.min(plan.deadline()));
        let deadline = (self.now + f64::from(timeout_ms)).min(bound);
        self.retain_independent(context.owner(), calls, deadline)
    }

    fn end_independent_writes(&mut self, context: &Context) -> bool {
        let contexts = &mut self.io.core.request_contexts;
        if !context.issued_by(&contexts.issuer) {
            return false;
        }
        let Some(owner) = contexts.owner_entry_mut(context.owner()) else {
            return false;
        };
        if owner.intent != Some(crate::classify::Intent::Cancel)
            || (owner.independent.as_ref()).is_none_or(|plan| plan.native_requests.is_some())
            || !(owner.writes.as_mut()).is_some_and(CommandWrites::settle_independent)
        {
            return false;
        }
        let timer = owner.independent.take().expect("checked above").timer;
        self.io.core.actions.push(Action::ClearTimer { timer });
        true
    }

    #[cfg(feature = "serial-plans")]
    fn plan_independent_placements(
        &mut self,
        plan: &crate::request_context::Plan,
        calls: usize,
        timeout_ms: u32,
    ) -> Result<(), Error> {
        if !self.io.core.independent_write_plans
            || calls == 0
            || calls > 120
            || timeout_ms == 0
            || timeout_ms > 120_000
        {
            return Err(Error::Invalid);
        }
        let contexts = &self.io.core.request_contexts;
        contexts.validate_plan_owner(plan, self.now)?;
        let owner = contexts.owner_entry(plan.owner()).ok_or(Error::Revoked)?;
        if owner.intent != Some(crate::classify::Intent::Place) {
            return Err(Error::Invalid);
        }
        if owner.independent.is_some() {
            return Ok(());
        }
        if let Some(writes) = owner.writes.as_ref() {
            writes.validate_serial_continuation(None)?;
        }
        let deadline = (self.now + f64::from(timeout_ms)).min(plan.deadline());
        self.retain_independent(plan.owner(), calls, deadline)
    }

    fn retain_independent(
        &mut self,
        owner_id: Owner,
        calls: usize,
        deadline: f64,
    ) -> Result<(), Error> {
        let owner = self
            .io
            .core
            .request_contexts
            .owner_entry_mut(owner_id)
            .unwrap();
        if let Some(writes) = owner.writes.as_mut() {
            writes.reserve_independent(calls)?;
        }
        let timer = TimerId(self.io.next());
        let owner = self
            .io
            .core
            .request_contexts
            .owner_entry_mut(owner_id)
            .unwrap();
        owner.independent = Some(Box::new(IndependentWrites {
            deadline,
            remaining: calls,
            timer,
            native_requests: None,
        }));
        self.io.core.actions.push(Action::SetTimer {
            timer,
            at_ms: deadline,
        });
        Ok(())
    }
}

impl<V: crate::Venue> crate::Engine<V> {
    pub(in crate::engine) fn expire_independent_writes(&mut self, now: f64) {
        if !V::independent_write_plans() || !now.is_finite() {
            return;
        }
        while let Some(owner) = self.io.core.request_contexts.expired_independent(now) {
            if V::native_independent_write_plans()
                && self.io.core.request_contexts.native_independent(owner)
            {
                let Owner::Command { id, .. } = owner else {
                    unreachable!()
                };
                let requests = self
                    .io
                    .core
                    .request_contexts
                    .native_independent_requests(id)
                    .to_vec();
                for request in requests {
                    let pending = self.io.pending.remove(&request);
                    let unsent = self.io.core_io().retire_native_independent_request(request);
                    if let Some(pending) = pending {
                        let mut cx = Cx {
                            now,
                            store: &mut self.store,
                            io: &mut self.io,
                        };
                        let error = VenueError::new("Cancellation cleanup reached its deadline")
                            .kind(crate::ErrorKind::Timeout);
                        if unsent {
                            self.venue.on_sign_error(
                                &mut cx,
                                pending.value,
                                error.outcome(crate::Outcome::NotSent),
                            );
                        } else {
                            self.venue.on_http_failed(&mut cx, pending.value, error);
                        }
                    }
                }
                if self.io.core.request_contexts.native_independent(owner) {
                    self.venue.on_native_independent_expired(
                        &mut Cx {
                            now,
                            store: &mut self.store,
                            io: &mut self.io,
                        },
                        owner,
                        VenueError::new("Cancellation cleanup reached its deadline")
                            .kind(crate::ErrorKind::Timeout),
                    );
                }
            }
            while let Some((request, timer)) =
                self.io
                    .core
                    .managed_http
                    .iter()
                    .find_map(|(request, managed)| {
                        (managed.delivery().context.owner() == owner)
                            .then_some((*request, managed.timer))
                    })
            {
                if !self.expire_http_timer(now, &crate::Event::TimerFired { timer }) {
                    break;
                }
                if self.io.core.managed_http.contains_key(&request) {
                    break;
                }
            }
            if self
                .io
                .core
                .request_contexts
                .independent_deadline(owner)
                .is_none()
            {
                continue;
            }
            let error = self.venue.independent_write_expired(
                &Cx {
                    now,
                    store: &mut self.store,
                    io: &mut self.io,
                },
                owner,
                VenueError::new("Cancellation cleanup reached its deadline")
                    .kind(crate::ErrorKind::Timeout),
            );
            let mut cx = Cx {
                now,
                store: &mut self.store,
                io: &mut self.io,
            };
            #[cfg(feature = "http-plans")]
            if let Owner::Command { id, .. } = owner
                && let Some(CancelAuthority::Plan(plan)) =
                    cx.io.core.request_contexts.cancel_authority(id)
            {
                cx.fail_plan_owned(&plan, error)
                    .expect("live independent Plan");
                continue;
            }
            let Owner::Command { id, .. } = owner else {
                unreachable!("command cleanup owner");
            };
            let Some(CancelAuthority::Context(root)) =
                cx.io.core.request_contexts.cancel_authority(id)
            else {
                panic!("live independent command");
            };
            cx.fail_context(&root, error)
                .expect("live independent command");
            self.venue.discard_unproven_http_command(owner);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{RequestId, Store};

    struct NativeProbe {
        root: Option<Context>,
        retire: bool,
    }
    impl crate::Venue for NativeProbe {
        type Pending = ();
        fn http_plans() -> bool {
            cfg!(feature = "http-plans")
        }
        fn independent_write_plans() -> bool {
            true
        }
        fn native_independent_write_plans() -> bool {
            true
        }
        fn start(&mut self, _: &mut Cx<'_, ()>) {}
        fn on_open(&mut self, _: &mut Cx<'_, ()>, _: crate::SocketId) {}
        fn on_message(&mut self, _: &mut Cx<'_, ()>, _: crate::SocketId, _: &str) {}
        fn on_close(&mut self, _: &mut Cx<'_, ()>, _: crate::SocketId, _: u16) {}
        fn on_response(&mut self, _: &mut Cx<'_, ()>, _: (), _: crate::Response<'_>) {}
        fn on_request_failed(&mut self, _: &mut Cx<'_, ()>, _: (), _: &str) {}
        fn on_timer(&mut self, _: &mut Cx<'_, ()>, _: TimerId) {
            panic!("cleanup timer leaked")
        }
        fn on_command(&mut self, _: &mut Cx<'_, ()>, _: crate::Command) {}
        fn on_sign_error(&mut self, cx: &mut Cx<'_, ()>, _: (), error: VenueError) {
            if self.retire {
                cx.fail_context(self.root.as_ref().unwrap(), error).unwrap();
            }
        }
        fn book(&self, _: &str) -> Option<&crate::book::Book> {
            None
        }
        fn books(&self) -> Box<dyn Iterator<Item = (&str, &crate::book::Book)> + '_> {
            Box::new(std::iter::empty())
        }
    }
    fn native_probe(retire: bool) -> crate::Engine<NativeProbe> {
        let mut engine = crate::test_support::seeded_engine(NativeProbe { root: None, retire });
        engine.io.core.request_contexts.dispatch = Some((7, crate::classify::Intent::Cancel));
        engine.io.begin_command_entry(Some(7));
        let root = Cx {
            now: 1.,
            io: &mut engine.io,
            store: &mut engine.store,
        }
        .admit_native_independent_writes(2, 50)
        .unwrap();
        engine.io.end_command_entry();
        engine.io.core.dispatch_now = 1.;
        engine.venue.root = Some(root);
        engine
    }
    #[test]
    fn independent_retirement_during_dispatch_drops_locally_queued_native_packets() {
        struct Refused;
        impl crate::SignStep for Refused {
            fn prepare(
                &mut self,
                _: &mut Action,
                _: &crate::DispatchContext<'_>,
            ) -> Result<crate::signing::SignRequest, crate::signing::SignError> {
                Err(crate::signing::SignError::Refused)
            }
            fn apply(
                &mut self,
                _: &mut Action,
                _: &crate::signing::SignResult,
            ) -> Result<(), crate::signing::SignError> {
                unreachable!()
            }
            fn freshness_ms(&self) -> f64 {
                1000.
            }
        }
        for retire in [false, true] {
            let mut engine = native_probe(retire);
            let root = engine.venue.root.clone().unwrap();
            let mut cx = Cx {
                now: 1.,
                io: &mut engine.io,
                store: &mut engine.store,
            };
            for index in 0..2 {
                let id = cx
                    .request_native_independent(
                        &root,
                        crate::Method::Post,
                        format!("https://example.test/cancel/{index}"),
                        vec![],
                        None,
                        (),
                    )
                    .unwrap();
                if index == 0 {
                    cx.sign_http(id, Box::new(Refused));
                }
            }
            let legacy = cx.request(
                crate::Method::Get,
                "https://example.test/read".into(),
                vec![],
                None,
                (),
            );
            let actions: Vec<_> = engine.drain_actions().collect();
            assert_eq!(
                actions
                    .iter()
                    .filter(|a| matches!(a, Action::BoundedHttp { .. }))
                    .count(),
                usize::from(!retire)
            );
            assert_eq!(
                actions
                    .iter()
                    .filter(|a| matches!(a, Action::Http(r) if r.id == legacy))
                    .count(),
                1
            );
            assert!(
                !actions
                    .iter()
                    .any(|a| matches!(a, Action::Http(r) if r.id != legacy))
            );
            assert_eq!(
                actions
                    .iter()
                    .filter(|a| matches!(
                        a,
                        Action::Notice(crate::Notice::CommandFailed { command: 7, .. })
                    ))
                    .count(),
                usize::from(retire)
            );
        }
    }
    #[test]
    fn independent_early_cleanup_timer_rearms_the_same_fixed_deadline() {
        let mut engine = native_probe(false);
        let timer = engine
            .io
            .core
            .request_contexts
            .independent_timer(7)
            .unwrap();
        engine.drain_actions().for_each(drop);
        engine.handle(50.5, crate::Event::TimerFired { timer });
        assert!(
            engine.drain_actions().any(
                |a| matches!(a, Action::SetTimer { timer: same, at_ms: 51. } if same == timer)
            )
        );
        let owner = engine.io.core.request_contexts.commands.get(&7).unwrap();
        assert_eq!(owner.independent.as_ref().unwrap().remaining, 2);
        engine.handle(51., crate::Event::TimerFired { timer });
        let actions: Vec<_> = engine.drain_actions().collect();
        assert_eq!(
            actions
                .iter()
                .filter(|a| matches!(
                    a,
                    Action::Notice(crate::Notice::CommandFailed { command: 7, .. })
                ))
                .count(),
            1
        );
        assert!(
            !actions
                .iter()
                .any(|a| matches!(a, Action::SetTimer { timer: same, .. } if *same == timer))
        );
    }

    fn mutation() -> Policy {
        Policy {
            operation: Operation::Mutation,
            credential: None,
            timeout_ms: 120_000,
            pacing: None,
            retry: crate::request_context::RetryPolicy::Never,
        }
    }

    #[test]
    fn credits_and_deadline_never_refresh_and_new_legs_keep_the_bound() {
        let mut io = crate::engine::Io::<()>::default();
        let mut store = Store::default();
        let mut cx = Cx {
            now: 1.,
            io: &mut io,
            store: &mut store,
        };
        cx.io.core.independent_write_plans = true;
        cx.io.core.request_contexts.dispatch = Some((7, crate::classify::Intent::Cancel));
        let root = cx.http_context(Scope::Command(7), mutation()).unwrap();
        let read = cx
            .http_leg_context(
                &root,
                Policy {
                    operation: Operation::Read,
                    ..mutation()
                },
            )
            .unwrap();
        cx.io.core.http_delivery = Some(Delivery {
            context: read.clone(),
            attempt: Attempt {
                request: RequestId(100),
                generation: 1,
            },
        });
        cx.plan_independent_writes(&read, 2, 50).unwrap();
        cx.now = 10.;
        cx.plan_independent_writes(&read, 120, 120_000).unwrap();
        assert_eq!(
            cx.io
                .core
                .request_contexts
                .independent_deadline(root.owner()),
            Some(51.)
        );
        let first = cx.http_leg_context(&root, mutation()).unwrap();
        assert_eq!(first.deadline(), 51.);
        cx.io
            .core
            .request_contexts
            .register_attempt(&first, RequestId(101), 10.)
            .unwrap();
        assert!(
            cx.io
                .core
                .request_contexts
                .register_attempt(&first, RequestId(999), 10.)
                .is_err()
        );
        let second = cx.http_leg_context(&root, mutation()).unwrap();
        cx.io
            .core
            .request_contexts
            .register_attempt(&second, RequestId(102), 10.)
            .unwrap();
        let extra = cx.http_leg_context(&root, mutation()).unwrap();
        assert_eq!(
            cx.io
                .core
                .request_contexts
                .register_attempt(&extra, RequestId(103), 10.),
            Err(Error::Capacity)
        );
        cx.now = 51.;
        assert_eq!(cx.http_leg_context(&root, mutation()), Err(Error::TimedOut));
    }

    #[test]
    fn only_the_current_cancel_owner_can_activate_independent_work() {
        let mut io = crate::engine::Io::<()>::default();
        let mut store = Store::default();
        let mut cx = Cx {
            now: 1.,
            io: &mut io,
            store: &mut store,
        };
        cx.io.core.independent_write_plans = true;
        cx.io.core.request_contexts.dispatch = Some((7, crate::classify::Intent::Amend));
        let root = cx.http_context(Scope::Command(7), mutation()).unwrap();
        let read = cx
            .http_leg_context(
                &root,
                Policy {
                    operation: Operation::Read,
                    ..mutation()
                },
            )
            .unwrap();
        assert_eq!(
            cx.plan_independent_writes(&read, 2, 50),
            Err(Error::Revoked)
        );
        cx.io.core.http_delivery = Some(Delivery {
            context: read.clone(),
            attempt: Attempt {
                request: RequestId(100),
                generation: 1,
            },
        });
        assert_eq!(
            cx.plan_independent_writes(&read, 2, 50),
            Err(Error::Invalid)
        );
        assert_eq!(
            cx.plan_independent_writes(&root, 2, 50),
            Err(Error::Revoked)
        );
        assert!(
            cx.io
                .core
                .request_contexts
                .independent_deadline(root.owner())
                .is_none()
        );
        assert!(
            cx.io
                .core
                .actions
                .iter()
                .all(|action| !matches!(action, Action::SetTimer { .. }))
        );
    }
    /// TEAL-872 (Claude r4 2, #4426): a venue declaring its command writes fenced admits no
    /// native independent writes, raw requests under the command root that no host authority
    /// guards; the control admits them.
    #[test]
    fn a_fenced_venue_admits_no_native_independent_writes() {
        for fenced in [true, false] {
            let mut io = crate::engine::Io::<()>::default();
            let mut store = Store::default();
            let mut cx = Cx {
                now: 1.,
                io: &mut io,
                store: &mut store,
            };
            cx.io.core.independent_write_plans = true;
            cx.io.core.native_independent_write_plans = true;
            cx.io.core.fences_command_writes = fenced;
            cx.io.core.request_contexts.dispatch = Some((7, crate::classify::Intent::Cancel));
            cx.io.begin_command_entry(Some(7));
            let admitted = cx.admit_native_independent_writes(2, 50);
            assert_eq!(admitted.is_err(), fenced, "fenced={fenced}");
        }
    }
    #[test]
    fn native_lease_keeps_fixed_credits_and_retires_every_request_on_completion() {
        let mut io = crate::engine::Io::<()>::default();
        let mut store = Store::default();
        let mut cx = Cx {
            now: 1.,
            io: &mut io,
            store: &mut store,
        };
        cx.io.core.independent_write_plans = true;
        cx.io.core.native_independent_write_plans = true;
        cx.io.core.request_contexts.dispatch = Some((7, crate::classify::Intent::Cancel));
        cx.io.begin_command_entry(Some(7));
        let root = cx.admit_native_independent_writes(2, 50).unwrap();
        for _ in 0..2 {
            let request = cx
                .request_native_independent(
                    &root,
                    crate::Method::Post,
                    "https://example.test/cancel".into(),
                    vec![],
                    None,
                    (),
                )
                .unwrap();
            assert!(cx.io.pending.contains_key(&request));
            cx.io.core.incoming.insert(
                request,
                crate::engine::Incoming {
                    status: 200,
                    headers: String::new(),
                    splitter: None,
                    body: b"partial".to_vec(),
                },
            );
        }
        assert_eq!(
            cx.validate_native_independent_writes(&root),
            Err(Error::Capacity)
        );
        assert_eq!(root.deadline(), 51.);
        cx.done_context(&root, "[]".into()).unwrap();
        assert!(cx.io.pending.is_empty());
        assert!(cx.io.core.incoming.is_empty());
        assert_eq!(
            cx.validate_native_independent_writes(&root),
            Err(Error::Revoked)
        );
        assert!(cx.io.core.actions.iter().any(|action| matches!(
            action,
            Action::Notice(crate::Notice::CommandDone { command: 7, .. })
        )));
        assert!(
            !cx.io
                .core
                .actions
                .iter()
                .any(|action| matches!(action, Action::Http(_)))
        );
    }

    #[test]
    fn native_lease_refuses_other_intents_and_exact_deadline_sends() {
        let mut io = crate::engine::Io::<()>::default();
        let mut store = Store::default();
        let mut cx = Cx {
            now: 1.,
            io: &mut io,
            store: &mut store,
        };
        cx.io.core.independent_write_plans = true;
        cx.io.core.native_independent_write_plans = true;
        cx.io.core.request_contexts.dispatch = Some((7, crate::classify::Intent::Amend));
        assert_eq!(
            cx.admit_native_independent_writes(2, 50),
            Err(Error::Invalid)
        );
        cx.io.core.request_contexts.dispatch = Some((7, crate::classify::Intent::Cancel));
        cx.io.begin_command_entry(Some(7));
        let root = cx.admit_native_independent_writes(2, 50).unwrap();
        cx.now = 51.;
        assert_eq!(
            cx.request_native_independent(
                &root,
                crate::Method::Post,
                "https://example.test/cancel".into(),
                vec![],
                None,
                ()
            ),
            Err(((), Error::TimedOut))
        );
        assert!(cx.io.pending.is_empty());
    }
    #[cfg(feature = "serial-plans")]
    #[test]
    fn planned_independent_cleanup_keeps_original_bound_and_expires_only_once() {
        use crate::request_context::{
            PlanPolicy, PreflightPolicy, PreflightPurpose,
            plan::{CallBound, RetryWindow, StepBound},
        };
        let mut engine = crate::test_support::seeded_engine(NativeProbe {
            root: None,
            retire: false,
        });
        engine.io.core.request_contexts.dispatch = Some((7, crate::classify::Intent::Cancel));
        engine.io.begin_command_entry(Some(7));
        let mut cx = Cx {
            now: 1.,
            io: &mut engine.io,
            store: &mut engine.store,
        };
        let credential = crate::request_context::Credential {
            slot: crate::CredentialSlot::Primary,
            reference: crate::signing::KeyRef("fixture".into()),
        };
        let preflight = cx
            .begin_preflight(PreflightPolicy {
                purpose: PreflightPurpose::ReadOnly,
                read_credential: Some(credential.clone()),
                write_credential: None,
            })
            .unwrap();
        let plan = cx
            .admit_plan(
                &preflight,
                &[
                    StepBound {
                        wait_ms: 0,
                        calls: &[CallBound {
                            timeout_ms: 100,
                            attempts: 1,
                            retry_window: RetryWindow::Shared,
                            after_refusal: &[],
                        }],
                    },
                    StepBound {
                        wait_ms: 0,
                        calls: &[CallBound {
                            timeout_ms: 200,
                            attempts: 1,
                            retry_window: RetryWindow::Shared,
                            after_refusal: &[],
                        }],
                    },
                ],
                PlanPolicy {
                    independent_calls: false,
                    operation: Operation::Read,
                    credential: Some(credential),
                    pacing: None,
                    retry: crate::request_context::RetryPolicy::Never,
                },
            )
            .unwrap();
        let slot = cx.plan_slots(&plan).unwrap().remove(0);
        let read = cx.plan_leg_context(&plan, &slot).unwrap();
        cx.io.core.http_delivery = Some(Delivery {
            context: read.clone(),
            attempt: Attempt {
                request: RequestId(100),
                generation: 1,
            },
        });
        cx.now = 20.;
        cx.plan_independent_writes(&read, 2, 120_000).unwrap();
        assert_eq!(
            cx.io
                .core
                .request_contexts
                .independent_deadline(plan.owner()),
            Some(plan.deadline())
        );
        assert_eq!(plan.deadline(), 301.);
        assert_eq!(read.deadline(), 101.);
        cx.now = 30.;
        cx.plan_independent_writes(&read, 120, 120_000).unwrap();
        assert_eq!(
            cx.io
                .core
                .request_contexts
                .independent_deadline(plan.owner()),
            Some(301.)
        );
        cx.io.core.http_delivery = None;
        cx.io.end_command_entry();
        engine.expire_independent_writes(301.);
        engine.expire_independent_writes(302.);
        assert!(
            engine
                .io
                .core
                .request_contexts
                .expired_independent(302.)
                .is_none()
        );
        assert_eq!(
            engine
                .io
                .core
                .actions
                .iter()
                .filter(|action| matches!(
                    action,
                    Action::Notice(crate::Notice::CommandFailed { command: 7, .. })
                ))
                .count(),
            1
        );
    }
}
