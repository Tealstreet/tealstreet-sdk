use super::*;
use safe_cex_engine::ControlFrame;
use safe_cex_engine::request_context::{
    Context, HttpRelease, Operation, Pacing, Policy, RetryPolicy, Scope,
};
use safe_cex_engine::{Cx, HttpRequest, Method, Response, book::Book};
use std::sync::{
    Arc, Mutex, OnceLock,
    atomic::{AtomicUsize, Ordering},
};
use tokio::sync::oneshot;

#[derive(Debug)]
struct Pending(Context);
#[derive(Default)]
struct Probe {
    signed: bool,
    /// Issues no reads at start; a `FetchLeverage` for "signed" issues one signed request it owns.
    command_signed: bool,
    responses: usize,
    failures: usize,
    releases: Vec<HttpRelease>,
    errors: Vec<VenueError>,
}
impl Venue for Probe {
    type Pending = Pending;
    fn fences_command_writes() -> bool {
        true
    }
    fn http_pacing(&self) -> &[Pacing] {
        &[Pacing {
            group: 1,
            minimum_gap_ms: 450.,
        }]
    }
    fn start(&mut self, cx: &mut Cx<'_, Pending>) {
        if self.command_signed {
            return;
        }
        for _ in 0..2 {
            let context = cx
                .http_context(
                    Scope::Background,
                    Policy {
                        operation: Operation::Read,
                        credential: self.signed.then(|| {
                            safe_cex_engine::request_context::Credential {
                                slot: safe_cex_engine::CredentialSlot::Primary,
                                reference: safe_cex_engine::signing::KeyRef("fixture".into()),
                            }
                        }),
                        timeout_ms: 5_000,
                        pacing: Some(Pacing {
                            group: 1,
                            minimum_gap_ms: 450.,
                        }),
                        retry: RetryPolicy::Never,
                    },
                )
                .unwrap();
            if self.signed {
                cx.request_signed_managed(
                    context.clone(),
                    None,
                    Method::Post,
                    "https://venue.test/read".into(),
                    Some("{}".into()),
                    Box::new(Recipe),
                    Pending(context),
                )
            } else {
                cx.request_managed(
                    context.clone(),
                    None,
                    Method::Post,
                    "https://venue.test/read".into(),
                    Some("{}".into()),
                    Pending(context),
                )
            }
            .unwrap();
        }
    }
    fn http_release() -> safe_cex_engine::HttpRelease<Self> {
        safe_cex_engine::HttpRelease::Mutable(|this, _, release| {
            this.releases.push(*release);
            Ok(safe_cex_engine::request_context::Admission::Unscheduled)
        })
    }
    fn on_http_preparation_failed(
        &mut self,
        _: &mut Cx<'_, Pending>,
        _: Pending,
        _: Error,
        error: VenueError,
    ) {
        self.failures += 1;
        self.errors.push(error);
    }
    fn on_response(&mut self, cx: &mut Cx<'_, Pending>, pending: Pending, _: Response<'_>) {
        self.responses += 1;
        cx.finish_http_context(&pending.0).unwrap();
    }
    fn on_request_failed(&mut self, _: &mut Cx<'_, Pending>, _: Pending, _: &str) {
        self.failures += 1;
    }
    fn on_open(&mut self, _: &mut Cx<'_, Pending>, _: SocketId) {}
    fn on_message(&mut self, _: &mut Cx<'_, Pending>, _: SocketId, _: &str) {}
    fn on_close(&mut self, _: &mut Cx<'_, Pending>, _: SocketId, _: u16) {}
    fn on_timer(&mut self, _: &mut Cx<'_, Pending>, _: TimerId) {
        panic!("engine-owned timer leaked");
    }
    fn on_command(&mut self, cx: &mut Cx<'_, Pending>, command: Command) {
        if let Command::FetchLeverage { command, symbol } = &command
            && symbol == "signed"
        {
            let context = cx
                .http_context(
                    Scope::Command(*command),
                    Policy {
                        operation: Operation::Read,
                        credential: Some(safe_cex_engine::request_context::Credential {
                            slot: safe_cex_engine::CredentialSlot::Primary,
                            reference: safe_cex_engine::signing::KeyRef("fixture".into()),
                        }),
                        timeout_ms: 5_000,
                        pacing: None,
                        retry: RetryPolicy::Never,
                    },
                )
                .unwrap();
            cx.request_signed_managed(
                context.clone(),
                None,
                Method::Post,
                "https://venue.test/read".into(),
                Some("{}".into()),
                Box::new(Recipe),
                Pending(context),
            )
            .unwrap();
            return;
        }
        if matches!(command, Command::FetchLeverage { symbol, .. } if symbol == "fatal-resource") {
            cx.send(
                SocketId(safe_cex_engine::resource_ids::MAX_RESOURCE_ID + 1),
                ControlFrame::subscription("unsafe"),
            );
        }
    }
    fn book(&self, _: &str) -> Option<&Book> {
        None
    }
    fn books(&self) -> Box<dyn Iterator<Item = (&str, &Book)> + '_> {
        Box::new(std::iter::empty())
    }
}

type Handoffs = Arc<Mutex<Vec<(RequestId, u64)>>>;
struct ControlledTransport {
    gates: Mutex<Vec<oneshot::Receiver<()>>>,
    sent: Handoffs,
    discarded: Arc<AtomicUsize>,
    clock: fn() -> u64,
}
impl Transport for ControlledTransport {
    fn connect(&self, _: SocketId, _: String, _: Events) -> mpsc::UnboundedSender<String> {
        panic!("no socket");
    }
    fn request(&self, _: HttpRequest, _: Events) {
        panic!("managed HTTP bypassed preparation");
    }
    fn prepare_http(
        &self,
        request: HttpRequest,
        _: safe_cex_engine::request_context::RoutingIntent,
    ) -> HttpPrepareFuture {
        let gate = self.gates.lock().unwrap().remove(0);
        let prepared = ControlledPrepared {
            request: request.id,
            sent: self.sent.clone(),
            discarded: self.discarded.clone(),
            bound: false,
            clock: self.clock,
        };
        Box::pin(async move {
            gate.await
                .map_err(|_| HttpPrepareError::Transport("cancelled test gate".into()))?;
            Ok(Box::new(prepared) as Box<dyn PreparedHttp>)
        })
    }
}
struct ControlledPrepared {
    request: RequestId,
    sent: Handoffs,
    discarded: Arc<AtomicUsize>,
    bound: bool,
    clock: fn() -> u64,
}
impl std::fmt::Debug for ControlledPrepared {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ControlledPrepared")
    }
}
impl Drop for ControlledPrepared {
    fn drop(&mut self) {
        if !self.bound {
            self.discarded.fetch_add(1, Ordering::SeqCst);
        }
    }
}
impl PreparedHttp for ControlledPrepared {
    fn bind(
        mut self: Box<Self>,
        packet: HttpRequest,
    ) -> Result<Box<dyn BoundHttp>, HttpPrepareError> {
        assert_eq!(packet.id, self.request);
        self.bound = true;
        Ok(Box::new(ControlledBound {
            request: self.request,
            sent: self.sent.clone(),
            clock: self.clock,
        }))
    }
}
struct ControlledBound {
    request: RequestId,
    sent: Handoffs,
    clock: fn() -> u64,
}
impl std::fmt::Debug for ControlledBound {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ControlledBound")
    }
}
impl BoundHttp for ControlledBound {
    fn ready(&self) -> bool {
        true
    }
    fn dispatch(self: Box<Self>, events: Events) -> AbortHandle {
        self.sent
            .lock()
            .unwrap()
            .push((self.request, (self.clock)()));
        tokio::spawn(async move {
            let _ = events.send(HostEvent::HttpStart {
                request: self.request,
                status: 200,
                headers: String::new(),
            });
            let _ = events.send(HostEvent::HttpChunk(self.request, b"[]".to_vec()));
            let _ = events.send(HostEvent::HttpEnd(self.request));
        })
        .abort_handle()
    }
}

