#![cfg(all(not(target_arch = "wasm32"), feature = "address-nonce"))]
use safe_cex_engine::book::Book;
use safe_cex_engine::signing::*;
use safe_cex_engine::*;
use safe_cex_native::{Events, Host, Transport};
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::Duration;
use tokio::sync::{mpsc, oneshot};

struct Probe;
impl Venue for Probe {
    type Pending = ();
    fn public_address_slots(&self) -> AddressSetupSlots {
        AddressSetupSlots::Primary
    }
    fn start(&mut self, cx: &mut Cx<'_, ()>) {
        cx.store.set_hedged(true);
        cx.notice(Level::Info, "held_setup", "native observer control");
    }
    fn on_open(&mut self, _: &mut Cx<'_, ()>, _: SocketId) {}
    fn on_message(&mut self, _: &mut Cx<'_, ()>, _: SocketId, _: &str) {}
    fn on_close(&mut self, _: &mut Cx<'_, ()>, _: SocketId, _: u16) {}
    fn on_response(&mut self, _: &mut Cx<'_, ()>, _: (), _: Response<'_>) {}
    fn on_request_failed(&mut self, _: &mut Cx<'_, ()>, _: (), _: &str) {}
    fn on_timer(&mut self, _: &mut Cx<'_, ()>, _: TimerId) {}
    fn on_command(&mut self, _: &mut Cx<'_, ()>, _: Command) {}
    fn book(&self, _: &str) -> Option<&Book> {
        None
    }
    fn books(&self) -> Box<dyn Iterator<Item = (&str, &Book)> + '_> {
        Box::new(std::iter::empty())
    }
}
struct NoTransport;
impl Transport for NoTransport {
    fn connect(&self, _: SocketId, _: String, _: Events) -> mpsc::UnboundedSender<String> {
        panic!("setup must not open a venue socket")
    }
    fn request(&self, _: HttpRequest, _: Events) {
        panic!("setup must not send HTTP")
    }
}
#[derive(Default)]
struct State {
    started: AtomicUsize,
    cancelled: AtomicUsize,
    polls: AtomicUsize,
    dropped: AtomicUsize,
    joined: AtomicBool,
}
struct Provider {
    state: Arc<State>,
    cleanup: Mutex<Option<oneshot::Receiver<()>>>,
}
struct Execution {
    state: Arc<State>,
    cleanup: oneshot::Receiver<()>,
}
impl Signer for Provider {
    fn sign(&self, _: SignRequest) -> SignFuture {
        panic!("setup must use the owned factory")
    }
    fn owned_public_address_capability(&self) -> Capability {
        Capability::Supported
    }
    fn create_public_address_setup(
        &self,
        request: SignRequest,
    ) -> Option<Box<dyn OwnedSetupExecution>> {
        assert_eq!(
            request.operations,
            vec![Operation::PublicAddress {
                key: KeyRef("signing".into())
            }]
        );
        Some(Box::new(Execution {
            state: self.state.clone(),
            cleanup: self.cleanup.lock().unwrap().take()?,
        }))
    }
}
impl OwnedSetupExecution for Execution {
    fn start(&mut self) -> Result<(), SignError> {
        self.state.started.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
    fn cancel(&mut self) -> Result<(), SignError> {
        self.state.cancelled.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
    fn poll_result(&mut self, _: &mut Context<'_>) -> Poll<Result<SignResult, SignError>> {
        Poll::Pending
    }
    fn poll_joined(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), SignError>> {
        self.state.polls.fetch_add(1, Ordering::SeqCst);
        match Pin::new(&mut self.cleanup).poll(cx) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(Ok(())) => {
                self.state.joined.store(true, Ordering::SeqCst);
                Poll::Ready(Ok(()))
            }
            Poll::Ready(Err(_)) => Poll::Ready(Err(SignError::Unavailable)),
        }
    }
}
impl Drop for Execution {
    fn drop(&mut self) {
        self.state.dropped.fetch_add(1, Ordering::SeqCst);
    }
}
fn fixture() -> (Host<Probe, NoTransport>, Arc<State>, oneshot::Sender<()>) {
    let state = Arc::new(State::default());
    let (release, cleanup) = oneshot::channel();
    let provider = Provider {
        state: state.clone(),
        cleanup: Mutex::new(Some(cleanup)),
    };
    let mut engine = safe_cex_engine::test_support::seeded_engine(Probe);
    engine
        .set_identities(Identities {
            primary: Some(Identity::new(
                KeyRef("credential".into()),
                Some(KeyRef("signing".into())),
            )),
            secondary: None,
        })
        .unwrap();
    engine.set_signer(Some(Arc::new(provider))).unwrap();
    assert_eq!(
        engine.initialize_address_nonce(100.).unwrap(),
        AddressSetupProgress::Pending
    );
    assert_eq!(state.started.load(Ordering::SeqCst), 1);
    (Host::new(engine, NoTransport), state, release)
}
async fn wait_for_retirement(state: &State) {
    tokio::time::timeout(Duration::from_secs(2), async {
        while state.cancelled.load(Ordering::SeqCst) == 0 || state.polls.load(Ordering::SeqCst) < 2
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("actual cleanup must be retained and polled");
    assert_eq!(state.dropped.load(Ordering::SeqCst), 0);
    assert!(!state.joined.load(Ordering::SeqCst));
}
#[tokio::test]
async fn throwing_notice_and_frame_observers_propagate_only_after_actual_setup_join() {
    for frame in [false, true] {
        let (host, state, release) = fixture();
        let (_commands, inbox) = mpsc::unbounded_channel();
        let run = tokio::spawn(host.run(
            inbox,
            Duration::from_millis(1),
            move |_| {
                if frame {
                    panic!("frame observer")
                }
            },
            move |_| {
                if !frame {
                    panic!("notice observer")
                }
            },
        ));
        wait_for_retirement(&state).await;
        assert!(
            !run.is_finished(),
            "panic must wait for the held actual cleanup"
        );
        release.send(()).unwrap();
        match run.await {
            Err(error) => assert!(error.is_panic()),
            Ok(_) => panic!("observer panic was swallowed"),
        }
        assert!(state.joined.load(Ordering::SeqCst));
        assert_eq!(state.dropped.load(Ordering::SeqCst), 1);
    }
}
#[tokio::test]
async fn cancelling_a_polled_run_retains_actual_setup_until_its_cleanup_finishes() {
    let (host, state, release) = fixture();
    let (_commands, inbox) = mpsc::unbounded_channel();
    let run = tokio::spawn(host.run(inbox, Duration::from_millis(1), |_| {}, |_| {}));
    tokio::task::yield_now().await;
    run.abort();
    assert!(run.await.err().unwrap().is_cancelled());
    wait_for_retirement(&state).await;
    release.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(2), async {
        while state.dropped.load(Ordering::SeqCst) == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert!(state.joined.load(Ordering::SeqCst));
}
#[tokio::test]
async fn dropping_an_unpolled_run_retains_the_already_started_setup_owner() {
    let (host, state, release) = fixture();
    let (_commands, inbox) = mpsc::unbounded_channel();
    let run = host.run(inbox, Duration::from_millis(1), |_| {}, |_| {});
    drop(run);
    wait_for_retirement(&state).await;
    release.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(2), async {
        while state.dropped.load(Ordering::SeqCst) == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert!(state.joined.load(Ordering::SeqCst));
}

#[tokio::test]
async fn cancelling_a_frame_server_retains_actual_setup_until_cleanup_joins() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let (host, state, release) = fixture();
            let mut server = safe_cex_native::FrameServer::new(Default::default()).unwrap();
            server.add_account("held", "opaque-token", host).unwrap();
            tokio::task::yield_now().await;
            drop(server);
            tokio::task::yield_now().await;
            wait_for_retirement(&state).await;
            release.send(()).unwrap();
            tokio::time::timeout(Duration::from_secs(2), async {
                while state.dropped.load(Ordering::SeqCst) == 0 {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
            assert!(state.joined.load(Ordering::SeqCst));
        })
        .await;
}

#[tokio::test]
async fn frame_server_shutdown_waits_for_actual_setup_cleanup() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let (host, state, release) = fixture();
            let mut server = safe_cex_native::FrameServer::new(Default::default()).unwrap();
            server.add_account("held", "opaque-token", host).unwrap();
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let (shutdown, stop) = oneshot::channel();
            let run =
                tokio::task::spawn_local(server.serve(listener, async { stop.await.unwrap() }));
            tokio::task::yield_now().await;
            shutdown.send(()).unwrap();
            tokio::task::yield_now().await;
            wait_for_retirement(&state).await;
            assert!(
                !run.is_finished(),
                "server stop must join the actual setup owner"
            );
            release.send(()).unwrap();
            run.await.unwrap().unwrap();
            assert!(state.joined.load(Ordering::SeqCst));
            assert_eq!(state.dropped.load(Ordering::SeqCst), 1);
        })
        .await;
}

#[tokio::test]
async fn frame_server_reports_actual_setup_cleanup_failure() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let (host, state, release) = fixture();
            let mut server = safe_cex_native::FrameServer::new(Default::default()).unwrap();
            server.add_account("held", "opaque-token", host).unwrap();
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let (shutdown, stop) = oneshot::channel();
            let run =
                tokio::task::spawn_local(server.serve(listener, async { stop.await.unwrap() }));
            tokio::task::yield_now().await;
            shutdown.send(()).unwrap();
            tokio::task::yield_now().await;
            wait_for_retirement(&state).await;
            assert!(!run.is_finished());
            drop(release);
            let error = run.await.unwrap().unwrap_err();
            assert_eq!(error.to_string(), "Address setup cleanup failed");
            assert!(!state.joined.load(Ordering::SeqCst));
            assert_eq!(state.dropped.load(Ordering::SeqCst), 1);
        })
        .await;
}

/// Scripted device answers to address setup, held until `release`.
struct Scripted {
    answers: Mutex<Vec<Result<Vec<u8>, SignError>>>,
    created: AtomicUsize,
    release: Arc<AtomicBool>,
}
struct Answer {
    result: Option<Result<Vec<u8>, SignError>>,
    release: Arc<AtomicBool>,
}
impl Signer for Scripted {
    fn sign(&self, _: SignRequest) -> SignFuture {
        panic!("setup must use the owned factory")
    }
    fn owned_public_address_capability(&self) -> Capability {
        Capability::Supported
    }
    fn create_public_address_setup(&self, _: SignRequest) -> Option<Box<dyn OwnedSetupExecution>> {
        self.created.fetch_add(1, Ordering::SeqCst);
        let mut answers = self.answers.lock().unwrap();
        let result = (!answers.is_empty()).then(|| answers.remove(0));
        Some(Box::new(Answer {
            result,
            release: self.release.clone(),
        }))
    }
}
impl OwnedSetupExecution for Answer {
    fn start(&mut self) -> Result<(), SignError> {
        Ok(())
    }
    fn cancel(&mut self) -> Result<(), SignError> {
        Ok(())
    }
    fn poll_result(&mut self, _: &mut Context<'_>) -> Poll<Result<SignResult, SignError>> {
        if !self.release.load(Ordering::SeqCst) {
            return Poll::Pending;
        }
        match self.result.take() {
            Some(result) => {
                Poll::Ready(result.map(|bytes| SignResult::new(vec![bytes], Default::default())))
            }
            None => Poll::Pending,
        }
    }
    fn poll_joined(&mut self, _: &mut Context<'_>) -> Poll<Result<(), SignError>> {
        if self.release.load(Ordering::SeqCst) {
            Poll::Ready(Ok(()))
        } else {
            Poll::Pending
        }
    }
}

/// Runs an account whose device gives `answers`, returning how many setup
/// requests it made and the notice codes a joined client heard, through the
/// venue's own start notice.
async fn account_setup(answers: Vec<Result<Vec<u8>, SignError>>) -> (usize, Vec<String>) {
    let release = Arc::new(AtomicBool::new(false));
    let signer = Arc::new(Scripted {
        answers: Mutex::new(answers),
        created: AtomicUsize::new(0),
        release: release.clone(),
    });
    let mut engine = safe_cex_engine::test_support::seeded_engine(Probe);
    engine
        .set_identities(Identities {
            primary: Some(Identity::new(
                KeyRef("credential".into()),
                Some(KeyRef("signing".into())),
            )),
            secondary: None,
        })
        .unwrap();
    engine.set_signer(Some(signer.clone())).unwrap();
    let (handle, _task) =
        safe_cex_native::spawn_account(Host::new(engine, NoTransport), Default::default()).unwrap();
    let mut link = handle.join(1, false).await.unwrap();
    release.store(true, Ordering::SeqCst);
    let mut codes = Vec::new();
    tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(message) = link.outgoing.recv().await {
            let safe_cex_native::Outgoing::Text(text) = message else {
                continue;
            };
            let notice: serde_json::Value = serde_json::from_str(&text).unwrap();
            if let Some(code) = notice["code"].as_str() {
                codes.push(code.to_owned());
                if code == "held_setup" {
                    break;
                }
            }
        }
    })
    .await
    .expect("the account starts");
    (signer.created.load(Ordering::SeqCst), codes)
}

/// TEAL-965: a device that missed its first address request gets one more
/// before the account starts, and a signer that still cannot confirm its
/// address is reported to the joined client instead of starting silently.
#[tokio::test]
async fn timed_out_address_setup_retries_once_then_reports_the_unconfirmed_signer() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let (requests, codes) =
                account_setup(vec![Err(SignError::TimedOut), Ok(vec![7; 20])]).await;
            assert_eq!(requests, 2, "one retry after a timeout");
            assert!(
                !codes
                    .iter()
                    .any(|code| code == "signer.address_unconfirmed"),
                "{codes:?}"
            );

            let (requests, codes) =
                account_setup(vec![Err(SignError::TimedOut), Err(SignError::TimedOut)]).await;
            assert_eq!(requests, 2, "the retry is bounded");
            assert!(
                codes
                    .iter()
                    .any(|code| code == "signer.address_unconfirmed"),
                "{codes:?}"
            );

            let (requests, codes) = account_setup(vec![Err(SignError::Refused)]).await;
            assert_eq!(requests, 1, "a refusal is not retried");
            assert!(
                codes
                    .iter()
                    .any(|code| code == "signer.address_unconfirmed"),
                "{codes:?}"
            );

            let (requests, codes) = account_setup(vec![Ok(vec![7; 20])]).await;
            assert_eq!(requests, 1);
            assert!(
                !codes
                    .iter()
                    .any(|code| code == "signer.address_unconfirmed"),
                "{codes:?}"
            );
        })
        .await;
}
