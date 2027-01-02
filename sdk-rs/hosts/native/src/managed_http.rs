//! Prepared resources stay in the same actor that claims and hands off HTTP.
#[cfg(feature = "http-mutation-barriers")]
#[path = "managed_http_group.rs"]
mod group;
use super::*;
use crate::transport::SendRefusal;
use safe_cex_engine::VenueError;
use safe_cex_engine::request_context::{Claim, Error, HttpAction, Permit, Preparation, Prepared};
use std::sync::atomic::{AtomicU64, Ordering};

/// Dropping any generation cancels only its own asynchronous work.
pub(super) struct Task(pub(super) AbortHandle);
impl Drop for Task {
    fn drop(&mut self) {
        self.0.abort();
    }
}

enum Resource {
    Preparing {
        token: Preparation,
        _task: Task,
    },
    Prepared {
        token: Preparation,
        id: u64,
        packet: Box<dyn PreparedHttp>,
    },
    Bound {
        token: Preparation,
        permit: Permit,
        packet: Box<dyn BoundHttp>,
        _wake: Option<Task>,
    },
    InFlight {
        token: Preparation,
        _task: Task,
    },
}
impl Resource {
    fn token(&self) -> Preparation {
        match self {
            Self::Preparing { token, .. }
            | Self::Prepared { token, .. }
            | Self::Bound { token, .. }
            | Self::InFlight { token, .. } => *token,
        }
    }
}

#[derive(Default)]
pub(super) struct Requests {
    resources: HashMap<RequestId, Resource>,
    next: u64,
}
impl Requests {
    pub(super) fn clear(&mut self) {
        self.resources.clear();
    }
}

/// A command's send authority on a venue whose engine cannot hold one (`Venue::names_command_writes`): asked as
/// each of its writes leaves, never kept while one is signed.
pub(super) struct WriteGuard {
    authority: safe_cex_engine::CommandAuthority,
    /// An edit may be a cancel and a placement, in either order. Once its first write left, the rest goes too:
    /// stopping in between could leave the position with two stops or with none.
    finishes: bool,
    /// The write that began it, or [`NONE_BEGUN`].
    begun: AtomicU64,
}
const NONE_BEGUN: u64 = u64::MAX;

const UNMATCHED_WRITE: &str = "This order could not be matched to its command, so it was not sent";

impl WriteGuard {
    pub(super) fn new(authority: safe_cex_engine::CommandAuthority, command: &Command) -> Self {
        let finishes = matches!(
            command,
            Command::AmendOrder { .. } | Command::AmendOrderWithSymbol { .. }
        );
        Self {
            authority,
            finishes,
            begun: AtomicU64::new(NONE_BEGUN),
        }
    }

    fn check(&self, request: RequestId) -> Option<CommandFence> {
        let begun = self.begun.load(Ordering::Acquire);
        if self.finishes && begun != NONE_BEGUN && begun != request.0 {
            return None;
        }
        self.begun.store(request.0, Ordering::Release);
        let authority = self.authority.clone();
        Some(std::sync::Arc::new(move || {
            authority()
                .map(drop)
                .ok_or("The account changed before this order was sent")
        }))
    }

    /// `request` never left, so nothing of the command has begun with it.
    pub(super) fn not_sent(&self, request: RequestId) {
        let _ =
            self.begun
                .compare_exchange(request.0, NONE_BEGUN, Ordering::AcqRel, Ordering::Acquire);
    }
}

impl<V: Venue, T: Transport> Host<V, T> {
    pub(super) fn forget_fences(&mut self, command: safe_cex_engine::CommandId) {
        self.command_fences.remove(&command);
        self.command_guards.remove(&command);
    }

    fn write_not_sent(&self, request: RequestId) {
        for guard in self.command_guards.values() {
            guard.not_sent(request);
        }
    }

    /// The transport proved that `request` never left.
    pub(super) fn settle_not_sent(&mut self, now: f64, request: RequestId, refusal: SendRefusal) {
        self.write_not_sent(request);
        let unmatched = refusal == SendRefusal::Authority(UNMATCHED_WRITE);
        let (reason, error) = refusal.into_parts();
        if unmatched {
            // `http_not_sent` takes a write without a command for a read, which would leave it unknown. This
            // settles an unmanaged one and leaves a managed one to the call below.
            self.engine
                .legacy_http_not_sent(now, request, reason, error.clone());
        }
        self.engine.http_not_sent(now, request, reason, error);
    }