async fn ready(host: &mut Host<Probe, ControlledTransport>) -> Preparation {
    let event = host.inbox.recv().await.unwrap();
    let HostEvent::HttpPrepared(token, _) = &event else {
        panic!("expected prepared HTTP, got {event:?}");
    };
    let token = *token;
    host.dispatch(event);
    host.execute(&mut |_| {});
    token
}
async fn response(host: &mut Host<Probe, ControlledTransport>) {
    for _ in 0..3 {
        let event = host.inbox.recv().await.unwrap();
        assert!(matches!(
            event,
            HostEvent::HttpStart { .. } | HostEvent::HttpChunk(..) | HostEvent::HttpEnd(_)
        ));
        host.dispatch(event);
        host.execute(&mut |_| {});
    }
}

#[tokio::test(start_paused = true)]
async fn delayed_first_route_fast_second_and_fast_ack_keep_gap_at_native_handoff() {
    static START: OnceLock<tokio::time::Instant> = OnceLock::new();
    START.set(tokio::time::Instant::now()).unwrap();
    fn clock() -> u64 {
        START.get().unwrap().elapsed().as_millis() as u64
    }
    let (first_tx, first_rx) = oneshot::channel();
    let (second_tx, second_rx) = oneshot::channel();
    let sent = Handoffs::default();
    let mut host = Host::new(
        safe_cex_engine::test_support::seeded_engine(Probe::default()),
        ControlledTransport {
            gates: Mutex::new(vec![first_rx, second_rx]),
            sent: sent.clone(),
            discarded: Arc::default(),
            clock,
        },
    );
    host.clock = || clock() as f64;
    host.engine.start(0.);
    host.execute(&mut |_| {});
    assert!(sent.lock().unwrap().is_empty());
    tokio::time::advance(Duration::from_millis(700)).await;
    second_tx.send(()).unwrap();
    let second = ready(&mut host).await;
    assert_eq!(
        sent.lock().unwrap().as_slice(),
        [(second.attempt().request, 700)]
    );
    response(&mut host).await;
    assert_eq!(host.engine.venue().responses, 1);
    tokio::time::advance(Duration::from_millis(1)).await;
    first_tx.send(()).unwrap();
    let first = ready(&mut host).await;
    assert_eq!(sent.lock().unwrap().len(), 1);
    assert_eq!(host.engine.venue().releases.len(), 1);
    tokio::time::advance(Duration::from_millis(448)).await;
    assert!(host.inbox.try_recv().is_err());
    tokio::time::advance(Duration::from_millis(1)).await;
    let wake = host.inbox.recv().await.unwrap();
    assert_eq!(
        clock(),
        1_150,
        "a delayed task must not restart the wake duration"
    );
    assert!(matches!(wake, HostEvent::HttpWake(..)));
    host.dispatch(wake);
    host.execute(&mut |_| {});
    assert_eq!(
        sent.lock().unwrap().as_slice(),
        [
            (second.attempt().request, 700),
            (first.attempt().request, 1_150),
        ]
    );
    response(&mut host).await;
    assert_eq!(host.engine.venue().responses, 2);
    assert_eq!(host.engine.venue().failures, 0);
    assert!(host.managed_http.resources.is_empty());
    host.stop();
}

