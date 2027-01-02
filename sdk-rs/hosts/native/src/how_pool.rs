//! One HOW tunnel socket per account route, shared by its requests.
//!
//! Every `rpc.http` carries its own nonce, so requests multiplex on one socket and
//! answers may come in any order. A dropped socket fails its in-flight requests with
//! a transport error (the engine retries them); the next request reopens it, after a
//! jittered backoff when opening failed. Opens are capped per process, so a stalled
//! edge or a mass reconnect cannot turn into an upgrade storm. A socket whose token is
//! about to end signs in again in place (`how_sign_in`), and no request is sent twice for it.
use crate::Events;
use crate::how_sign_in::SignIn;
use crate::routing::{
    ProxyTokenProvider, Socket, TunnelMessage, authenticate_how, decode_binary, http_response,
    ping, report_response, send_token,
};
use crate::transport::{SendFailure, SendRefusal};
use futures_util::{SinkExt, StreamExt};
use safe_cex_engine::RequestId;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{mpsc, oneshot};
use tokio::time::Instant;
use tokio_tungstenite::tungstenite::Message;

/// A failed open waits this long before the next, doubling to MAX_BACKOFF, with jitter.
const BASE_BACKOFF: Duration = Duration::from_millis(500);
const MAX_BACKOFF: Duration = Duration::from_secs(30);
/// A socket that drops sooner than this after opening counts as a failed open.
const SHORT_LIVED: Duration = Duration::from_secs(10);
/// One write to an open socket (a request, a pong, a ping, a close) may take this
/// long; a stalled one is a drop, so it cannot wedge every request on the route.
const WRITE_TIMEOUT: Duration = Duration::from_secs(5);
/// Opening and authenticating one socket may take this long.
const OPEN_TIMEOUT: Duration = Duration::from_secs(15);
/// Tunnel opens per process: a burst of this many, refilled at this rate per second.
const OPEN_BURST: f64 = 120.0;
const OPENS_PER_SECOND: f64 = 2.0;

/// The process-wide budget of tunnel opens.
pub(crate) struct OpenCap {
    burst: f64,
    per_second: f64,
    state: Mutex<(f64, Instant)>,
    logged: Mutex<Option<Instant>>,
}

impl OpenCap {
    pub(crate) fn new(burst: f64, per_second: f64) -> Self {
        Self {
            burst,
            per_second,
            state: Mutex::new((burst, Instant::now())),
            logged: Mutex::new(None),
        }
    }

    fn process() -> Arc<Self> {
        static CAP: std::sync::OnceLock<Arc<OpenCap>> = std::sync::OnceLock::new();
        CAP.get_or_init(|| Arc::new(Self::new(OPEN_BURST, OPENS_PER_SECOND)))
            .clone()
    }

    /// How long until an open is allowed, taking it when the answer is zero.
    fn take(&self, now: Instant) -> Duration {
        let mut state = self.state.lock().unwrap();
        let refilled =
            (state.0 + now.duration_since(state.1).as_secs_f64() * self.per_second).min(self.burst);
        *state = (refilled, now);
        if refilled >= 1.0 {
            state.0 -= 1.0;
            return Duration::ZERO;
        }
        Duration::from_secs_f64((1.0 - refilled) / self.per_second)
    }

    async fn acquire(&self, url: &str) {
        loop {
            let wait = self.take(Instant::now());
            if wait.is_zero() {
                return;
            }
            self.log_wait(url, wait);
            tokio::time::sleep(wait).await;
        }
    }

    /// A request waiting on the cap is logged, at most every 10 s per process.
    fn log_wait(&self, url: &str, wait: Duration) {
        let now = Instant::now();
        let mut logged = self.logged.lock().unwrap();
        if logged.is_some_and(|at| now.duration_since(at) < Duration::from_secs(10)) {
            return;
        }
        *logged = Some(now);
        eprintln!(
            "{}",
            serde_json::json!({
                "level": "warn",
                "source": "safe-cex-native",
                "msg": format!(
                    "HTTP tunnel opens capped at {}/s: {} waits {}ms to open",
                    self.per_second,
                    crate::transport::host_of(url),
                    wait.as_millis()
                ),
            })
        );
    }
}

/// The jittered wait before the next open after `failures` failed opens in a row.
fn backoff(base: Duration, failures: u32) -> Duration {
    let doubled = base.saturating_mul(1 << failures.saturating_sub(1).min(16));
    let capped = doubled.min(MAX_BACKOFF);
    let mut bytes = [0u8; 2];
    let _ = getrandom::getrandom(&mut bytes);
    let fraction = f64::from(u16::from_le_bytes(bytes)) / f64::from(u16::MAX);
    capped.mul_f64(0.5 + fraction / 2.0)
}

struct Job {
    nonce: String,
    packet: String,
    request: RequestId,
    events: Events,
    done: oneshot::Sender<Result<(), SendFailure>>,
    guard: Option<crate::transport::IoGuard>,
    /// The sign-in it was sent under (`SignIn::epoch`).
    epoch: u64,
}

enum Command {
    /// Answered once the socket is open and authenticated, or with why it is not.
    Ready(oneshot::Sender<Result<(), String>>),
    Send(Job),
}

/// One route's socket, as its requests see it.
#[derive(Clone)]
pub(crate) struct HowConnection {
    commands: mpsc::UnboundedSender<Command>,
}

impl HowConnection {
    /// Waits until the socket is open and authenticated, opening it if it is not.
    pub(crate) async fn ready(&self) -> Result<(), String> {
        let (answer, answered) = oneshot::channel();
        self.commands
            .send(Command::Ready(answer))
            .map_err(|_| "HTTP tunnel connection failed".to_owned())?;
        answered
            .await
            .unwrap_or_else(|_| Err("HTTP tunnel connection failed".into()))
    }

    /// Sends one `rpc.http`, rechecking authority when its queued job reaches the socket.
    pub(crate) async fn request(
        &self,
        request: RequestId,
        packet: String,
        events: Events,
        guard: Option<crate::transport::IoGuard>,
    ) -> Result<(), SendFailure> {
        let (done, finished) = oneshot::channel();
        let job = Job {
            nonce: format!("native-{}", request.0),
            packet,
            request,
            events,
            done,
            guard,
            epoch: 0,
        };
        self.commands
            .send(Command::Send(job))
            .map_err(|_| SendFailure::NotSent(SendRefusal::Tunnel))?;
        finished
            .await
            .unwrap_or_else(|_| Err(SendFailure::Unconfirmed("HTTP tunnel closed".into())))
    }
}