    /// The combined send authority of every command this write belongs to.
    fn write_fence(&self, request: RequestId) -> Option<CommandFence> {
        if self.command_fences.is_empty() && self.command_guards.is_empty() {
            return None;
        }
        // it may belong to a guarded command, so it is refused rather than sent unchecked
        if !self.command_guards.is_empty() && self.engine.http_write_unnamed(request) {
            return Some(std::sync::Arc::new(|| Err(UNMATCHED_WRITE)));
        }
        let commands = self.engine.http_write_commands(request);
        let fences = commands
            .iter()
            .filter_map(|command| self.command_fences.get(command).cloned());
        let guards = commands
            .iter()
            .filter_map(|command| self.command_guards.get(command)?.check(request));
        let checks: Vec<_> = fences.chain(guards).collect();
        (!checks.is_empty()).then(|| {
            std::sync::Arc::new(move || checks.iter().try_for_each(|check| check())) as CommandFence
        })
    }

    fn check_write_fence(&self, request: RequestId) -> Result<(), &'static str> {
        self.write_fence(request).map_or(Ok(()), |check| check())
    }

    fn dispatch_http_packet(
        &self,
        request: RequestId,
        packet: Box<dyn BoundHttp>,
    ) -> Result<AbortHandle, SendRefusal> {
        packet.dispatch_with_fence(self.events.clone(), self.write_fence(request))
    }

    /// The request budget refused `request` before any of it left.
    pub(super) fn settle_budget_refused(&mut self, now: f64, request: RequestId) {
        self.write_not_sent(request);
        self.engine.legacy_http_budget_refused(
            now,
            request,
            crate::transport::REQUEST_BUDGET_MESSAGE,
        );
    }

    /// Every preparation fails before its send, so the write never left and begins no edit.
    fn preparation_failed(&mut self, preparation: Preparation, reason: Error, error: VenueError) {
        self.write_not_sent(preparation.attempt().request);
        self.engine
            .http_preparation_failed((self.clock)(), preparation, reason, error);
    }

    fn refuse_expired_write(&mut self, preparation: Preparation, message: &'static str) {
        self.preparation_failed(
            preparation,
            Error::Revoked,
            VenueError::new(message).outcome(safe_cex_engine::error::Outcome::NotSent),
        );
    }

    pub(super) fn execute_legacy_http(
        &mut self,
        request: safe_cex_engine::HttpRequest,
        deadline: Option<f64>,
    ) {
        let class = self
            .engine
            .legacy_http_budget_class(request.id, &request.url);
        let startup =
            self.engine.private_startup_pending() || !self.engine.store().loaded().markets;
        let fence = (request.method != safe_cex_engine::Method::Get)
            .then(|| self.write_fence(request.id))
            .flatten();
        self.transport.request_account(
            request,
            deadline,
            class,
            startup,
            fence,
            self.events.clone(),
        );
    }

    pub(super) fn execute_websocket_write(
        &mut self,
        binding: safe_cex_engine::WebSocketWriteBinding,
    ) {
        let Some(socket) = self.engine.websocket_write_socket(&binding) else {
            return;
        };
        let preparation = binding.preparation();
        let request = preparation.attempt().request;
        if let Err(message) = self.check_write_fence(request) {
            self.refuse_expired_write(preparation, message);
            return;
        }
        let writer = self
            .sockets
            .get(&socket)
            .and_then(|_| self.socket_writers.get(&socket).cloned());
        let Some(writer) = writer else {
            self.preparation_failed(
                preparation,
                Error::Revoked,
                VenueError::new("WebSocket write transport is unavailable"),
            );
            return;
        };
        let mut binding = Some(binding);
        let mut released = false;
        let mut refused = None;
        let result = writer.try_write(request, &mut |handoff| {
            if let Err(message) = self.check_write_fence(request) {
                refused = Some(message);
                return;
            }
            let Some(binding) = binding.take() else {
                return;
            };
            released = self
                .engine
                .claim_websocket_write((self.clock)(), binding, handoff)
                .is_ok();
        });
        if let Some(message) = refused {
            self.refuse_expired_write(preparation, message);
        } else if binding.is_some() {
            let error = if matches!(result, Err(WebSocketWriteError::BudgetRefused)) {
                VenueError::new(crate::transport::REQUEST_BUDGET_MESSAGE)
                    .kind(safe_cex_engine::ErrorKind::RateLimited)
            } else {
                VenueError::new("WebSocket writer is not ready; no frame sent")
            };
            self.preparation_failed(preparation, Error::Revoked, error);
        } else if released && let Err(error) = result {
            let message = match error {
                WebSocketWriteError::NotReady => {
                    "WebSocket writer refused the claimed frame".into()
                }
                WebSocketWriteError::BudgetRefused => {
                    crate::transport::REQUEST_BUDGET_MESSAGE.into()
                }
                WebSocketWriteError::Send(message) => message,
            };
            self.engine.handle(
                (self.clock)(),
                Event::HttpFailed {
                    request,
                    error: &message,
                },
            );
        }
    }

    pub(super) fn execute_managed_http(&mut self, action: HttpAction) {
        match action {
            HttpAction::Prepare {
                preparation,
                intent,
                request,
            } => {
                if !self.engine.http_preparation_pending(preparation) {
                    return;
                }
                if self
                    .managed_http
                    .resources
                    .get(&request.id)
                    .is_some_and(|resource| resource.token() == preparation)
                {
                    return;
                }
                let request_id = request.id;
                let request_class = self
                    .engine
                    .http_request_class(preparation)
                    .expect("live preparation has a class");
                let future = self.transport.prepare_http_account(
                    request,
                    intent,
                    request_class,
                    self.engine.private_startup_pending() || !self.engine.store().loaded().markets,
                    self.engine.http_request_write_owned(preparation),
                );
                let events = self.events.clone();
                let task = tokio::spawn(async move {
                    let result = tokio::select! {
                        biased;
                        _ = events.closed() => return,
                        result = future => result,
                    };
                    let _ = events.send(HostEvent::HttpPrepared(preparation, result));
                });
                self.managed_http.resources.insert(
                    request_id,
                    Resource::Preparing {
                        token: preparation,
                        _task: Task(task.abort_handle()),
                    },
                );
            }
            HttpAction::Bind {
                preparation,
                permit,
                request,
            } => {
                let request_id = request.id;
                if !self
                    .managed_http
                    .resources
                    .get(&request_id)
                    .is_some_and(|resource| {
                        matches!(resource,
                        Resource::Prepared {token, id, ..}
                        if *token == preparation && *id == permit.prepared_id())
                    })
                {
                    return;
                }
                let Some(Resource::Prepared { packet, .. }) =
                    self.managed_http.resources.remove(&request_id)
                else {
                    return;
                };
                match packet.bind(request) {
                    Ok(packet) => {
                        self.managed_http.resources.insert(
                            request_id,
                            Resource::Bound {
                                token: preparation,
                                permit,
                                packet,
                                _wake: None,
                            },
                        );
                        self.claim_http_resource(request_id);
                    }
                    Err(error) => self.fail_http_preparation(preparation, error),
                }
            }
            #[cfg(feature = "http-mutation-barriers")]
            HttpAction::BindGroup { permit, members } => self.bind_http_group(permit, members),
            #[cfg(not(feature = "http-mutation-barriers"))]
            HttpAction::BindGroup { members, .. } => {
                if let Some(member) = members.first() {
                    self.fail_http_preparation(
                        member.preparation,
                        HttpPrepareError::Invalid("HTTP Mutation barriers unsupported by host"),
                    );
                }
            }
            HttpAction::Cancel {
                preparation,
                signing,
            } => {
                if let Some(attempt) = signing {
                    self.signing_tasks.remove(&attempt);
                }
                let request = preparation.attempt().request;
                if self
                    .managed_http
                    .resources
                    .get(&request)
                    .is_some_and(|resource| resource.token() == preparation)
                {
                    self.managed_http.resources.remove(&request);
                }
            }
        }
    }

    pub(super) fn complete_http_preparation(
        &mut self,
        preparation: Preparation,
        result: Result<Box<dyn PreparedHttp>, HttpPrepareError>,
    ) {
        let request = preparation.attempt().request;
        if !self.engine.http_preparation_pending(preparation)
            || !self
                .managed_http
                .resources
                .get(&request)
                .is_some_and(|resource| {
                    matches!(resource,
                    Resource::Preparing {token, ..} if *token == preparation)
                })
        {
            return;
        }
        self.managed_http.resources.remove(&request);
        match result {
            Ok(packet) => {
                let Some(id) = self.managed_http.next.checked_add(1) else {
                    self.preparation_failed(
                        preparation,
                        Error::Capacity,
                        VenueError::new("HTTP preparation identities exhausted"),
                    );
                    return;
                };
                self.managed_http.next = id;
                self.managed_http.resources.insert(
                    request,
                    Resource::Prepared {
                        token: preparation,
                        id,
                        packet,
                    },
                );
                self.engine.http_prepared(
                    (self.clock)(),
                    preparation,
                    Prepared {
                        id,
                        expires_at: None,
                    },
                );
            }
            Err(error) => self.fail_http_preparation(preparation, error),
        }
    }

    fn fail_http_preparation(&mut self, preparation: Preparation, error: HttpPrepareError) {
        let (reason, kind) = match error {
            HttpPrepareError::Expired | HttpPrepareError::ExpiredWithBudget(_) => {
                (Error::TimedOut, safe_cex_engine::ErrorKind::Timeout)
            }
            HttpPrepareError::BudgetRefused => {
                (Error::Invalid, safe_cex_engine::ErrorKind::RateLimited)
            }
            HttpPrepareError::Unsupported => {
                (Error::Invalid, safe_cex_engine::ErrorKind::Unsupported)
            }
            HttpPrepareError::Invalid(_) => {
                (Error::Invalid, safe_cex_engine::ErrorKind::InvalidInput)
            }
            HttpPrepareError::Transport(_) => (Error::State, safe_cex_engine::ErrorKind::Network),
        };
        self.preparation_failed(
            preparation,
            reason,
            VenueError::new(error.message()).kind(kind),
        );
    }

    pub(super) fn wake_http(&mut self, preparation: Preparation, permit: Permit) {
        let request = preparation.attempt().request;
        if self.managed_http.resources.get(&request).is_some_and(|resource| matches!(resource,
            Resource::Bound {token, permit: current, ..} if *token == preparation && *current == permit))
        {
            self.claim_http_resource(request);
        }
    }

    fn claim_http_resource(&mut self, request: RequestId) {
        let Some(resource) = self.managed_http.resources.remove(&request) else {
            return;
        };
        let Resource::Bound {
            token,
            permit,
            packet,
            ..
        } = resource
        else {
            self.managed_http.resources.insert(request, resource);
            return;
        };
        // Every fallible resource check precedes the shared final admission.
        if !packet.ready() {
            self.fail_http_preparation(token, HttpPrepareError::Expired);
            return;
        }
        if let Err(message) = self.check_write_fence(request) {
            self.refuse_expired_write(token, message);
            return;
        }
        let now = (self.clock)();
        match self.engine.claim_http(now, permit) {
            Ok(Claim::Released(_)) => {
                // The transport keeps the command fence until its send begins.
                let task = match self.dispatch_http_packet(request, packet) {
                    Ok(task) => task,
                    Err(refusal) => {
                        self.settle_not_sent((self.clock)(), request, refusal);
                        return;
                    }
                };
                self.managed_http.resources.insert(
                    request,
                    Resource::InFlight {
                        token,
                        _task: Task(task),
                    },
                );
            }
            Ok(Claim::WaitUntil(at)) => {
                let events = self.events.clone();
                let delay = Duration::from_secs_f64((at - now).max(0.) / 1_000.);
                let deadline = tokio::time::Instant::now() + delay;
                let wake = tokio::spawn(async move {
                    tokio::time::sleep_until(deadline).await;
                    let _ = events.send(HostEvent::HttpWake(token, permit));
                });
                self.managed_http.resources.insert(
                    request,
                    Resource::Bound {
                        token,
                        permit,
                        packet,
                        _wake: Some(Task(wake.abort_handle())),
                    },
                );
            }
            Err(_) => {} // The engine owns settlement/reprepare and callbacks.
        }
    }
}

#[cfg(test)]
#[path = "managed_http_tests.rs"]
pub(crate) mod tests;

#[cfg(test)]
#[path = "managed_http_not_sent_tests.rs"]
mod not_sent_tests;