#[tokio::test(start_paused = true)]
async fn unsupported_custom_transport_is_typed_not_sent_without_legacy_fallback() {
    struct Unsupported;
    impl Transport for Unsupported {
        fn connect(&self, _: SocketId, _: String, _: Events) -> mpsc::UnboundedSender<String> {
            panic!("no socket");
        }
        fn request(&self, _: HttpRequest, _: Events) {
            panic!("unsupported managed request used legacy fallback");
        }
    }
    let mut host = Host::new(
        safe_cex_engine::test_support::seeded_engine(Probe::default()),
        Unsupported,
    );
    host.clock = || 0.;
    host.engine.start(0.);
    host.execute(&mut |_| {});
    for _ in 0..2 {
        let event = host.inbox.recv().await.unwrap();
        assert!(matches!(
            event,
            HostEvent::HttpPrepared(_, Err(HttpPrepareError::Unsupported))
        ));
        host.dispatch(event);
        host.execute(&mut |_| {});
    }
    assert_eq!(host.engine.venue().errors.len(), 2);
    for error in &host.engine.venue().errors {
        assert_eq!(error.kind, Some(safe_cex_engine::ErrorKind::Unsupported));
        assert_eq!(error.outcome, Some(safe_cex_engine::Outcome::NotSent));
    }
    assert!(host.engine.venue().releases.is_empty());
    assert!(host.managed_http.resources.is_empty());
    host.stop();
}

struct Recipe;
impl safe_cex_engine::SignStep for Recipe {
    fn prepare(
        &mut self,
        _: &mut Action,
        context: &safe_cex_engine::DispatchContext<'_>,
    ) -> Result<safe_cex_engine::signing::SignRequest, safe_cex_engine::signing::SignError> {
        Ok(safe_cex_engine::signing::SignRequest {
            receipt: safe_cex_engine::signing::SignReceipt {
                nonce: None,
                stamp_ms: Some(context.stamp_ms()),
                expiry_ms: None,
            },
            context: Default::default(),
            operations: vec![safe_cex_engine::signing::Operation::Present {
                key: safe_cex_engine::signing::KeyRef("fixture".into()),
            }],
        })
    }
    fn apply(
        &mut self,
        outbound: &mut Action,
        result: &safe_cex_engine::signing::SignResult,
    ) -> Result<(), safe_cex_engine::signing::SignError> {
        let Action::Http(http) = outbound else {
            return Err(safe_cex_engine::signing::SignError::InvalidRequest);
        };
        assert_eq!(result.values, [b"value".to_vec()]);
        http.signer_headers
            .push(("x-credential".into(), "value".into()));
        Ok(())
    }
    fn freshness_ms(&self) -> f64 {
        10_000.
    }
}
struct ParkedSigner {
    gates: Mutex<Vec<oneshot::Receiver<()>>>,
    started: AtomicUsize,
    dropped: Arc<AtomicUsize>,
}
struct ProviderGuard(Arc<AtomicUsize>);
impl Drop for ProviderGuard {
    fn drop(&mut self) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}
impl safe_cex_engine::signing::Signer for ParkedSigner {
    fn sign(
        &self,
        work: safe_cex_engine::signing::SignRequest,
    ) -> safe_cex_engine::signing::SignFuture {
        let gate = self.gates.lock().unwrap().remove(0);
        self.started.fetch_add(1, Ordering::SeqCst);
        let guard = ProviderGuard(self.dropped.clone());
        Box::pin(async move {
            let _guard = guard;
            gate.await
                .map_err(|_| safe_cex_engine::signing::SignError::Unavailable)?;
            Ok(safe_cex_engine::signing::SignResult {
                values: vec![b"value".to_vec()],
                receipt: work.receipt,
                headers: vec![],
            })
        })
    }
}