/// An account's HOW sockets, one per tunnel URL. Dropping it closes them.
#[derive(Default)]
pub(crate) struct HowPool {
    connections: Mutex<HashMap<String, HowConnection>>,
}

impl HowPool {
    pub(crate) fn connection(
        &self,
        url: &str,
        headers: Vec<(String, String)>,
        tokens: ProxyTokenProvider,
    ) -> HowConnection {
        self.connection_with(url, headers, tokens, OpenCap::process(), BASE_BACKOFF)
    }

    fn connection_with(
        &self,
        url: &str,
        headers: Vec<(String, String)>,
        tokens: ProxyTokenProvider,
        cap: Arc<OpenCap>,
        base_backoff: Duration,
    ) -> HowConnection {
        let mut connections = self.connections.lock().unwrap();
        if let Some(connection) = connections.get(url)
            && !connection.commands.is_closed()
        {
            return connection.clone();
        }
        let (commands, received) = mpsc::unbounded_channel();
        let route = Route {
            url: url.to_owned(),
            headers,
            tokens,
            cap,
            base_backoff,
        };
        tokio::spawn(run(route, received));
        let connection = HowConnection { commands };
        connections.insert(url.to_owned(), connection.clone());
        connection
    }
}

struct Route {
    url: String,
    headers: Vec<(String, String)>,
    tokens: ProxyTokenProvider,
    cap: Arc<OpenCap>,
    base_backoff: Duration,
}

impl Route {
    /// The tunnel URL with a fresh `t`, as the browser's adapter dials it.
    fn dial_url(&self) -> Result<String, String> {
        let mut url = reqwest::Url::parse(&self.url).map_err(|_| "Invalid HTTP tunnel URL")?;
        let retained: Vec<_> = url
            .query_pairs()
            .filter(|(name, _)| name != "v" && name != "t")
            .map(|(name, value)| (name.into_owned(), value.into_owned()))
            .collect();
        url.set_query(None);
        url.query_pairs_mut()
            .extend_pairs(retained)
            .append_pair("v", "2")
            .append_pair("t", &format!("{:.0}", crate::now_ms()));
        Ok(url.into())
    }

    async fn open(&self) -> Result<(Socket, SignIn), String> {
        self.cap.acquire(&self.url).await;
        let url = self.dial_url()?;
        let opening = async {
            let mut socket = crate::transport::open_socket(&url, self.headers.clone()).await?;
            let token = authenticate_how(&mut socket, &self.tokens).await?;
            Ok::<_, String>((socket, SignIn::new(self.tokens.clone(), token)))
        };
        match tokio::time::timeout(OPEN_TIMEOUT, opening).await {
            Ok(Ok(opened)) => Ok(opened),
            Ok(Err(error)) => {
                crate::transport::log_open_failure(&url, &error, None, None);
                Err(error)
            }
            Err(_) => {
                crate::transport::log_open_failure(&url, "timed out after 15s", None, None);
                Err("timed out".into())
            }
        }
    }
}

/// The next frame of an open socket; never resolves while there is none.
async fn next_frame(
    socket: &mut Option<Socket>,
) -> Option<Result<Message, tokio_tungstenite::tungstenite::Error>> {
    match socket {
        Some(socket) => socket.next().await,
        None => std::future::pending().await,
    }
}

/// After a drop: a long-lived socket reopens at once; a short-lived one backs off as a failure.
fn after_drop(opened_at: Instant, failures: &mut u32, next_open: &mut Instant, base: Duration) {
    if opened_at.elapsed() < SHORT_LIVED {
        *failures = failures.saturating_add(1);
        *next_open = Instant::now() + backoff(base, *failures);
    } else {
        *failures = 0;
    }
}

fn fail_all(in_flight: &mut HashMap<String, Job>, error: &str) {
    for (_, job) in in_flight.drain() {
        let _ = job
            .done
            .send(Err(SendFailure::Unconfirmed(error.to_owned())));
    }
}

