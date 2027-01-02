//! TEAL-1015: a managed write refused after the engine's claim but before the send is
//! reported as not sent. Anything that may have left stays unconfirmed. Real transport and
//! loopback sockets, so "sent" means bytes that reached the other side.
use super::*;
use crate::{HttpRoute, RoutingPlan};
use safe_cex_engine::classify::WriteFact;
use safe_cex_engine::error::ErrorCause;
use safe_cex_engine::request_context::{
    Context, Operation, Policy, ReconciliationData, RetryPolicy, Scope,
};
use safe_cex_engine::{Cx, Method, Notice, Outcome, Response, book::Book};
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const COMMAND: safe_cex_engine::CommandId = 7;
const REFUSED: &str = "The command ran out of time.";

/// Cancels, then writes a replacement in a second leg of the same command.
#[derive(Default)]
struct TwoStep {
    url: String,
    timeout_ms: u32,
    replaces: bool,
}
impl TwoStep {
    fn policy(&self) -> Policy {
        Policy {
            operation: Operation::Mutation,
            credential: None,
            timeout_ms: self.timeout_ms,
            pacing: None,
            retry: RetryPolicy::Never,
        }
    }
    fn write(&self, cx: &mut Cx<'_, (Context, bool)>, context: Context, last: bool) {
        cx.request_managed(
            context.clone(),
            None,
            Method::Post,
            self.url.clone(),
            Some("{}".into()),
            (context, last),
        )
        .unwrap();
    }
}
impl Venue for TwoStep {
    type Pending = (Context, bool);
    fn start(&mut self, _: &mut Cx<'_, Self::Pending>) {}
    fn on_command(&mut self, cx: &mut Cx<'_, Self::Pending>, command: Command) {
        if let Command::CancelOrders { command, .. } = command {
            let context = cx
                .http_context(Scope::Command(command), self.policy())
                .unwrap();
            self.write(cx, context, !self.replaces);
        }
    }
    fn capture_http_reconciliation(&self, _: &Self::Pending) -> Result<ReconciliationData, Error> {
        ReconciliationData::new("order".into())
    }
    fn on_response(
        &mut self,
        cx: &mut Cx<'_, Self::Pending>,
        (context, last): Self::Pending,
        _: Response<'_>,
    ) {
        let order_ids = vec!["first".into()];
        cx.http_write_fact(&context, WriteFact::Accepted { order_ids }, None)
            .unwrap();
        if last {
            cx.done_context(&context, "null".into()).unwrap();
        } else {
            let next = cx.http_leg_context(&context, self.policy()).unwrap();
            self.write(cx, next, true);
        }
    }
    fn on_http_preparation_failed(
        &mut self,
        cx: &mut Cx<'_, Self::Pending>,
        (context, _): Self::Pending,
        _: Error,
        error: VenueError,
    ) {
        cx.fail_context(&context, error).unwrap();
    }
    fn on_request_failed(
        &mut self,
        cx: &mut Cx<'_, Self::Pending>,
        (context, _): Self::Pending,
        error: &str,
    ) {
        cx.fail_context(&context, VenueError::new(error)).unwrap();
    }
    fn on_open(&mut self, _: &mut Cx<'_, Self::Pending>, _: SocketId) {}
    fn on_message(&mut self, _: &mut Cx<'_, Self::Pending>, _: SocketId, _: &str) {}
    fn on_close(&mut self, _: &mut Cx<'_, Self::Pending>, _: SocketId, _: u16) {}
    fn on_timer(&mut self, _: &mut Cx<'_, Self::Pending>, _: TimerId) {}
    fn book(&self, _: &str) -> Option<&Book> {
        None
    }
    fn books(&self) -> Box<dyn Iterator<Item = (&str, &Book)> + '_> {
        Box::new(std::iter::empty())
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Reply {
    Ok,
    /// Reads the request, then drops the connection.
    Drop,
    /// Reads the request and never answers.
    Hold,
    /// Refuses with this status line and body, as the proxy edge or the venue would.
    Refuse(&'static str, &'static str),
}

/// A venue that counts the requests that reached it.
async fn venue(reply: Reply) -> (String, Arc<AtomicUsize>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/order", listener.local_addr().unwrap());
    let received = Arc::new(AtomicUsize::new(0));
    let count = received.clone();
    tokio::spawn(async move {
        let mut held = Vec::new();
        while let Ok((mut socket, _)) = listener.accept().await {
            let mut bytes = Vec::new();
            while !bytes.windows(6).any(|end| end == b"\r\n\r\n{}") {
                let mut next = [0; 1024];
                match socket.read(&mut next).await {
                    Ok(0) | Err(_) => break,
                    Ok(read) => bytes.extend_from_slice(&next[..read]),
                }
            }
            count.fetch_add(1, Ordering::SeqCst);
            match reply {
                Reply::Ok => {
                    let answer =
                        b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}";
                    let _ = socket.write_all(answer).await;
                }
                Reply::Drop => drop(socket),
                Reply::Hold => held.push(socket),
                Reply::Refuse(status, body) => {
                    let answer = format!(
                        "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = socket.write_all(answer.as_bytes()).await;
                }
            }
        }
    });
    (url, received)
}

/// Counts every authority check, and refuses once `passes` of them have allowed the write.
fn fence(passes: usize) -> CommandFence {
    let checks = AtomicUsize::new(0);
    Arc::new(move || {
        if checks.fetch_add(1, Ordering::SeqCst) < passes {
            Ok(())
        } else {
            Err(REFUSED)
        }
    })
}

async fn run(
    probe: TwoStep,
    transport: NetworkTransport,
    fence: CommandFence,
) -> Result<(), VenueError> {
    let mut host = Host::new(
        safe_cex_engine::test_support::seeded_engine(probe),
        transport,
    );
    host.engine.start(now_ms());
    host.command_fences.insert(COMMAND, fence);
    host.engine.handle(
        now_ms(),
        Event::Command(Command::CancelOrders {
            command: COMMAND,
            ids: vec!["order".into()],
        }),
    );
    let mut settled = Vec::new();
    let mut notice = |notice| match notice {
        Notice::CommandDone { command, .. } if command == COMMAND => settled.push(Ok(())),
        Notice::CommandFailed { command, error } if command == COMMAND => settled.push(Err(error)),
        _ => (),
    };
    host.execute(&mut notice);
    // Long enough for every case to settle, and for a wrong second answer or resend to show.
    let until = tokio::time::Instant::now() + Duration::from_millis(1_200);
    while let Ok(Some(event)) = tokio::time::timeout_at(until, host.inbox.recv()).await {
        host.dispatch(event);
        host.execute(&mut notice);
    }
    assert_eq!(settled.len(), 1, "one terminal answer: {settled:?}");
    settled.remove(0)
}

fn single(url: &str) -> TwoStep {
    TwoStep {
        url: url.into(),
        timeout_ms: 5_000,
        replaces: false,
    }
}

/// The checks run before the claim, at the handoff, and inside the scheduled send.
const PASSES_TO_HANDOFF: usize = 1;
const PASSES_TO_SEND: usize = 2;
const PASSES_ONE_WRITE: usize = 3;

#[tokio::test]
async fn a_write_refused_after_its_claim_is_not_sent_and_keeps_its_reason() {
    for passes in [0, PASSES_TO_HANDOFF, PASSES_TO_SEND] {
        let (url, received) = venue(Reply::Ok).await;
        let error = run(single(&url), NetworkTransport::new(), fence(passes))
            .await
            .unwrap_err();
        assert_eq!(error.outcome, Some(Outcome::NotSent), "{passes}: {error:?}");
        assert_eq!(error.message, REFUSED, "{passes}");
        assert_eq!(received.load(Ordering::SeqCst), 0, "{passes}");
    }
    // Control: one more pass and the same write goes out and is confirmed.
    let (url, received) = venue(Reply::Ok).await;
    run(
        single(&url),
        NetworkTransport::new(),
        fence(PASSES_ONE_WRITE),
    )
    .await
    .unwrap();
    assert_eq!(received.load(Ordering::SeqCst), 1);
}

/// TEAL-1617: what was refused before its claim never left, so its edit has not begun with it.
#[tokio::test]
async fn a_managed_write_refused_before_its_claim_begins_no_edit() {
    for holds in [true, false] {
        let (url, received) = venue(Reply::Ok).await;
        let mut host = Host::new(
            safe_cex_engine::test_support::seeded_engine(single(&url)),
            NetworkTransport::new(),
        );
        host.engine.start(now_ms());
        let authority = safe_cex_engine::test_support::Revocable::default();
        assert!(holds || authority.revoke());
        let edit = Command::AmendOrder {
            command: COMMAND,
            id: "order".into(),
            price: Some(1.),
            amount: None,
        };
        host.command_guards
            .insert(COMMAND, WriteGuard::new(authority.authority(), &edit));
        let cancel = Command::CancelOrders {
            command: COMMAND,
            ids: vec!["order".into()],
        };
        host.engine.handle(now_ms(), Event::Command(cancel));
        let mut settled = false;
        let mut notice = |notice| {
            settled |= matches!(
                notice,
                Notice::CommandDone { .. } | Notice::CommandFailed { .. }
            );
        };
        host.execute(&mut notice);
        let until = tokio::time::Instant::now() + Duration::from_millis(600);
        while let Ok(Some(event)) = tokio::time::timeout_at(until, host.inbox.recv()).await {
            host.dispatch(event);
            host.execute(&mut notice);
        }
        assert!(settled);
        assert_eq!(received.load(Ordering::SeqCst), usize::from(holds));
        let begun = host.command_guards[&COMMAND].begun.load(Ordering::SeqCst);
        assert_eq!(begun != NONE_BEGUN, holds);
    }
}

#[tokio::test]
async fn a_write_refused_by_expired_account_authority_after_its_claim_is_not_sent() {
    // Preparation, bind and readiness each check once; the next check is the send's own.
    let (url, received) = venue(Reply::Ok).await;
    let checks = Arc::new(AtomicUsize::new(0));
    let seen = checks.clone();
    let transport = NetworkTransport::new()
        .with_io_guard(Arc::new(move || seen.fetch_add(1, Ordering::SeqCst) < 3));
    let error = run(single(&url), transport, fence(usize::MAX))
        .await
        .unwrap_err();
    assert_eq!(checks.load(Ordering::SeqCst), 4);
    assert_eq!(error.outcome, Some(Outcome::NotSent), "{error:?}");
    assert_eq!(error.message, "account IO authority expired");
    assert_eq!(received.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn a_write_lost_during_or_after_its_send_stays_unconfirmed_and_is_never_resent() {
    for (reply, timeout_ms) in [(Reply::Drop, 5_000), (Reply::Hold, 300)] {
        let (url, received) = venue(reply).await;
        let probe = TwoStep {
            timeout_ms,
            ..single(&url)
        };
        // The fence expires as soon as the write is out: that must not rewrite its outcome.
        let error = run(probe, NetworkTransport::new(), fence(PASSES_ONE_WRITE))
            .await
            .unwrap_err();
        assert_eq!(error.outcome, Some(Outcome::Unknown), "{error:?}");
        assert_eq!(received.load(Ordering::SeqCst), 1);
    }
}

fn proxied() -> NetworkTransport {
    NetworkTransport::with_routing(
        RoutingPlan {
            http: HttpRoute {
                authorize: true,
                ..HttpRoute::default()
            },
            ..RoutingPlan::default()
        },
        Arc::new(|| Box::pin(async { Ok("edge-token".to_owned()) })),
    )
}

/// TEAL-823: the edge checks our login before it forwards, so its exact refusal proves the
/// venue got nothing. Any other answer proves nothing. No refusal is ever sent again.
#[tokio::test]
async fn a_write_our_own_proxy_login_refused_is_not_sent_and_never_resent() {
    for (status, body, outcome) in [
        (
            "401 Unauthorized",
            "Authorization header is missing",
            Outcome::NotSent,
        ),
        ("403 Forbidden", "Invalid JWT", Outcome::NotSent),
        ("401 Unauthorized", "Invalid JWT", Outcome::Unknown),
        (
            "403 Forbidden",
            r#"{"message":"Invalid JWT"}"#,
            Outcome::Unknown,
        ),
    ] {
        let (url, received) = venue(Reply::Refuse(status, body)).await;
        let error = run(single(&url), proxied(), fence(usize::MAX))
            .await
            .unwrap_err();
        assert_eq!(error.outcome, Some(outcome), "{status} {body}: {error:?}");
        assert_eq!(
            error.cause_code == Some(ErrorCause::ProxyAuthorization),
            outcome == Outcome::NotSent,
            "{status} {body}: {error:?}"
        );
        assert_eq!(received.load(Ordering::SeqCst), 1, "{status} {body}");
    }
}

#[tokio::test]
async fn a_second_step_our_own_proxy_refused_keeps_the_first_steps_effect() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/order", listener.local_addr().unwrap());
    let received = Arc::new(AtomicUsize::new(0));
    let count = received.clone();
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let mut bytes = Vec::new();
            while !bytes.windows(6).any(|end| end == b"\r\n\r\n{}") {
                let mut next = [0; 1024];
                match socket.read(&mut next).await {
                    Ok(0) | Err(_) => break,
                    Ok(read) => bytes.extend_from_slice(&next[..read]),
                }
            }
            let answer = if count.fetch_add(1, Ordering::SeqCst) == 0 {
                "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}"
            } else {
                "HTTP/1.1 403 Forbidden\r\nContent-Length: 11\r\nConnection: close\r\n\r\nInvalid JWT"
            };
            let _ = socket.write_all(answer.as_bytes()).await;
        }
    });
    let probe = TwoStep {
        replaces: true,
        ..single(&url)
    };
    let error = run(probe, proxied(), fence(usize::MAX)).await.unwrap_err();
    assert_eq!(error.outcome, None, "{error:?}");
    assert_eq!(error.partial.unwrap().order_ids, ["first"]);
    assert_eq!(received.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn a_second_step_refused_after_its_claim_keeps_the_first_steps_effect() {
    for second in [PASSES_TO_HANDOFF, PASSES_TO_SEND] {
        let (url, received) = venue(Reply::Ok).await;
        let probe = TwoStep {
            replaces: true,
            ..single(&url)
        };
        let error = run(
            probe,
            NetworkTransport::new(),
            fence(PASSES_ONE_WRITE + second),
        )
        .await
        .unwrap_err();
        // Neither "not sent" (the first step was) nor "unknown" (both steps are known).
        assert_eq!(error.outcome, None, "{error:?}");
        assert_eq!(error.message, REFUSED);
        assert_eq!(error.partial.unwrap().order_ids, ["first"]);
        assert_eq!(received.load(Ordering::SeqCst), 1);
    }
}

/// A refusal is believed only for a write nothing has answered or settled.
#[tokio::test]
async fn a_refusal_cannot_rewrite_an_answered_or_settled_write() {
    let (url, received) = venue(Reply::Hold).await;
    let mut host = Host::new(
        safe_cex_engine::test_support::seeded_engine(single(&url)),
        NetworkTransport::new(),
    );
    host.engine.start(now_ms());
    host.engine.handle(
        now_ms(),
        Event::Command(Command::CancelOrders {
            command: COMMAND,
            ids: vec!["order".into()],
        }),
    );
    let mut failures = Vec::new();
    let mut notice = |notice| {
        if let Notice::CommandFailed { error, .. } = notice {
            failures.push(error);
        }
    };
    host.execute(&mut notice);
    while received.load(Ordering::SeqCst) == 0 {
        if let Ok(Some(event)) =
            tokio::time::timeout(Duration::from_millis(20), host.inbox.recv()).await
        {
            host.dispatch(event);
            host.execute(&mut notice);
        }
    }
    let request = *host.managed_http.resources.keys().next().unwrap();
    host.dispatch(HostEvent::HttpStart {
        request,
        status: 200,
        headers: String::new(),
    });
    for _ in 0..2 {
        host.dispatch(HostEvent::HttpNotSent(
            request,
            SendRefusal::Authority(REFUSED),
        ));
        host.execute(&mut notice);
    }
    assert_eq!(failures.len(), 1, "{failures:?}");
    assert_eq!(failures[0].outcome, Some(Outcome::Unknown));
}