#[tokio::test(start_paused = true)]
async fn parked_primitive_provider_fast_ack_and_second_provider_keep_450ms_physical_gap() {
    static START: OnceLock<tokio::time::Instant> = OnceLock::new();
    START.set(tokio::time::Instant::now()).unwrap();
    fn clock() -> u64 {
        START.get().unwrap().elapsed().as_millis() as u64
    }
    let (route1, route_rx1) = oneshot::channel();
    let (route2, route_rx2) = oneshot::channel();
    let (provider1, provider_rx1) = oneshot::channel();
    let (provider2, provider_rx2) = oneshot::channel();
    let signer = Arc::new(ParkedSigner {
        gates: Mutex::new(vec![provider_rx1, provider_rx2]),
        started: AtomicUsize::new(0),
        dropped: Arc::default(),
    });
    let sent = Handoffs::default();
    let mut host = Host::new(
        safe_cex_engine::test_support::seeded_engine(Probe {
            signed: true,
            ..Probe::default()
        }),
        ControlledTransport {
            gates: Mutex::new(vec![route_rx1, route_rx2]),
            sent: sent.clone(),
            discarded: Arc::default(),
            clock,
        },
    )
    .with_signer(signer.clone())
    .unwrap();
    host.clock = || clock() as f64;
    host.engine.start(0.);
    host.execute(&mut |_| {});
    route1.send(()).unwrap();
    let first = ready(&mut host).await;
    tokio::task::yield_now().await;
    route2.send(()).unwrap();
    let second = ready(&mut host).await;
    tokio::task::yield_now().await;
    assert_eq!(signer.started.load(Ordering::SeqCst), 2);
    assert!(sent.lock().unwrap().is_empty());
    assert!(host.engine.venue().releases.is_empty());
    tokio::time::advance(Duration::from_millis(700)).await;
    provider2.send(()).unwrap();
    let event = host.inbox.recv().await.unwrap();
    assert!(matches!(event, HostEvent::Signed(..)));
    host.dispatch(event);
    host.execute(&mut |_| {});
    assert_eq!(
        sent.lock().unwrap().as_slice(),
        [(second.attempt().request, 700)]
    );
    response(&mut host).await;
    tokio::time::advance(Duration::from_millis(1)).await;
    provider1.send(()).unwrap();
    let event = host.inbox.recv().await.unwrap();
    assert!(matches!(event, HostEvent::Signed(..)));
    host.dispatch(event);
    host.execute(&mut |_| {});
    assert_eq!(sent.lock().unwrap().len(), 1);
    tokio::time::advance(Duration::from_millis(448)).await;
    assert!(host.inbox.try_recv().is_err());
    tokio::time::advance(Duration::from_millis(1)).await;
    let event = host.inbox.recv().await.unwrap();
    assert!(matches!(event, HostEvent::HttpWake(..)));
    assert_eq!(clock(), 1_150);
    host.dispatch(event);
    host.execute(&mut |_| {});
    assert_eq!(
        sent.lock().unwrap().as_slice(),
        [
            (second.attempt().request, 700),
            (first.attempt().request, 1_150)
        ]
    );
    response(&mut host).await;
    assert_eq!(host.engine.venue().responses, 2);
    assert_eq!(host.engine.venue().failures, 0);
    assert_eq!(signer.dropped.load(Ordering::SeqCst), 2);
    assert!(host.signing_tasks.is_empty());
    assert!(host.managed_http.resources.is_empty());
    host.stop();
}

#[tokio::test(start_paused = true)]
async fn stopping_native_host_aborts_parked_signers_and_prepared_routes_without_sending() {
    parked_resources_stop_control(false).await;
}

#[tokio::test(start_paused = true)]
async fn fatal_native_host_aborts_parked_signers_and_prepared_routes_without_sending() {
    parked_resources_stop_control(true).await;
}

async fn parked_resources_stop_control(fatal: bool) {
    let (route1, route_rx1) = oneshot::channel();
    let (route2, route_rx2) = oneshot::channel();
    let (_provider1, provider_rx1) = oneshot::channel();
    let (_provider2, provider_rx2) = oneshot::channel();
    let signer = Arc::new(ParkedSigner {
        gates: Mutex::new(vec![provider_rx1, provider_rx2]),
        started: AtomicUsize::new(0),
        dropped: Arc::default(),
    });
    let sent = Handoffs::default();
    let mut host = Host::new(
        safe_cex_engine::test_support::seeded_engine(Probe {
            signed: true,
            ..Probe::default()
        }),
        ControlledTransport {
            gates: Mutex::new(vec![route_rx1, route_rx2]),
            sent: sent.clone(),
            discarded: Arc::default(),
            clock: || 0,
        },
    )
    .with_signer(signer.clone())
    .unwrap();
    host.clock = || 0.;
    host.engine.start(0.);
    host.execute(&mut |_| {});
    route1.send(()).unwrap();
    ready(&mut host).await;
    tokio::task::yield_now().await;
    route2.send(()).unwrap();
    ready(&mut host).await;
    tokio::task::yield_now().await;
    assert_eq!(signer.started.load(Ordering::SeqCst), 2);
    assert_eq!(host.signing_tasks.len(), 2);
    if fatal {
        host.engine.handle(
            0.,
            Event::Command(Command::FetchLeverage {
                command: 80,
                symbol: "fatal-resource".into(),
            }),
        );
        host.execute(&mut |_| panic!("terminal report is delivered by the host owner"));
        assert!(host.engine.failed());
        assert!(host.events.is_closed());
        // Delayed events cannot restart either provider or reach a claim.
        host.dispatch(HostEvent::Timer(TimerId(80)));
    } else {
        host.stop();
    }
    tokio::task::yield_now().await;
    assert_eq!(signer.dropped.load(Ordering::SeqCst), 2);
    assert!(host.signing_tasks.is_empty());
    assert!(host.managed_http.resources.is_empty());
    assert!(sent.lock().unwrap().is_empty());
}