async fn run(route: Route, mut commands: mpsc::UnboundedReceiver<Command>) {
    let mut socket: Option<Socket> = None;
    // The open socket's; it means nothing while there is none.
    let mut sign_in = SignIn::new(route.tokens.clone(), None);
    let mut opened_at = Instant::now();
    let mut waiting: Vec<oneshot::Sender<Result<(), String>>> = Vec::new();
    let mut in_flight: HashMap<String, Job> = HashMap::new();
    let mut failures = 0u32;
    let mut next_open = Instant::now();
    let mut prune = tokio::time::interval(Duration::from_secs(5));
    loop {
        if socket.is_none() && !waiting.is_empty() {
            // The backoff and the open both end early when the account is gone:
            // a disposed host must not go on to send its token.
            let (at, opener) = (next_open, &route);
            let opening = async move {
                tokio::time::sleep_until(at).await;
                opener.open().await
            };
            tokio::pin!(opening);
            let opened = loop {
                tokio::select! {
                    opened = &mut opening => break opened,
                    command = commands.recv() => match command {
                        None => return,
                        Some(Command::Ready(waiter)) => waiting.push(waiter),
                        Some(Command::Send(job)) => {
                            let _ = job.done.send(Err(SendFailure::NotSent(SendRefusal::Tunnel)));
                        }
                    },
                }
            };
            match opened {
                Ok((opened, signed_in)) => {
                    socket = Some(opened);
                    sign_in = signed_in;
                    opened_at = Instant::now();
                    for waiter in waiting.drain(..) {
                        let _ = waiter.send(Ok(()));
                    }
                }
                Err(error) => {
                    failures = failures.saturating_add(1);
                    next_open = Instant::now() + backoff(route.base_backoff, failures);
                    let error = format!("HTTP tunnel connection failed: {error}");
                    for waiter in waiting.drain(..) {
                        let _ = waiter.send(Err(error.clone()));
                    }
                }
            }
            continue;
        }
        tokio::select! {
            // What waits here goes out, in order, once the tunnel has answered a sign-in.
            command = commands.recv(), if socket.is_none() || !sign_in.settling() => match command {
                None => break,
                Some(Command::Ready(waiter)) => {
                    if socket.is_some() && sign_in.signed_in() {
                        let _ = waiter.send(Ok(()));
                    } else {
                        waiting.push(waiter);
                    }
                }
                Some(Command::Send(mut job)) => {
                    if job.done.is_closed() { continue; }
                    if !job.guard.as_ref().is_none_or(|guard| guard()) {
                        let _ = job.done.send(Err(SendFailure::NotSent(SendRefusal::AccountAuthority)));
                        continue;
                    }
                    let Some(open) = socket.as_mut() else {
                        let _ = job.done.send(Err(SendFailure::NotSent(SendRefusal::Tunnel)));
                        continue;
                    };
                    if !sign_in.signed_in() {
                        let _ = job.done.send(Err(SendFailure::NotSent(SendRefusal::TunnelSignIn)));
                        continue;
                    }
                    job.epoch = sign_in.epoch;
                    let deadline = Instant::now() + WRITE_TIMEOUT;
                    let ready = std::future::poll_fn(|cx| open.poll_ready_unpin(cx));
                    let ready = tokio::time::timeout_at(deadline, ready).await;
                    // A ready socket takes the frame at once, so nothing waits between this
                    // check and the write.
                    if matches!(ready, Ok(Ok(()))) && !job.guard.as_ref().is_none_or(|guard| guard()) {
                        let _ = job.done.send(Err(SendFailure::NotSent(SendRefusal::AccountAuthority)));
                        continue;
                    }
                    // A socket that never became ready was never given this frame.
                    let handed = matches!(ready, Ok(Ok(())));
                    let packet = Message::text(job.packet.clone());
                    let sent = match ready {
                        Ok(Ok(())) => tokio::time::timeout_at(deadline, open.send(packet)).await,
                        stalled => stalled,
                    };
                    match sent {
                        Ok(Ok(())) => {
                            in_flight.insert(job.nonce.clone(), job);
                        }
                        Ok(Err(_)) | Err(_) => {
                            let _ = job.done.send(Err(if handed {
                                SendFailure::Unconfirmed("HTTP tunnel handoff failed".into())
                            } else {
                                SendFailure::NotSent(SendRefusal::Tunnel)
                            }));
                            socket = None;
                            after_drop(opened_at, &mut failures, &mut next_open, route.base_backoff);
                            fail_all(&mut in_flight, "HTTP tunnel closed");
                        }
                    }
                }
            },
            token = sign_in.next_token(), if socket.is_some() => {
                if let Some(open) = socket.as_mut() {
                    if send_token(open, &token).await.is_ok() {
                        sign_in.sent(token);
                    } else {
                        socket = None;
                        after_drop(opened_at, &mut failures, &mut next_open, route.base_backoff);
                        fail_all(&mut in_flight, "HTTP tunnel closed");
                    }
                }
            }
            frame = next_frame(&mut socket) => {
                let message = match frame {
                    Some(Ok(Message::Text(text))) => serde_json::from_str::<TunnelMessage>(&text)
                        .map(|message| (message, None))
                        .map_err(|error| error.to_string()),
                    Some(Ok(Message::Binary(bytes))) => decode_binary(&bytes),
                    Some(Ok(Message::Ping(_))) => {
                        if let Some(open) = socket.as_mut()
                            && !matches!(tokio::time::timeout(WRITE_TIMEOUT, open.flush()).await, Ok(Ok(())))
                        {
                            socket = None;
                            after_drop(opened_at, &mut failures, &mut next_open, route.base_backoff);
                            fail_all(&mut in_flight, "HTTP tunnel closed");
                        }
                        continue;
                    }
                    Some(Ok(Message::Close(_))) | None => Err("tunnel closed".into()),
                    Some(Err(error)) => Err(error.to_string()),
                    Some(Ok(_)) => continue,
                };
                match message {
                    Ok((message, binary)) => {
                        if message.kind == "heartbeat" {
                            if let Some(open) = socket.as_mut()
                                && !matches!(tokio::time::timeout(WRITE_TIMEOUT, ping(open)).await, Ok(Ok(())))
                            {
                                socket = None;
                                after_drop(opened_at, &mut failures, &mut next_open, route.base_backoff);
                                fail_all(&mut in_flight, "HTTP tunnel closed");
                            }
                            continue;
                        }
                        if message.kind == "rpc.auth" {
                            sign_in.answered(message.accepts_sign_in());
                            if sign_in.signed_in() {
                                for waiter in waiting.drain(..) {
                                    let _ = waiter.send(Ok(()));
                                }
                            }
                            continue;
                        }
                        if message.kind != "rpc.http" {
                            continue;
                        }
                        let Some(job) = message.nonce.as_ref().and_then(|nonce| in_flight.remove(nonce)) else {
                            continue;
                        };
                        if message.refused_for_sign_in() {
                            sign_in.request_refused(job.epoch);
                            let _ = job.done.send(Err(SendFailure::NotSent(SendRefusal::TunnelSignIn)));
                            continue;
                        }
                        let result = http_response(message, binary).map(|(status, headers, body)| {
                            report_response(job.request, status, headers, &body, &job.events);
                        }).map_err(SendFailure::Unconfirmed);
                        let _ = job.done.send(result);
                    }
                    Err(error) => {
                        // A malformed frame is the socket's fault as much as a drop: start over.
                        if let Some(mut open) = socket.take() {
                            let _ = tokio::time::timeout(WRITE_TIMEOUT, open.close(None)).await;
                        }
                        after_drop(opened_at, &mut failures, &mut next_open, route.base_backoff);
                        fail_all(&mut in_flight, &format!("HTTP tunnel closed: {error}"));
                    }
                }
            }
            _ = prune.tick() => {
                // A request past its own deadline gave up; its answer, if any, goes nowhere.
                in_flight.retain(|_, job| !job.done.is_closed());
                waiting.retain(|waiter| !waiter.is_closed());
                if sign_in.overdue() && in_flight.is_empty() && let Some(mut open) = socket.take() {
                    let _ = tokio::time::timeout(WRITE_TIMEOUT, open.close(None)).await;
                    after_drop(opened_at, &mut failures, &mut next_open, route.base_backoff);
                }
            }
        }
    }
    if let Some(mut open) = socket {
        let _ = tokio::time::timeout(WRITE_TIMEOUT, open.close(None)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::HostEvent;
    use crate::how_sign_in::RENEWAL_POLL;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::net::TcpListener;

    fn tokens() -> ProxyTokenProvider {
        Arc::new(|| Box::pin(async { Ok("token".to_owned()) }))
    }

    fn answer(nonce: &str, body: &str) -> String {
        serde_json::json!({"type": "rpc.http", "nonce": nonce,
            "data": {"status": 200, "headers": {}, "data_raw": body}})
        .to_string()
    }

    type ServerSocket = tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>;

    /// The tunnel side of an upgrade: greets, then accepts the token.
    async fn greet_and_authenticate(stream: tokio::net::TcpStream) -> Option<ServerSocket> {
        let mut socket = tokio_tungstenite::accept_async(stream).await.ok()?;
        let greeting = serde_json::json!({"type": "serverTime"}).to_string();
        let _ = tokio::time::timeout(Duration::from_secs(5), socket.send(Message::text(greeting)))
            .await;
        while let Some(Ok(Message::Text(text))) = socket.next().await {
            if text.contains("rpc.auth") {
                let auth = Message::text(r#"{"type":"rpc.auth"}"#);
                let _ = tokio::time::timeout(Duration::from_secs(5), socket.send(auth)).await;
                break;
            }
        }
        Some(socket)
    }

    /// Answers every `rpc.http` with its own nonce as the body, until the socket ends.
    async fn answer_each_request(mut socket: ServerSocket) {
        while let Some(Ok(Message::Text(text))) = socket.next().await {
            let packet: serde_json::Value = serde_json::from_str(&text).unwrap();
            let nonce = packet["nonce"].as_str().unwrap().to_owned();
            let reply = Message::text(answer(&nonce, &format!("body {nonce}")));
            let _ = tokio::time::timeout(Duration::from_secs(5), socket.send(reply)).await;
        }
    }

    fn http_body(received: &mut mpsc::UnboundedReceiver<HostEvent>, id: u64) -> String {
        let mut body = Vec::new();
        while let Ok(event) = received.try_recv() {
            if let HostEvent::HttpChunk(request, chunk) = event
                && request.0 == id
            {
                body.extend(chunk);
            }
        }
        String::from_utf8(body).unwrap()
    }

    /// A tunnel that greets, accepts the token, and hands each socket to `serve`.
    async fn tunnel<F, Fut>(serve: F) -> (String, Arc<AtomicUsize>)
    where
        F: Fn(ServerSocket) -> Fut + Send + Sync + 'static,
        Fut: std::future::Future<Output = ()> + Send + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}/tunnel", listener.local_addr().unwrap());
        let opened = Arc::new(AtomicUsize::new(0));
        let counted = opened.clone();
        let serve = Arc::new(serve);
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                counted.fetch_add(1, Ordering::SeqCst);
                let serve = serve.clone();
                tokio::spawn(async move {
                    if let Some(socket) = greet_and_authenticate(stream).await {
                        serve(socket).await;
                    }
                });
            }
        });
        (url, opened)
    }

    #[tokio::test]
    async fn queued_how_request_rechecks_io_authority_before_the_physical_send() {
        use std::sync::atomic::AtomicBool;
        let received = Arc::new(AtomicUsize::new(0));
        let counted = received.clone();
        let (url, _) = tunnel(move |mut socket| {
            let counted = counted.clone();
            async move {
                while let Some(Ok(Message::Text(text))) = socket.next().await {
                    counted.fetch_add(1, Ordering::SeqCst);
                    let packet: serde_json::Value = serde_json::from_str(&text).unwrap();
                    socket
                        .send(Message::text(answer(
                            packet["nonce"].as_str().unwrap(),
                            "ok",
                        )))
                        .await
                        .unwrap();
                }
            }
        })
        .await;
        let pool = HowPool::default();
        let connection = pool.connection_with(
            &url,
            vec![],
            tokens(),
            Arc::new(OpenCap::new(10.0, 10.0)),
            BASE_BACKOFF,
        );
        connection.ready().await.unwrap();
        let allowed = Arc::new(AtomicBool::new(true));
        let gate = allowed.clone();
        let (events, _) = mpsc::unbounded_channel();
        let packet =
            |id| serde_json::json!({"type":"rpc.http","nonce":format!("native-{id}")}).to_string();
        let mut queued = Box::pin(connection.request(
            RequestId(1),
            packet(1),
            events.clone(),
            Some(Arc::new(move || gate.load(Ordering::SeqCst))),
        ));
        // Queue on the single-thread runtime, then fence before the HOW actor can poll.
        std::future::poll_fn(|cx| {
            assert!(queued.as_mut().poll(cx).is_pending());
            std::task::Poll::Ready(())
        })
        .await;
        allowed.store(false, Ordering::SeqCst);
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(1), queued)
                .await
                .unwrap(),
            Err(SendFailure::NotSent(SendRefusal::AccountAuthority))
        );
        assert_eq!(received.load(Ordering::SeqCst), 0);
        let deadline = tokio::time::Instant::now() + Duration::from_millis(1);
        let mut expired = Box::pin(connection.request(
            RequestId(3),
            packet(3),
            events.clone(),
            Some(Arc::new(move || tokio::time::Instant::now() < deadline)),
        ));
        std::future::poll_fn(|cx| {
            assert!(expired.as_mut().poll(cx).is_pending());
            std::task::Poll::Ready(())
        })
        .await;
        // Hold this actor turn so the queued HOW task first sees an expired deadline.
        std::thread::sleep(Duration::from_millis(2));
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(1), expired)
                .await
                .unwrap(),
            Err(SendFailure::NotSent(SendRefusal::AccountAuthority))
        );
        assert_eq!(received.load(Ordering::SeqCst), 0);
        let monotonic_deadline = tokio::time::Instant::now() + Duration::from_secs(60);
        let engine_deadline = crate::now_ms() + 2.;
        let mut wall_expired = Box::pin(connection.request(
            RequestId(4),
            packet(4),
            events.clone(),
            Some(Arc::new(move || {
                tokio::time::Instant::now() < monotonic_deadline
                    && crate::now_ms() < engine_deadline
            })),
        ));
        std::future::poll_fn(|cx| {
            assert!(wall_expired.as_mut().poll(cx).is_pending());
            std::task::Poll::Ready(())
        })
        .await;
        std::thread::sleep(Duration::from_millis(3));
        assert!(tokio::time::Instant::now() < monotonic_deadline);
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(1), wall_expired)
                .await
                .unwrap(),
            Err(SendFailure::NotSent(SendRefusal::AccountAuthority))
        );
        assert_eq!(received.load(Ordering::SeqCst), 0);
        let mut abandoned = Box::pin(connection.request(
            RequestId(2),
            packet(2),
            events.clone(),
            Some(Arc::new(|| true)),
        ));
        std::future::poll_fn(|cx| {
            assert!(abandoned.as_mut().poll(cx).is_pending());
            std::task::Poll::Ready(())
        })
        .await;
        drop(abandoned);
        connection
            .request(RequestId(3), packet(3), events, Some(Arc::new(|| true)))
            .await
            .unwrap();
        assert_eq!(received.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn requests_share_one_socket_and_answers_may_come_out_of_order() {
        let (url, opened) = tunnel(|mut socket| async move {
            let mut nonces = Vec::new();
            while nonces.len() < 2 {
                let Some(Ok(Message::Text(text))) = socket.next().await else {
                    return;
                };
                let packet: serde_json::Value = serde_json::from_str(&text).unwrap();
                nonces.push(packet["nonce"].as_str().unwrap().to_owned());
            }
            for nonce in nonces.iter().rev() {
                let _ = socket
                    .send(Message::text(answer(nonce, &format!("body {nonce}"))))
                    .await;
            }
            while socket.next().await.is_some() {}
        })
        .await;
        let pool = HowPool::default();
        let connection = pool.connection_with(
            &url,
            vec![],
            tokens(),
            Arc::new(OpenCap::new(10.0, 10.0)),
            BASE_BACKOFF,
        );
        connection.ready().await.unwrap();
        let (events, mut received) = mpsc::unbounded_channel();
        let packet = |id: u64| {
            serde_json::json!({"type": "rpc.http", "nonce": format!("native-{id}")}).to_string()
        };
        let (first, second) = tokio::join!(
            connection.request(RequestId(1), packet(1), events.clone(), None),
            connection.request(RequestId(2), packet(2), events.clone(), None),
        );
        assert_eq!((first, second), (Ok(()), Ok(())));
        let mut bodies = HashMap::new();
        while let Ok(event) = received.try_recv() {
            if let HostEvent::HttpChunk(id, chunk) = event {
                bodies.entry(id.0).or_insert_with(Vec::new).extend(chunk);
            }
        }
        assert_eq!(
            String::from_utf8(bodies[&1].clone()).unwrap(),
            "body native-1"
        );
        assert_eq!(
            String::from_utf8(bodies[&2].clone()).unwrap(),
            "body native-2"
        );
        assert_eq!(
            opened.load(Ordering::SeqCst),
            1,
            "one socket for both requests"
        );
        // The pool hands out that same socket for the route.
        let again = pool.connection(&url, vec![], tokens());
        again.ready().await.unwrap();
        assert_eq!(opened.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn a_drop_mid_flight_fails_the_request_and_the_next_one_reopens() {
        let (url, opened) = tunnel(|mut socket| async move {
            // Takes the request, then drops without answering.
            let _ = socket.next().await;
            let _ = tokio::time::timeout(Duration::from_secs(5), socket.close(None)).await;
        })
        .await;
        let pool = HowPool::default();
        let connection = pool.connection_with(
            &url,
            vec![],
            tokens(),
            Arc::new(OpenCap::new(10.0, 10.0)),
            BASE_BACKOFF,
        );
        connection.ready().await.unwrap();
        let (events, _received) = mpsc::unbounded_channel();
        let packet = serde_json::json!({"type": "rpc.http", "nonce": "native-1"}).to_string();
        let failed = connection.request(RequestId(1), packet, events, None).await;
        // The tunnel took this request, so it may have reached the venue.
        assert!(
            matches!(&failed, Err(SendFailure::Unconfirmed(error)) if error.starts_with("HTTP tunnel closed")),
            "{failed:?}"
        );
        connection.ready().await.unwrap();
        assert_eq!(
            opened.load(Ordering::SeqCst),
            2,
            "reopened for the next request"
        );
    }

    #[tokio::test]
    async fn a_refused_open_backs_off_before_the_next() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}/tunnel", listener.local_addr().unwrap());
        let attempts = Arc::new(Mutex::new(Vec::new()));
        let seen = attempts.clone();
        tokio::spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            while let Ok((mut stream, _)) = listener.accept().await {
                seen.lock().unwrap().push(Instant::now());
                let mut request = [0u8; 2048];
                let _ = stream.read(&mut request).await;
                let _ = stream
                    .write_all(b"HTTP/1.1 429 Too Many Requests\r\ncontent-length: 0\r\n\r\n")
                    .await;
            }
        });
        let pool = HowPool::default();
        let base = Duration::from_millis(400);
        let connection = pool.connection_with(
            &url,
            vec![],
            tokens(),
            Arc::new(OpenCap::new(10.0, 10.0)),
            base,
        );
        let first = connection.ready().await.unwrap_err();
        assert!(
            first.contains("HTTP tunnel connection failed") && first.contains("429"),
            "{first}"
        );
        let second = connection.ready().await;
        assert!(second.is_err());
        let attempts = attempts.lock().unwrap().clone();
        assert_eq!(attempts.len(), 2);
        assert!(
            attempts[1].duration_since(attempts[0]) >= base / 2,
            "waited {:?}",
            attempts[1].duration_since(attempts[0])
        );
    }

    #[tokio::test]
    async fn a_stalled_write_fails_within_the_write_timeout_and_the_next_request_reopens() {
        let served = Arc::new(AtomicUsize::new(0));
        let (url, opened) = tunnel(move |socket| {
            let first = served.fetch_add(1, Ordering::SeqCst) == 0;
            async move {
                if first {
                    // Authenticated, then never reads again: the request's write backs up.
                    tokio::time::sleep(Duration::from_secs(60)).await;
                    drop(socket);
                } else {
                    answer_each_request(socket).await;
                }
            }
        })
        .await;
        let pool = HowPool::default();
        let connection = pool.connection_with(
            &url,
            vec![],
            tokens(),
            Arc::new(OpenCap::new(10.0, 10.0)),
            BASE_BACKOFF,
        );
        connection.ready().await.unwrap();
        let (events, mut received) = mpsc::unbounded_channel();
        let huge = "x".repeat(64 * 1024 * 1024);
        let packet =
            serde_json::json!({"type": "rpc.http", "nonce": "native-1", "pad": huge}).to_string();
        let started = std::time::Instant::now();
        let failed = tokio::time::timeout(
            WRITE_TIMEOUT * 3,
            connection.request(RequestId(1), packet, events.clone(), None),
        )
        .await
        .expect("a stalled write must not wedge the request");
        let waited = started.elapsed();
        assert_eq!(
            failed,
            Err(SendFailure::Unconfirmed(
                "HTTP tunnel handoff failed".into()
            )),
            "part of a stalled write may have left"
        );
        assert!(
            waited >= WRITE_TIMEOUT && waited < WRITE_TIMEOUT + Duration::from_secs(3),
            "failed after {waited:?}"
        );
        assert_eq!(opened.load(Ordering::SeqCst), 1);

        // The stalled socket is gone; the next request opens a fresh one on the same route.
        let again = pool.connection(&url, vec![], tokens());
        assert!(again.commands.same_channel(&connection.commands));
        tokio::time::timeout(OPEN_TIMEOUT, again.ready())
            .await
            .expect("the reopen must not hang")
            .unwrap();
        assert_eq!(opened.load(Ordering::SeqCst), 2, "a fresh socket");
        let packet = serde_json::json!({"type": "rpc.http", "nonce": "native-2"}).to_string();
        let answered = tokio::time::timeout(
            WRITE_TIMEOUT,
            again.request(RequestId(2), packet, events, None),
        )
        .await
        .expect("the fresh socket answers");
        assert_eq!(answered, Ok(()));
        assert_eq!(http_body(&mut received, 2), "body native-2");
    }

    /// Paused time moved in steps paced by real time: a running blocking task stops
    /// auto-advance, so loopback IO lands before a virtual timeout can fire over it.
    async fn stepped<F: std::future::Future>(future: F) -> F::Output {
        const STEP: Duration = Duration::from_millis(100);
        tokio::pin!(future);
        loop {
            let pace = tokio::task::spawn_blocking(|| std::thread::sleep(Duration::from_millis(1)));
            tokio::select! {
                biased;
                output = &mut future => return output,
                _ = pace => tokio::time::advance(STEP).await,
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_five_minute_tunnel_outage_fails_each_attempt_with_backoff_then_recovers() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}/tunnel", listener.local_addr().unwrap());
        let up = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let attempts = Arc::new(Mutex::new(Vec::new()));
        let (serving, seen) = (up.clone(), attempts.clone());
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                seen.lock().unwrap().push(Instant::now());
                if !serving.load(Ordering::SeqCst) {
                    // Down: every connect is closed before the upgrade.
                    drop(stream);
                    continue;
                }
                tokio::spawn(async move {
                    if let Some(socket) = greet_and_authenticate(stream).await {
                        answer_each_request(socket).await;
                    }
                });
            }
        });
        let pool = HowPool::default();
        let connection = pool.connection_with(
            &url,
            vec![],
            tokens(),
            Arc::new(OpenCap::new(10.0, 10.0)),
            BASE_BACKOFF,
        );
        let (events, mut received) = mpsc::unbounded_channel();
        let outage = Duration::from_secs(5 * 60);
        let started = Instant::now();
        let mut tries = 0usize;
        while started.elapsed() < outage {
            let asked = Instant::now();
            let failed = stepped(tokio::time::timeout(
                MAX_BACKOFF + OPEN_TIMEOUT,
                connection.ready(),
            ))
            .await
            .expect("an attempt during the outage must end");
            let error = failed.unwrap_err();
            assert!(
                error.starts_with("HTTP tunnel connection failed"),
                "{error}"
            );
            assert!(
                asked.elapsed() <= MAX_BACKOFF + Duration::from_secs(1),
                "{:?}",
                asked.elapsed()
            );
            tries += 1;
            assert_eq!(attempts.lock().unwrap().len(), tries, "one open per ask");
            // A request without an open socket is refused at once, not queued.
            let packet = serde_json::json!({"type": "rpc.http", "nonce": "native-0"}).to_string();
            let refused = connection
                .request(RequestId(0), packet, events.clone(), None)
                .await;
            assert_eq!(refused, Err(SendFailure::NotSent(SendRefusal::Tunnel)));
        }
        let opens = attempts.lock().unwrap().clone();
        for (failures, pair) in opens.windows(2).enumerate() {
            let floor = BASE_BACKOFF
                .saturating_mul(1 << failures.min(16))
                .min(MAX_BACKOFF)
                / 2;
            let gap = pair[1].duration_since(pair[0]);
            assert!(gap >= floor, "open {} after {gap:?}", failures + 1);
        }
        assert!((10..=30).contains(&opens.len()), "{} opens", opens.len());
        // Nobody asking: the route does not retry on its own.
        stepped(tokio::time::sleep(Duration::from_secs(120))).await;
        assert_eq!(attempts.lock().unwrap().len(), opens.len());

        up.store(true, Ordering::SeqCst);
        let back = Instant::now();
        let again = pool.connection(&url, vec![], tokens());
        assert!(
            again.commands.same_channel(&connection.commands),
            "the route was not restarted"
        );
        stepped(tokio::time::timeout(
            MAX_BACKOFF + OPEN_TIMEOUT,
            again.ready(),
        ))
        .await
        .expect("the first ask after the outage must end")
        .unwrap();
        assert!(
            back.elapsed() <= MAX_BACKOFF + Duration::from_secs(1),
            "{:?}",
            back.elapsed()
        );
        let packet = serde_json::json!({"type": "rpc.http", "nonce": "native-1"}).to_string();
        let answered = stepped(tokio::time::timeout(
            WRITE_TIMEOUT,
            again.request(RequestId(1), packet, events, None),
        ))
        .await
        .expect("the reopened socket answers");
        assert_eq!(answered, Ok(()));
        assert_eq!(http_body(&mut received, 1), "body native-1");
        assert_eq!(attempts.lock().unwrap().len(), opens.len() + 1);
    }

    /// A relay session as the real one runs it: it asks for a new token on `ask`, refuses
    /// requests unforwarded once `ended`, and a token it refuses ends the session.
    struct Relay {
        url: String,
        opened: Arc<AtomicUsize>,
        /// What it was sent after opening, in order: `auth <token>` and `http <nonce>`.
        seen: Arc<Mutex<Vec<String>>>,
        ask: Arc<tokio::sync::Notify>,
        ended: Arc<std::sync::atomic::AtomicBool>,
    }

    async fn say(socket: &mut ServerSocket, text: impl Into<String>) {
        let text = Message::text(text.into());
        let _ = tokio::time::timeout(WRITE_TIMEOUT, socket.send(text)).await;
    }

    async fn relay(refused: &'static [&'static str]) -> Relay {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let ask = Arc::new(tokio::sync::Notify::new());
        let ended = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (log, asks, over) = (seen.clone(), ask.clone(), ended.clone());
        let (url, opened) = tunnel(move |mut socket| {
            let (log, asks, over) = (log.clone(), asks.clone(), over.clone());
            async move {
                let mut signed_in = true;
                let mut held = Vec::new();
                loop {
                    let frame = tokio::select! {
                        () = asks.notified() => {
                            let ask = r#"{"type":"rpc.auth","error":"ExpiredSignature"}"#;
                            say(&mut socket, ask).await;
                            continue;
                        }
                        frame = socket.next() => frame,
                    };
                    let Some(Ok(Message::Text(text))) = frame else {
                        return;
                    };
                    let packet: serde_json::Value = serde_json::from_str(&text).unwrap();
                    if packet["type"] == "rpc.auth" {
                        let token = packet["token"].as_str().unwrap().to_owned();
                        signed_in = !refused.contains(&token.as_str());
                        log.lock().unwrap().push(format!("auth {token}"));
                        let reply = if signed_in {
                            over.store(false, Ordering::SeqCst);
                            r#"{"type":"rpc.auth","status":"success"}"#
                        } else {
                            r#"{"type":"rpc.auth","error":"InvalidSignature"}"#
                        };
                        say(&mut socket, reply).await;
                        for reply in held.drain(..) {
                            say(&mut socket, reply).await;
                        }
                        continue;
                    }
                    let nonce = packet["nonce"].as_str().unwrap().to_owned();
                    log.lock().unwrap().push(format!("http {nonce}"));
                    let reply = if signed_in && !over.load(Ordering::SeqCst) {
                        answer(&nonce, &format!("body {nonce}"))
                    } else {
                        let error = "Unauthorized: Please authenticate first";
                        serde_json::json!({"type": "rpc.http", "nonce": nonce,
                            "error": error, "data": {"error": error}})
                        .to_string()
                    };
                    // Slow: this one is answered only after the next sign-in.
                    if packet["hold"] == true {
                        held.push(reply);
                    } else {
                        say(&mut socket, reply).await;
                    }
                }
            }
        })
        .await;
        Relay {
            url,
            opened,
            seen,
            ask,
            ended,
        }
    }

    impl Relay {
        fn seen(&self) -> Vec<String> {
            self.seen.lock().unwrap().clone()
        }

        async fn until_seen(&self, entry: &str) {
            tokio::time::timeout(Duration::from_secs(3), async {
                while !self.seen().iter().any(|seen| seen == entry) {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .unwrap_or_else(|_| panic!("never saw {entry}: {:?}", self.seen()));
        }
    }

    /// An account's token as the server keeps it: replaced in place, an error once it ended.
    #[derive(Clone)]
    struct Current(Arc<Mutex<Result<String, String>>>);

    impl Current {
        fn new(token: &str) -> Self {
            Self(Arc::new(Mutex::new(Ok(token.to_owned()))))
        }

        fn set(&self, token: Result<&str, &str>) {
            *self.0.lock().unwrap() = token.map(str::to_owned).map_err(str::to_owned);
        }

        fn provider(&self) -> ProxyTokenProvider {
            let current = self.0.clone();
            Arc::new(move || {
                let token = current.lock().unwrap().clone();
                Box::pin(async move { token })
            })
        }
    }

    fn connect(pool: &HowPool, relay: &Relay, current: &Current) -> HowConnection {
        pool.connection_with(
            &relay.url,
            vec![],
            current.provider(),
            Arc::new(OpenCap::new(10.0, 10.0)),
            BASE_BACKOFF,
        )
    }

    /// One request as the transport makes it: ready first, then sent once.
    async fn ask_venue(connection: &HowConnection, id: u64, hold: bool) -> Result<(), SendFailure> {
        let (events, _received) = mpsc::unbounded_channel();
        tokio::time::timeout(Duration::from_secs(5), connection.ready())
            .await
            .expect("the route becomes ready")
            .unwrap();
        let packet = serde_json::json!({"type": "rpc.http",
            "nonce": format!("native-{id}"), "hold": hold})
        .to_string();
        tokio::time::timeout(
            Duration::from_secs(5),
            connection.request(RequestId(id), packet, events, None),
        )
        .await
        .expect("the request ends")
    }

    #[tokio::test]
    async fn a_token_about_to_end_is_replaced_on_the_same_socket() {
        let relay = relay(&[]).await;
        let current = Current::new("old");
        let pool = HowPool::default();
        let connection = connect(&pool, &relay, &current);
        assert_eq!(ask_venue(&connection, 1, false).await, Ok(()));
        current.set(Ok("new"));
        relay.ask.notify_one();
        relay.until_seen("auth new").await;
        assert_eq!(ask_venue(&connection, 2, false).await, Ok(()));
        assert_eq!(relay.seen(), ["http native-1", "auth new", "http native-2"]);
        assert_eq!(relay.opened.load(Ordering::SeqCst), 1, "the same socket");
    }

    #[tokio::test]
    async fn the_old_token_serves_until_a_newer_one_arrives() {
        let relay = relay(&[]).await;
        let current = Current::new("old");
        let pool = HowPool::default();
        let connection = connect(&pool, &relay, &current);
        connection.ready().await.unwrap();
        relay.ask.notify_one();
        tokio::time::sleep(RENEWAL_POLL * 2).await;
        assert_eq!(ask_venue(&connection, 1, false).await, Ok(()));
        assert_eq!(
            relay.seen(),
            ["http native-1"],
            "the old token is not re-sent"
        );

        // It ends first: one request is refused unforwarded, then the rest wait.
        relay.ended.store(true, Ordering::SeqCst);
        current.set(Err("expired"));
        assert_eq!(
            ask_venue(&connection, 2, false).await,
            Err(SendFailure::NotSent(SendRefusal::TunnelSignIn))
        );
        let waiting = tokio::spawn({
            let connection = connection.clone();
            async move { ask_venue(&connection, 3, false).await }
        });
        tokio::time::sleep(RENEWAL_POLL * 2).await;
        assert!(!waiting.is_finished());
        current.set(Ok("new"));
        assert_eq!(waiting.await.unwrap(), Ok(()));
        assert_eq!(
            relay.seen(),
            [
                "http native-1",
                "http native-2",
                "auth new",
                "http native-3"
            ],
            "each request once"
        );
        assert_eq!(relay.opened.load(Ordering::SeqCst), 1, "the same socket");
    }

    #[tokio::test]
    async fn a_refused_new_token_leaves_the_old_one_serving_and_the_next_is_tried() {
        let relay = relay(&["bad"]).await;
        let current = Current::new("old");
        let pool = HowPool::default();
        let connection = connect(&pool, &relay, &current);
        connection.ready().await.unwrap();
        current.set(Ok("bad"));
        relay.ask.notify_one();
        relay.until_seen("auth old").await;
        assert_eq!(ask_venue(&connection, 1, false).await, Ok(()));
        tokio::time::sleep(RENEWAL_POLL * 2).await;
        current.set(Ok("good"));
        relay.until_seen("auth good").await;
        assert_eq!(ask_venue(&connection, 2, false).await, Ok(()));
        assert_eq!(
            relay.seen(),
            [
                "auth bad",
                "auth old",
                "http native-1",
                "auth good",
                "http native-2"
            ],
            "a refused token is tried once"
        );
        assert_eq!(relay.opened.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn a_request_in_flight_keeps_its_answer_across_a_renewal() {
        let relay = relay(&[]).await;
        let current = Current::new("old");
        let pool = HowPool::default();
        let connection = connect(&pool, &relay, &current);
        let in_flight = tokio::spawn({
            let connection = connection.clone();
            async move { ask_venue(&connection, 1, true).await }
        });
        relay.until_seen("http native-1").await;
        current.set(Ok("new"));
        relay.ask.notify_one();
        assert_eq!(in_flight.await.unwrap(), Ok(()));
        assert_eq!(relay.seen(), ["http native-1", "auth new"], "sent once");
    }

    /// The old session's refusal can come in after the new sign-in; it says nothing about it.
    #[tokio::test]
    async fn a_late_refusal_of_the_old_session_does_not_end_the_new_one() {
        let relay = relay(&[]).await;
        let current = Current::new("old");
        let pool = HowPool::default();
        let connection = connect(&pool, &relay, &current);
        connection.ready().await.unwrap();
        relay.ended.store(true, Ordering::SeqCst);
        let refused = tokio::spawn({
            let connection = connection.clone();
            async move { ask_venue(&connection, 1, true).await }
        });
        relay.until_seen("http native-1").await;
        current.set(Ok("new"));
        relay.ask.notify_one();
        assert_eq!(
            refused.await.unwrap(),
            Err(SendFailure::NotSent(SendRefusal::TunnelSignIn))
        );
        assert_eq!(ask_venue(&connection, 2, false).await, Ok(()));
        assert_eq!(relay.seen(), ["http native-1", "auth new", "http native-2"]);
    }

    #[tokio::test]
    async fn accounts_on_one_relay_each_renew_with_their_own_token() {
        let relay = relay(&[]).await;
        let (first, second) = (Current::new("first-1"), Current::new("second-1"));
        let (one, two) = (HowPool::default(), HowPool::default());
        let (a, b) = (
            connect(&one, &relay, &first),
            connect(&two, &relay, &second),
        );
        assert_eq!(ask_venue(&a, 1, false).await, Ok(()));
        assert_eq!(ask_venue(&b, 2, false).await, Ok(()));
        assert_eq!(relay.opened.load(Ordering::SeqCst), 2, "a socket each");
        // Both sockets have served a request, so both are listening for this.
        tokio::time::sleep(Duration::from_millis(50)).await;
        relay.ask.notify_waiters();
        first.set(Ok("first-2"));
        relay.until_seen("auth first-2").await;
        tokio::time::sleep(RENEWAL_POLL * 2).await;
        assert_eq!(
            relay.seen()[2..],
            ["auth first-2"],
            "the second waits for its own"
        );
        second.set(Ok("second-2"));
        relay.until_seen("auth second-2").await;
        assert_eq!(ask_venue(&a, 3, false).await, Ok(()));
        assert_eq!(ask_venue(&b, 4, false).await, Ok(()));
    }

    #[tokio::test]
    async fn a_dropped_account_stops_looking_for_a_token() {
        let relay = relay(&[]).await;
        let current = Current::new("old");
        let pool = HowPool::default();
        let connection = connect(&pool, &relay, &current);
        connection.ready().await.unwrap();
        relay.ask.notify_one();
        tokio::time::sleep(RENEWAL_POLL).await;
        drop((connection, pool));
        current.set(Ok("new"));
        tokio::time::sleep(RENEWAL_POLL * 3).await;
        assert!(relay.seen().is_empty(), "{:?}", relay.seen());
    }

    #[test]
    fn the_open_cap_spends_its_burst_then_paces_opens() {
        let cap = OpenCap::new(2.0, 4.0);
        let start = Instant::now();
        assert_eq!(cap.take(start), Duration::ZERO);
        assert_eq!(cap.take(start), Duration::ZERO);
        assert_eq!(cap.take(start), Duration::from_millis(250));
        assert_eq!(cap.take(start + Duration::from_millis(250)), Duration::ZERO);
    }

    #[test]
    fn backoff_doubles_to_its_ceiling_with_jitter() {
        for failures in 1..20 {
            let wait = backoff(BASE_BACKOFF, failures);
            let full = BASE_BACKOFF
                .saturating_mul(1 << (failures - 1).min(16))
                .min(MAX_BACKOFF);
            assert!(wait >= full / 2 && wait <= full, "{failures}: {wait:?}");
        }
    }
}