/// TEAL-872 (Codex r4 1, #4426): the spawned signing task holds its command's authority guard until
/// its own future drops. Aborting it (a discard, a stop) leaves a poll already running to finish,
/// so the guard goes only once the task is gone, never while the provider may still sign.
#[tokio::test(start_paused = true)]
async fn a_signing_task_holds_its_commands_authority_until_it_is_gone() {
    let (route, route_rx) = oneshot::channel();
    let (_provider, provider_rx) = oneshot::channel();
    let signer = Arc::new(ParkedSigner {
        gates: Mutex::new(vec![provider_rx]),
        started: AtomicUsize::new(0),
        dropped: Arc::default(),
    });
    let mut host = Host::new(
        safe_cex_engine::test_support::seeded_engine(Probe {
            command_signed: true,
            ..Probe::default()
        }),
        ControlledTransport {
            gates: Mutex::new(vec![route_rx]),
            sent: Handoffs::default(),
            discarded: Arc::default(),
            clock: || 0,
        },
    )
    .with_signer(signer.clone())
    .unwrap();
    host.clock = || 0.;
    host.engine.start(0.);
    host.execute(&mut |_| {});
    let authority = safe_cex_engine::test_support::Revocable::default();
    assert!(
        host.engine
            .set_command_authority(0., 7, authority.authority())
    );
    host.engine.handle(
        0.,
        Event::Command(Command::FetchLeverage {
            command: 7,
            symbol: "signed".into(),
        }),
    );
    host.execute(&mut |_| {});
    route.send(()).unwrap();
    ready(&mut host).await;
    tokio::task::yield_now().await;
    assert_eq!(signer.started.load(Ordering::SeqCst), 1);
    assert_eq!(authority.held(), 1, "the provider signs under the guard");
    host.stop();
    assert_eq!(
        authority.held(),
        1,
        "aborted, its future has not dropped yet"
    );
    assert!(!authority.revoke());
    tokio::task::yield_now().await;
    assert_eq!(signer.dropped.load(Ordering::SeqCst), 1);
    assert_eq!(authority.held(), 0, "gone with the task");
    assert!(authority.revoke());
}

#[path = "managed_http_nonce_tests.rs"]
#[cfg(feature = "dispatch-nonce")]
mod nonce_tests;

#[tokio::test]
async fn request_budget_legacy_refusal_retains_a_typed_host_event() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let calls = seen.clone();
    let transport = NetworkTransport::new().with_request_budget(Arc::new(move |class, startup| {
        calls.lock().unwrap().push((class, startup));
        false
    }));
    let (events, mut inbox) = tokio::sync::mpsc::unbounded_channel();
    transport.request_account(
        HttpRequest {
            id: RequestId(17),
            method: Method::Post,
            route: None,
            timeout_ms: None,
            url: "https://venue.test/history".into(),
            headers: vec![],
            signer_headers: vec![],
            body: None,
        },
        None,
        safe_cex_engine::request_budget::RequestClass::History,
        false,
        None,
        events,
    );
    assert!(matches!(
        inbox.recv().await,
        Some(HostEvent::HttpBudgetRefused(RequestId(17)))
    ));
    assert_eq!(
        *seen.lock().unwrap(),
        [(
            safe_cex_engine::request_budget::RequestClass::History,
            false
        )]
    );
}

#[tokio::test]
async fn request_budget_refusal_is_typed_not_sent_before_signing_or_release() {
    let transport = NetworkTransport::new().with_request_budget(Arc::new(|_, _| false));
    let mut host = Host::new(
        safe_cex_engine::test_support::seeded_engine(Probe {
            signed: true,
            ..Default::default()
        }),
        transport,
    );
    host.engine.start(now_ms());
    host.execute(&mut |_| {});
    for _ in 0..2 {
        let event = host.inbox.recv().await.unwrap();
        assert!(matches!(
            event,
            HostEvent::HttpPrepared(_, Err(HttpPrepareError::BudgetRefused))
        ));
        host.dispatch(event);
        host.execute(&mut |_| {});
    }
    assert_eq!(host.engine.venue().errors.len(), 2);
    for error in &host.engine.venue().errors {
        assert_eq!(error.kind, Some(safe_cex_engine::ErrorKind::RateLimited));
        assert_eq!(error.outcome, Some(safe_cex_engine::Outcome::NotSent));
        assert_eq!(error.message, crate::transport::REQUEST_BUDGET_MESSAGE);
    }
    assert!(host.engine.venue().releases.is_empty());
    assert!(host.managed_http.resources.is_empty());
    host.stop();
}

enum LegacyStep {
    Session(safe_cex_engine::CommandId),
    Write(safe_cex_engine::CommandId),
    Readback,
}
/// Queues each write behind a session refresh, as Paradex does for its JWT.
#[derive(Default)]
struct LegacyQueue {
    refused: Vec<(Error, VenueError)>,
    answered: usize,
}
impl LegacyQueue {
    fn post(cx: &mut Cx<'_, LegacyStep>, path: &str, step: LegacyStep) {
        cx.request(
            Method::Post,
            format!("https://venue.test/{path}"),
            vec![],
            None,
            step,
        );
    }
}
impl Venue for LegacyQueue {
    type Pending = LegacyStep;
    fn http_write_command(&self, pending: &LegacyStep) -> Option<safe_cex_engine::CommandId> {
        match pending {
            LegacyStep::Write(command) => Some(*command),
            _ => None,
        }
    }
    fn start(&mut self, _: &mut Cx<'_, LegacyStep>) {}
    fn on_command(&mut self, cx: &mut Cx<'_, LegacyStep>, command: Command) {
        if let Command::CancelOrders { command, .. } = command {
            Self::post(cx, "session", LegacyStep::Session(command));
        }
    }
    fn on_response(&mut self, cx: &mut Cx<'_, LegacyStep>, step: LegacyStep, _: Response<'_>) {
        match step {
            LegacyStep::Session(command) => Self::post(cx, "cancel", LegacyStep::Write(command)),
            LegacyStep::Write(_) => {
                self.answered += 1;
                Self::post(cx, "readback", LegacyStep::Readback);
            }
            LegacyStep::Readback => (),
        }
    }
    fn on_http_preparation_failed(
        &mut self,
        _: &mut Cx<'_, LegacyStep>,
        _: LegacyStep,
        reason: Error,
        error: VenueError,
    ) {
        self.refused.push((reason, error));
    }
    fn on_request_failed(&mut self, _: &mut Cx<'_, LegacyStep>, _: LegacyStep, error: &str) {
        panic!("a refused write is not a transport failure: {error}");
    }
    fn on_open(&mut self, _: &mut Cx<'_, LegacyStep>, _: SocketId) {}
    fn on_message(&mut self, _: &mut Cx<'_, LegacyStep>, _: SocketId, _: &str) {}
    fn on_close(&mut self, _: &mut Cx<'_, LegacyStep>, _: SocketId, _: u16) {}
    fn on_timer(&mut self, _: &mut Cx<'_, LegacyStep>, _: TimerId) {}
    fn book(&self, _: &str) -> Option<&Book> {
        None
    }
    fn books(&self) -> Box<dyn Iterator<Item = (&str, &Book)> + '_> {
        Box::new(std::iter::empty())
    }
}

#[derive(Clone, Default)]
pub(crate) struct LegacySends(pub(crate) Arc<Mutex<Vec<(RequestId, String)>>>);
impl LegacySends {
    pub(crate) fn paths(&self) -> Vec<String> {
        let sent = self.0.lock().unwrap();
        sent.iter()
            .map(|(_, url)| url.rsplit('/').next().unwrap().to_owned())
            .collect()
    }
}
impl Transport for LegacySends {
    fn connect(&self, _: SocketId, _: String, _: Events) -> mpsc::UnboundedSender<String> {
        panic!("no socket");
    }
    fn request(&self, request: HttpRequest, _: Events) {
        self.0.lock().unwrap().push((request.id, request.url));
    }
}

#[tokio::test]
async fn an_unmanaged_write_queued_behind_a_session_refresh_is_never_sent_after_expiry() {
    use std::sync::atomic::AtomicBool;
    for expires in [false, true] {
        let sent = LegacySends::default();
        let mut host = Host::new(
            safe_cex_engine::test_support::seeded_engine(LegacyQueue::default()),
            sent.clone(),
        );
        host.engine.start(0.);
        let expired = Arc::new(AtomicBool::new(false));
        let gate = expired.clone();
        host.command_fences.insert(
            7,
            Arc::new(move || {
                if gate.load(Ordering::Acquire) {
                    Err("The command ran out of time.")
                } else {
                    Ok(())
                }
            }),
        );
        let turn = |host: &mut Host<LegacyQueue, LegacySends>| {
            host.execute(&mut |_| {});
            while let Ok(event) = host.inbox.try_recv() {
                host.dispatch(event);
                host.execute(&mut |_| {});
            }
        };
        let answer = |host: &mut Host<LegacyQueue, LegacySends>| {
            let request = sent.0.lock().unwrap().last().unwrap().0;
            host.engine.handle(
                now_ms(),
                Event::HttpResponse {
                    request,
                    response: Response {
                        status: 200,
                        headers: "",
                        body: "{}",
                    },
                },
            );
        };
        host.engine.handle(
            now_ms(),
            Event::Command(Command::CancelOrders {
                command: 7,
                ids: vec!["order".into()],
            }),
        );
        turn(&mut host);
        assert_eq!(sent.paths(), ["session"]);
        expired.store(expires, Ordering::Release);
        answer(&mut host);
        turn(&mut host);
        if expires {
            assert_eq!(
                sent.paths(),
                ["session"],
                "the queued write must not go out"
            );
            let refused = &host.engine.venue().refused;
            assert_eq!(refused.len(), 1);
            assert_eq!(refused[0].0, Error::Revoked);
            assert_eq!(refused[0].1.message, "The command ran out of time.");
            assert_eq!(
                refused[0].1.outcome,
                Some(safe_cex_engine::error::Outcome::NotSent)
            );
        } else {
            assert_eq!(sent.paths(), ["session", "cancel"]);
            // Expiry stops new writes, never the read that settles one already sent.
            expired.store(true, Ordering::Release);
            answer(&mut host);
            turn(&mut host);
            assert_eq!(sent.paths(), ["session", "cancel", "readback"]);
            assert_eq!(host.engine.venue().answered, 1);
            assert!(host.engine.venue().refused.is_empty());
        }
    }
}

/// One command, two writes: an edit that cancels before it places, or two cancels (TEAL-1617).
pub(crate) enum TwoWrites {
    First(safe_cex_engine::CommandId),
    Second(safe_cex_engine::CommandId),
    /// An order write its venue forgot to name.
    Nameless,
}
#[derive(Default)]
pub(crate) struct TwoWriteVenue {
    refused: Vec<VenueError>,
    /// Sends the second write also after a first one that was refused.
    goes_on: bool,
}
impl TwoWriteVenue {
    fn post(cx: &mut Cx<'_, TwoWrites>, path: &str, step: TwoWrites) {
        cx.request(
            Method::Post,
            format!("https://venue.test/{path}"),
            vec![],
            None,
            step,
        );
    }
}
impl Venue for TwoWriteVenue {
    type Pending = TwoWrites;
    fn names_command_writes() -> bool {
        true
    }
    fn http_write_command(&self, pending: &TwoWrites) -> Option<safe_cex_engine::CommandId> {
        match pending {
            TwoWrites::First(command) | TwoWrites::Second(command) => Some(*command),
            TwoWrites::Nameless => None,
        }
    }
    fn http_budget_write_owned(&self, _: &TwoWrites) -> Option<bool> {
        Some(true)
    }
    fn start(&mut self, _: &mut Cx<'_, TwoWrites>) {}
    fn on_command(&mut self, cx: &mut Cx<'_, TwoWrites>, command: Command) {
        match command {
            Command::CancelOrders { ids, .. } if ids[0] == "nameless" => {
                Self::post(cx, "nameless", TwoWrites::Nameless);
            }
            Command::CancelOrders { command, .. } | Command::AmendOrder { command, .. } => {
                Self::post(cx, "first", TwoWrites::First(command));
            }
            _ => {}
        }
    }
    fn on_response(&mut self, cx: &mut Cx<'_, TwoWrites>, step: TwoWrites, _: Response<'_>) {
        if let TwoWrites::First(command) = step {
            Self::post(cx, "second", TwoWrites::Second(command));
        }
    }
    fn on_http_preparation_failed(
        &mut self,
        cx: &mut Cx<'_, TwoWrites>,
        step: TwoWrites,
        _: Error,
        error: VenueError,
    ) {
        self.refused.push(error);
        if let (true, TwoWrites::First(command)) = (self.goes_on, step) {
            Self::post(cx, "second", TwoWrites::Second(command));
        }
    }
    fn on_request_failed(&mut self, _: &mut Cx<'_, TwoWrites>, _: TwoWrites, error: &str) {
        panic!("a refused write is not a transport failure: {error}");
    }
    fn on_open(&mut self, _: &mut Cx<'_, TwoWrites>, _: SocketId) {}
    fn on_message(&mut self, _: &mut Cx<'_, TwoWrites>, _: SocketId, _: &str) {}
    fn on_close(&mut self, _: &mut Cx<'_, TwoWrites>, _: SocketId, _: u16) {}
    fn on_timer(&mut self, _: &mut Cx<'_, TwoWrites>, _: TimerId) {}
    fn book(&self, _: &str) -> Option<&Book> {
        None
    }
    fn books(&self) -> Box<dyn Iterator<Item = (&str, &Book)> + '_> {
        Box::new(std::iter::empty())
    }
}

/// Runs `command`. `guarded`: a command whose send authority is asked, in force until `ends_after` of its
/// writes were answered. What left, and what was refused.
fn two_writes(
    command: Command,
    guarded: Option<(safe_cex_engine::CommandId, usize)>,
) -> (Vec<String>, Vec<VenueError>) {
    use std::sync::atomic::AtomicBool;
    let sent = LegacySends::default();
    let mut host = Host::new(
        safe_cex_engine::test_support::seeded_engine(TwoWriteVenue::default()),
        sent.clone(),
    );
    host.engine.start(0.);
    let holds = Arc::new(AtomicBool::new(true));
    if let Some((id, _)) = guarded {
        let gate = holds.clone();
        let authority: safe_cex_engine::CommandAuthority = Arc::new(move || {
            gate.load(Ordering::Acquire)
                .then(|| Box::new(()) as safe_cex_engine::AuthorityGuard)
        });
        host.command_guards
            .insert(id, WriteGuard::new(authority, &command));
    }
    let ends_after = guarded.map_or(usize::MAX, |(_, writes)| writes);
    holds.store(ends_after > 0, Ordering::Release);
    host.engine.handle(now_ms(), Event::Command(command));
    for answered in 1..=2 {
        host.execute(&mut |_| {});
        while let Ok(event) = host.inbox.try_recv() {
            host.dispatch(event);
            host.execute(&mut |_| {});
        }
        if sent.0.lock().unwrap().len() < answered {
            break;
        }
        holds.store(answered < ends_after, Ordering::Release);
        let request = sent.0.lock().unwrap()[answered - 1].0;
        let response = Response {
            status: 200,
            headers: "",
            body: "{}",
        };
        host.engine
            .handle(now_ms(), Event::HttpResponse { request, response });
    }
    (sent.paths(), host.engine.venue().refused.clone())
}

pub(crate) fn two_cancels(first: &str) -> Command {
    Command::CancelOrders {
        command: 7,
        ids: vec![first.into(), "other".into()],
    }
}

pub(crate) fn two_step_edit() -> Command {
    Command::AmendOrder {
        command: 7,
        id: "stop".into(),
        price: Some(1.),
        amount: None,
    }
}

#[tokio::test]
async fn a_guarded_command_is_refused_unsent_once_its_authority_ended() {
    for command in [two_cancels("one"), two_step_edit()] {
        let (sent, refused) = two_writes(command, Some((7, 0)));
        assert_eq!(sent, Vec::<String>::new());
        assert_eq!(refused.len(), 1);
        assert_eq!(
            refused[0].message,
            "The account changed before this order was sent"
        );
        assert_eq!(
            refused[0].outcome,
            Some(safe_cex_engine::error::Outcome::NotSent)
        );
    }
}

// An edit that stopped after its cancel would leave the position without a stop.
#[tokio::test]
async fn an_edit_that_began_finishes_and_other_writes_are_each_asked() {
    let (sent, refused) = two_writes(two_step_edit(), Some((7, 1)));
    assert_eq!(sent, ["first", "second"]);
    assert!(refused.is_empty());
    let (sent, refused) = two_writes(two_cancels("one"), Some((7, 1)));
    assert_eq!(sent, ["first"]);
    assert_eq!(refused.len(), 1);
    // control: an authority that holds
    for command in [two_cancels("one"), two_step_edit()] {
        let (sent, refused) = two_writes(command, Some((7, usize::MAX)));
        assert_eq!(sent, ["first", "second"]);
        assert!(refused.is_empty());
    }
}

#[tokio::test]
async fn other_commands_are_never_asked_while_a_guarded_one_waits() {
    for command in [two_cancels("one"), two_step_edit()] {
        let (sent, refused) = two_writes(command, Some((8, 0)));
        assert_eq!(
            sent,
            ["first", "second"],
            "another command's check is not theirs"
        );
        assert!(refused.is_empty());
    }
}

#[tokio::test]
async fn a_write_that_names_no_command_is_refused_only_while_a_guarded_command_waits() {
    let (sent, refused) = two_writes(two_cancels("nameless"), Some((8, usize::MAX)));
    assert_eq!(sent, Vec::<String>::new());
    assert_eq!(refused.len(), 1);
    assert!(refused[0].message.contains("could not be matched"));
    assert_eq!(
        refused[0].outcome,
        Some(safe_cex_engine::error::Outcome::NotSent)
    );
    let (sent, refused) = two_writes(two_cancels("nameless"), None);
    assert_eq!(sent, ["nameless"], "as without any guard");
    assert!(refused.is_empty());
}

#[test]
fn an_edit_whose_first_write_never_left_is_asked_again() {
    let authority: safe_cex_engine::CommandAuthority = Arc::new(|| None);
    let guard = WriteGuard::new(authority, &two_step_edit());
    let asked = |request| guard.check(RequestId(request)).is_some();
    assert!(asked(0) && asked(0), "the same write, asked twice");
    assert!(!asked(1), "the write after it finishes the edit");
    guard.not_sent(RequestId(0));
    assert!(asked(1), "nothing had begun");
}

// The budget's refusal proves that nothing left, so the edit's next write is its first: asked, not waved through.
#[tokio::test]
async fn an_edit_whose_first_write_had_no_budget_is_asked_again() {
    for holds in [true, false] {
        let sent = LegacySends::default();
        let venue = TwoWriteVenue {
            goes_on: true,
            ..Default::default()
        };
        let mut host = Host::new(
            safe_cex_engine::test_support::seeded_engine(venue),
            sent.clone(),
        );
        host.engine.start(0.);
        let authority = safe_cex_engine::test_support::Revocable::default();
        host.command_guards
            .insert(7, WriteGuard::new(authority.authority(), &two_step_edit()));
        host.engine
            .handle(now_ms(), Event::Command(two_step_edit()));
        host.execute(&mut |_| {});
        assert_eq!(sent.paths(), ["first"]);
        assert!(holds || authority.revoke());
        let first = sent.0.lock().unwrap()[0].0;
        host.dispatch(HostEvent::HttpBudgetRefused(first));
        host.execute(&mut |_| {});
        while let Ok(event) = host.inbox.try_recv() {
            host.dispatch(event);
            host.execute(&mut |_| {});
        }
        let refused = &host.engine.venue().refused;
        if holds {
            assert_eq!(sent.paths(), ["first", "second"]);
            assert_eq!(refused.len(), 1, "{refused:?}");
        } else {
            assert_eq!(sent.paths(), ["first"], "the account had changed");
            assert_eq!(refused.len(), 2, "{refused:?}");
            assert_eq!(
                refused[1].outcome,
                Some(safe_cex_engine::error::Outcome::NotSent)
            );
        }
    }
}
