//! Where a host's sockets and requests go: the network, or a recording.
use crate::routing::{ProxyTokenProvider, RoutingPlan, RoutingState, authenticate_relay};
use crate::{Events, HostEvent};
use safe_cex_engine::{HttpRequest, SocketId};
#[cfg(feature = "nonce-drain")]
use std::future::Future;
use std::io::Read;
#[cfg(feature = "nonce-drain")]
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::{
    Message,
    client::IntoClientRequest,
    handshake::client::Request,
    http::{HeaderName, HeaderValue},
};

mod egress_bans;
mod http;
mod websocket;
pub(crate) use http::SendFailure;
pub use http::{BoundHttp, HttpPrepareError, HttpPrepareFuture, PreparedHttp, SendRefusal};

/// Run admission unlocked, then revalidate the socket and commit around start_send.
/// Refused handoffs stay NotSent; accepted frames never enter an async staging queue.
/// Uncertain send/flush failures report HttpFailed after release commit.
pub trait WebSocketWriter: Send + Sync {
    fn try_write(
        &self,
        request: safe_cex_engine::RequestId,
        claim: &mut dyn FnMut(&mut dyn safe_cex_engine::WebSocketHandoff),
    ) -> Result<(), WebSocketWriteError>;

    /// Revoke this connection's typed handoff when its host closes it.
    fn retire(&self);
}

#[derive(Debug)]
pub enum WebSocketWriteError {
    NotReady,
    BudgetRefused,
    Send(String),
}

/// Control traffic retains its existing queue. Mutation-capable transports
/// additionally supply a connection-owned physical writer; the default is None.
pub struct SocketConnection {
    pub outgoing: mpsc::UnboundedSender<String>,
    pub writer: Option<Arc<dyn WebSocketWriter>>,
}

#[cfg(feature = "nonce-drain")]
pub struct Drained {
    _sealed: (),
}
#[cfg(feature = "nonce-drain")]
impl std::fmt::Debug for Drained {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Drained")
    }
}
#[cfg(feature = "nonce-drain")]
pub type DrainFuture = Pin<Box<dyn Future<Output = Drained> + Send>>;

pub trait Transport {
    /// Seal new work and join owned resources. Unsupported transports cannot
    /// produce retirement evidence; ordinary transport use remains available.
    #[cfg(feature = "nonce-drain")]
    fn drain(&self) -> Option<DrainFuture> {
        None
    }
    /// Managed requests require explicit route preparation. The default fails
    /// closed; a custom transport must implement the same final-handoff seam.
    fn prepare_http(
        &self,
        _request: HttpRequest,
        _intent: safe_cex_engine::request_context::RoutingIntent,
    ) -> HttpPrepareFuture {
        Box::pin(async { Err(HttpPrepareError::Unsupported) })
    }
    fn prepare_http_classified(
        &self,
        request: HttpRequest,
        intent: safe_cex_engine::request_context::RoutingIntent,
        _class: safe_cex_engine::request_budget::RequestClass,
    ) -> HttpPrepareFuture {
        self.prepare_http(request, intent)
    }
    /// Account startup uses its own host allowance; custom transports retain their policy.
    fn prepare_http_account(
        &self,
        request: HttpRequest,
        intent: safe_cex_engine::request_context::RoutingIntent,
        class: safe_cex_engine::request_budget::RequestClass,
        _startup: bool,
        _write_owned: bool,
    ) -> HttpPrepareFuture {
        self.prepare_http_classified(request, intent, class)
    }
    /// Open a socket; report it on `events` and return where to send text.
    /// Dropping the returned sender closes the socket.
    fn connect(
        &self,
        socket: SocketId,
        url: String,
        events: Events,
    ) -> mpsc::UnboundedSender<String>;
    /// Unsupported transports report a close instead of dropping authentication.
    fn connect_with_headers(
        &self,
        socket: SocketId,
        _url: String,
        _headers: Vec<(&'static str, String)>,
        events: Events,
    ) -> mpsc::UnboundedSender<String> {
        let _ = events.send(HostEvent::WsClosed(socket, 1006));
        mpsc::unbounded_channel().0
    }
    /// Explicit channel roles let sockets sharing an upstream URL route independently.
    fn connect_channel(
        &self,
        socket: SocketId,
        url: String,
        headers: Vec<(&'static str, String)>,
        _channel: Option<safe_cex_engine::SocketChannel>,
        events: Events,
    ) -> mpsc::UnboundedSender<String> {
        if headers.is_empty() {
            self.connect(socket, url, events)
        } else {
            self.connect_with_headers(socket, url, headers, events)
        }
    }
    /// Feed identity and host recovery hints stay outside venue routing policy.
    fn connect_context(
        &self,
        socket: SocketId,
        url: String,
        headers: Vec<(&'static str, String)>,
        channel: Option<safe_cex_engine::SocketChannel>,
        _context: Option<safe_cex_engine::SocketContext>,
        events: Events,
    ) -> mpsc::UnboundedSender<String> {
        self.connect_channel(socket, url, headers, channel, events)
    }
    /// Binary protocols require explicit transport support.
    #[allow(clippy::too_many_arguments)]
    fn connect_encoding(
        &self,
        binary: bool,
        socket: SocketId,
        url: String,
        headers: Vec<(&'static str, String)>,
        channel: Option<safe_cex_engine::SocketChannel>,
        context: Option<safe_cex_engine::SocketContext>,
        events: Events,
    ) -> mpsc::UnboundedSender<String> {
        if binary {
            let _ = events.send(HostEvent::WsClosed(socket, 1003));
            mpsc::unbounded_channel().0
        } else {
            self.connect_context(socket, url, headers, channel, context, events)
        }
    }
    /// Opt in only when this connection enforces WebSocketWriter's final claim.
    #[allow(clippy::too_many_arguments)]
    fn connect_socket(
        &self,
        binary: bool,
        socket: SocketId,
        url: String,
        headers: Vec<(&'static str, String)>,
        channel: Option<safe_cex_engine::SocketChannel>,
        context: Option<safe_cex_engine::SocketContext>,
        events: Events,
    ) -> SocketConnection {
        SocketConnection {
            outgoing: self.connect_encoding(binary, socket, url, headers, channel, context, events),
            writer: None,
        }
    }
    /// Run a request, reporting its start, body chunks and end on `events`.
    /// Bound its lifetime and report `HttpFailed` on timeout, including the body.
    fn request(&self, request: HttpRequest, events: Events);
    /// Native command ancestry classifies legacy reads independently of HTTP method.
    /// Check `fence` at the last controllable send; a refusal is `HttpNotSent`.
    fn request_account(
        &self,
        request: HttpRequest,
        deadline_ms: Option<f64>,
        _class: safe_cex_engine::request_budget::RequestClass,
        _startup: bool,
        fence: Option<crate::CommandFence>,
        events: Events,
    ) {
        if let Some(Err(message)) = fence.map(|check| check()) {
            let refusal = SendRefusal::Authority(message);
            let _ = events.send(HostEvent::HttpNotSent(request.id, refusal));
            return;
        }
        match deadline_ms {
            Some(deadline) => self.request_bounded(request, deadline, events),
            None => self.request(request, events),
        }
    }
    /// Opt in only when preparation and the final send enforce the absolute deadline.
    fn request_bounded(&self, request: HttpRequest, _deadline_ms: f64, events: Events) {
        let _ = events.send(HostEvent::HttpFailed(
            request.id,
            "Bounded HTTP is unsupported".into(),
        ));
    }
}

/// Real sockets (tungstenite over rustls) and HTTP (reqwest), body streamed.
#[derive(Clone)]
pub struct NetworkTransport {
    http: reqwest::Client,
    routing: Option<Arc<RoutingState>>,
    io_guard: Option<IoGuard>,
    request_budget: Option<RequestBudget>,
    venue: Option<Arc<str>>,
    report_user: Option<crate::report::ReportUser>,
    /// Where this account's private sockets leave from, and the account they count for.
    stream_addresses: Option<(Arc<crate::stream_addresses::StreamAddresses>, Arc<str>)>,
    bans: &'static egress_bans::Table,
}

/// Host policy only: no wait, route selection, credential or replay authority.
pub type RequestBudget =
    Arc<dyn Fn(safe_cex_engine::request_budget::RequestClass, bool) -> bool + Send + Sync>;
pub const REQUEST_BUDGET_MESSAGE: &str =
    "Your requests to this venue have reached their allowance. Try again shortly.";

pub(crate) type IoGuard = Arc<dyn Fn() -> bool + Send + Sync>;
fn io_allowed(guard: &Option<IoGuard>) -> bool {
    guard.as_ref().is_none_or(|allowed| allowed())
}

impl NetworkTransport {
    pub fn new() -> Self {
        let _ = rustls::crypto::ring::default_provider().install_default();
        Self {
            http: reqwest::Client::builder()
                .timeout(Duration::from_secs(20))
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .expect("an HTTP client with the default configuration"),
            routing: None,
            io_guard: None,
            request_budget: None,
            venue: None,
            report_user: None,
            stream_addresses: None,
            bans: egress_bans::Table::process(),
        }
    }

    /// A test's own ban table, in place of the process's.
    #[cfg(test)]
    pub(crate) fn with_bans(mut self, bans: &'static egress_bans::Table) -> Self {
        self.bans = bans;
        self
    }

    /// Attributes this transport's failure reports to `venue`.
    pub fn with_venue(mut self, venue: &str) -> Self {
        self.venue = Some(venue.into());
        self
    }

    /// Captures the verified account owner for failures, never outgoing IO or logs.
    pub fn with_report_user(mut self, user: crate::report::ReportUser) -> Self {
        self.report_user = Some(user);
        self
    }

    pub fn with_request_budget(mut self, budget: RequestBudget) -> Self {
        self.request_budget = Some(budget);
        self
    }

    pub fn admit_request(
        &self,
        class: safe_cex_engine::request_budget::RequestClass,
        startup: bool,
    ) -> bool {
        self.request_budget
            .as_ref()
            .is_none_or(|budget| budget(class, startup))
    }

    /// Private sockets leave from `account`'s address among `addresses`.
    pub fn with_stream_addresses(
        mut self,
        addresses: Arc<crate::stream_addresses::StreamAddresses>,
        account: &str,
    ) -> Self {
        self.stream_addresses = Some((addresses, account.into()));
        self
    }

    /// A host-owned, generation-bound authority checked at each final IO handoff.
    pub fn with_io_guard(mut self, guard: Arc<dyn Fn() -> bool + Send + Sync>) -> Self {
        self.io_guard = Some(guard);
        self
    }

    /// Apply the account plan resolved once by TypeScript, outside the engine.
    pub fn with_routing(plan: RoutingPlan, tokens: ProxyTokenProvider) -> Self {
        Self {
            routing: Some(Arc::new(RoutingState::new(plan, tokens))),
            ..Self::new()
        }
    }
}

impl Default for NetworkTransport {
    fn default() -> Self {
        Self::new()
    }
}

/// How long one resolved address may take to accept TCP before the next is tried.
/// The OS default (about two minutes on Linux) would stall failover behind a dead host.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(4);

pub(crate) async fn open_socket(
    url: &str,
    headers: Vec<(String, String)>,
) -> Result<crate::routing::Socket, String> {
    open_socket_via(url, headers, None).await
}

/// `via` is dialled in place of the URL's host, which TLS still has to prove.
async fn open_socket_via(
    url: &str,
    headers: Vec<(String, String)>,
    via: Option<std::net::SocketAddr>,
) -> Result<crate::routing::Socket, String> {
    let mut request = url
        .into_client_request()
        .map_err(|error| error.to_string())?;
    for (name, value) in headers {
        request.headers_mut().insert(
            HeaderName::from_bytes(name.as_bytes()).map_err(|error| error.to_string())?,
            HeaderValue::from_str(&value).map_err(|error| error.to_string())?,
        );
    }
    if let Some(via) = via {
        return open_socket_at(request, &[via], CONNECT_TIMEOUT).await;
    }
    let (host, port) = socket_authority(&request)?;
    let addresses: Vec<std::net::SocketAddr> = tokio::net::lookup_host((host.as_str(), port))
        .await
        .map_err(|error| tokio_tungstenite::tungstenite::Error::Io(error).to_string())?
        .collect();
    open_socket_at(request, &addresses, CONNECT_TIMEOUT).await
}

/// The host and port `connect_async` would dial: the URL's, or the scheme's default.
fn socket_authority(request: &Request) -> Result<(String, u16), String> {
    let uri = request.uri();
    let host = uri
        .host()
        .map(|host| {
            host.trim_start_matches('[')
                .trim_end_matches(']')
                .to_owned()
        })
        .ok_or("URL error: No host name in the URL")?;
    let port = uri
        .port_u16()
        .or(match uri.scheme_str() {
            Some("wss") => Some(443),
            Some("ws") => Some(80),
            _ => None,
        })
        .ok_or("URL error: URL scheme not supported")?;
    Ok((host, port))
}

/// Connects to the first address that answers, then runs TLS and the upgrade over it;
/// SNI and `Host` still name the URL's host, so stock-root verification holds.
async fn open_socket_at(
    request: Request,
    addresses: &[std::net::SocketAddr],
    timeout: Duration,
) -> Result<crate::routing::Socket, String> {
    let (stream, index) = connect_first(addresses, timeout).await?;
    if index > 0 {
        eprintln!(
            "venue socket for {} connected to {} (address {} of {})",
            request.uri().host().unwrap_or_default(),
            addresses[index],
            index + 1,
            addresses.len()
        );
    }
    tokio_tungstenite::client_async_tls_with_config(request, stream, None, None)
        .await
        .map(|(socket, _)| socket)
        .map_err(|error| error.to_string())
}

/// Each address in turn, each bounded by `timeout`; the error is the last address's.
async fn connect_first(
    addresses: &[std::net::SocketAddr],
    timeout: Duration,
) -> Result<(tokio::net::TcpStream, usize), String> {
    let mut last = std::io::Error::new(std::io::ErrorKind::NotFound, "no address resolved");
    for (index, address) in addresses.iter().enumerate() {
        match tokio::time::timeout(timeout, tokio::net::TcpStream::connect(address)).await {
            Ok(Ok(stream)) => return Ok((stream, index)),
            Ok(Err(error)) => last = error,
            Err(_) => {
                last = std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    format!("connect to {address} timed out after {timeout:?}"),
                )
            }
        }
    }
    Err(tokio_tungstenite::tungstenite::Error::Io(last).to_string())
}

/// How often one host's failed opens are logged; the line counts those in between.
const OPEN_FAILURE_LOG_EVERY: Duration = Duration::from_secs(60);

/// Failed venue socket opens, far-side closes and failed requests by host, so a refusal loop logs once a minute, not per retry.
#[derive(Default)]
struct OpenFailures {
    /// When each host last logged, and its failures since.
    by_host: std::collections::HashMap<String, (Option<std::time::Instant>, u32)>,
}

impl OpenFailures {
    /// The log line for a failed open of `url`, when one is due. The host only: a
    /// relay URL's query names its upstream and may carry a token.
    fn note(&mut self, url: &str, error: &str, now: std::time::Instant) -> Option<String> {
        self.line(
            format!("venue socket open failed: {}", host_of(url)),
            error,
            now,
        )
    }

    /// The log line for an open venue socket that closed without the engine asking.
    fn note_close(
        &mut self,
        url: &str,
        code: u16,
        reason: &str,
        open_for: Duration,
        now: std::time::Instant,
    ) -> Option<String> {
        let detail = format!("{code} {reason}, open {}s", open_for.as_secs());
        self.line(
            format!("venue socket closed: {}", host_of(url)),
            &detail,
            now,
        )
    }

    /// The log line for a venue request that failed in transport, by its route.
    fn note_request(
        &mut self,
        route: &str,
        error: &str,
        elapsed: Duration,
        now: std::time::Instant,
    ) -> Option<String> {
        let error = format!("{error} after {:.1}s", elapsed.as_secs_f64());
        self.line(format!("venue request failed: {route}"), &error, now)
    }

    fn line(&mut self, what: String, error: &str, now: std::time::Instant) -> Option<String> {
        let entry = self.by_host.entry(what.clone()).or_insert((None, 0));
        entry.1 += 1;
        if entry
            .0
            .is_some_and(|logged| now.duration_since(logged) < OPEN_FAILURE_LOG_EVERY)
        {
            return None;
        }
        let failures = std::mem::take(&mut entry.1);
        entry.0 = Some(now);
        Some(
            serde_json::json!({
                "level": "warn",
                "source": "safe-cex-native",
                "msg": safe_cex_engine::diagnostic::scrub(&format!("{what}: {error} ({failures} failures since the last line)")),
            })
            .to_string(),
        )
    }
}

static FAILURES: std::sync::Mutex<Option<OpenFailures>> = std::sync::Mutex::new(None);

/// Whether a line was due (and written).
fn log_failure(note: impl FnOnce(&mut OpenFailures) -> Option<String>) -> bool {
    let line = note(
        FAILURES
            .lock()
            .unwrap()
            .get_or_insert_with(OpenFailures::default),
    );
    if let Some(line) = &line {
        eprintln!("{line}");
    }
    line.is_some()
}

/// A transport failure the journal just logged, for the host's error sink.
struct Failure<'a> {
    kind: crate::report::ErrorKind,
    target: &'a str,
    route: Option<&'static str>,
    endpoint_class: Option<&'static str>,
    cause: &'static str,
}

fn report_failure(
    failure: Failure<'_>,
    venue: Option<&str>,
    user: Option<&crate::report::ReportUser>,
) {
    crate::report::report(&crate::report::ErrorReport {
        kind: failure.kind,
        user,
        label: None,
        target: Some(failure.target),
        error_kind: None,
        venue_code: None,
        venue,
        startup_unloaded: None,
        startup_refused: None,
        route: failure.route,
        endpoint_class: failure.endpoint_class,
        cause: Some(failure.cause),
    });
}

/// A failed request's cause as a closed class, from the transport's own
/// error wording. Order matters: a tunnel's upstream error quotes reqwest's.
pub(crate) fn request_cause(error: &str) -> &'static str {
    [
        ("Tealstreet proxy refused", "proxy_auth"),
        ("account IO authority expired", "io_expired"),
        ("tunnel request failed", "tunnel_upstream"),
        ("HTTP tunnel handoff failed", "tunnel_handoff"),
        ("HTTP tunnel sign-in ended", "tunnel_sign_in"),
        ("HTTP tunnel connection failed", "tunnel_open"),
        ("tunnel closed", "tunnel_closed"),
        ("timed out", "timeout"),
        ("error sending request", "send_failed"),
        ("body", "body_read"),
    ]
    .into_iter()
    .find_map(|(needle, cause)| error.contains(needle).then_some(cause))
    .unwrap_or("other")
}

/// A failed socket open's cause as a closed class.
pub(crate) fn open_cause(error: &str) -> &'static str {
    if let Some(status) = error.split("HTTP error: ").nth(1) {
        return match status.as_bytes().first() {
            Some(b'5') => "http_5xx",
            Some(b'4') => "http_4xx",
            _ => "http_other",
        };
    }
    [
        ("relay refused", "relay_refused"),
        ("timed out", "timeout"),
        ("IO error", "io"),
    ]
    .into_iter()
    .find_map(|(needle, cause)| error.contains(needle).then_some(cause))
    .unwrap_or("other")
}

/// A URL's host alone: a relay URL's query names its upstream and may carry a token.
pub(crate) fn host_of(url: &str) -> String {
    url.parse::<tokio_tungstenite::tungstenite::http::Uri>()
        .ok()
        .and_then(|uri| uri.host().map(str::to_owned))
        .unwrap_or_else(|| "unparsable url".to_owned())
}

pub(crate) fn log_open_failure(
    url: &str,
    error: &str,
    venue: Option<&str>,
    user: Option<&crate::report::ReportUser>,
) {
    if log_failure(|failures| failures.note(url, error, std::time::Instant::now())) {
        report_failure(
            Failure {
                kind: crate::report::ErrorKind::SocketOpenFailed,
                target: &host_of(url),
                route: None,
                endpoint_class: None,
                cause: open_cause(error),
            },
            venue,
            user,
        );
    }
}

/// A venue request that failed in transport (a timeout, a refused connection),
/// by route label, route mode (`direct`, `proxy`, `tunnel`) and request class.
pub(crate) fn log_request_failure(
    route: &str,
    mode: &'static str,
    endpoint_class: &'static str,
    error: &str,
    elapsed: Duration,
    venue: Option<&str>,
    user: Option<&crate::report::ReportUser>,
) {
    if log_failure(|failures| {
        failures.note_request(route, error, elapsed, std::time::Instant::now())
    }) {
        report_failure(
            Failure {
                kind: crate::report::ErrorKind::RequestFailed,
                target: route,
                route: Some(mode),
                endpoint_class: Some(endpoint_class),
                cause: request_cause(error),
            },
            venue,
            user,
        );
    }
}

const MAX_DECOMPRESSED_BYTES: usize = 16 * 1024 * 1024;

fn decode_message(bytes: &[u8]) -> std::io::Result<String> {
    let mut decoded = Vec::new();
    let mut reader: Box<dyn Read + '_> = if bytes.starts_with(&[0x1f, 0x8b]) {
        Box::new(flate2::read::GzDecoder::new(bytes))
    } else if bytes.first() == Some(&0x78) {
        Box::new(flate2::read::ZlibDecoder::new(bytes))
    } else {
        Box::new(bytes)
    };
    reader
        .by_ref()
        .take((MAX_DECOMPRESSED_BYTES + 1) as u64)
        .read_to_end(&mut decoded)?;
    if decoded.len() > MAX_DECOMPRESSED_BYTES {
        return Err(std::io::Error::other("WebSocket message exceeds limit"));
    }
    String::from_utf8(decoded).map_err(std::io::Error::other)
}

impl Transport for NetworkTransport {
    fn prepare_http_account(
        &self,
        request: HttpRequest,
        intent: safe_cex_engine::request_context::RoutingIntent,
        class: safe_cex_engine::request_budget::RequestClass,
        startup: bool,
        write_owned: bool,
    ) -> HttpPrepareFuture {
        http::prepare_account(
            self,
            request,
            Some(intent),
            Some(class),
            None,
            startup,
            write_owned,
        )
    }

    fn connect(
        &self,
        socket: SocketId,
        url: String,
        events: Events,
    ) -> mpsc::UnboundedSender<String> {
        self.connect_with_headers(socket, url, vec![], events)
    }

    fn connect_with_headers(
        &self,
        socket: SocketId,
        url: String,
        headers: Vec<(&'static str, String)>,
        events: Events,
    ) -> mpsc::UnboundedSender<String> {
        self.connect_channel(socket, url, headers, None, events)
    }

    fn connect_channel(
        &self,
        socket: SocketId,
        url: String,
        headers: Vec<(&'static str, String)>,
        channel: Option<safe_cex_engine::SocketChannel>,
        events: Events,
    ) -> mpsc::UnboundedSender<String> {
        self.connect_context(socket, url, headers, channel, None, events)
    }

    fn connect_context(
        &self,
        socket: SocketId,
        url: String,
        headers: Vec<(&'static str, String)>,
        channel: Option<safe_cex_engine::SocketChannel>,
        context: Option<safe_cex_engine::SocketContext>,
        events: Events,
    ) -> mpsc::UnboundedSender<String> {
        self.connect_encoding(false, socket, url, headers, channel, context, events)
    }

    fn connect_encoding(
        &self,
        binary: bool,
        socket: SocketId,
        url: String,
        headers: Vec<(&'static str, String)>,
        channel: Option<safe_cex_engine::SocketChannel>,
        context: Option<safe_cex_engine::SocketContext>,
        events: Events,
    ) -> mpsc::UnboundedSender<String> {
        self.connect_socket(binary, socket, url, headers, channel, context, events)
            .outgoing
    }

    fn connect_socket(
        &self,
        binary: bool,
        socket: SocketId,
        url: String,
        headers: Vec<(&'static str, String)>,
        channel: Option<safe_cex_engine::SocketChannel>,
        context: Option<safe_cex_engine::SocketContext>,
        events: Events,
    ) -> SocketConnection {
        if !self.admit_request(safe_cex_engine::request_budget::RequestClass::Read, true) {
            let _ = events.send(HostEvent::WsClosed(socket, 1013));
            return SocketConnection {
                outgoing: mpsc::unbounded_channel().0,
                writer: None,
            };
        }
        let (outgoing, mut pending) = mpsc::unbounded_channel::<String>();
        let routing = self.routing.clone();
        let guard = self.io_guard.clone();
        let venue = self.venue.clone();
        let report_user = self.report_user.clone();
        let stream_addresses = (self.stream_addresses.clone())
            .filter(|_| matches!(channel, Some(safe_cex_engine::SocketChannel::Private)));
        let headers = headers
            .into_iter()
            .map(|(name, value)| (name.to_owned(), value))
            .collect();
        let (selected, direct_headers) = if let Some(state) = &routing {
            (
                Some(state.socket(&url, headers, channel, context)),
                Vec::new(),
            )
        } else {
            (None, headers)
        };
        let writer = websocket::NetworkWriter::new(socket, events.clone(), guard.clone());
        let writer = writer.with_request_budget(self.request_budget.clone());
        let driver_writer = writer.clone();
        tokio::spawn(async move {
            let writer = driver_writer;
            let _driver = writer.driver();
            let canceled = events.clone();
            let operation = async move {
                if !io_allowed(&guard) {
                    let _ = events.send(HostEvent::WsClosed(socket, 4100));
                    return;
                }
                // Enqueued as ordinary ingress after connect returned; no open or close follows.
                if selected.as_ref().is_some_and(|selected| selected.exhausted) {
                    let _ = events.send(HostEvent::WsRouteExhausted(socket));
                    return;
                }
                let (target, headers, relay, key) = match selected {
                    Some(selected) => (
                        selected.url,
                        selected.headers,
                        selected.relay,
                        Some(selected.key),
                    ),
                    None => (url, direct_headers, None, None),
                };
                // Held until this socket ends.
                let lease = match &stream_addresses {
                    Some((addresses, account)) => {
                        match addresses.take(account, std::time::Instant::now()) {
                            Some(lease) => Some(lease),
                            None => {
                                let code = safe_cex_engine::socket::ADDRESSES_FULL;
                                let _ = events.send(HostEvent::WsClosed(socket, code));
                                return;
                            }
                        }
                    }
                    None => None,
                };
                let via = lease.as_ref().and_then(|lease| lease.proxy());
                // An HTTP answer came from the venue, so the way to it is fine.
                let unreachable = |error: &str| {
                    if let Some(lease) = lease.as_ref().filter(|_| !error.starts_with("HTTP error"))
                    {
                        lease.unreachable(std::time::Instant::now());
                    }
                };
                let opening = async {
                    let mut ws = open_socket_via(&target, headers, via).await?;
                    if let Some(upstream) = relay {
                        let state = routing.as_ref().ok_or("relay requires routing")?;
                        authenticate_relay(&mut ws, &state.tokens, &upstream).await?;
                    }
                    Ok::<_, String>(ws)
                };
                let opening = tokio::time::timeout(Duration::from_secs(15), opening);
                tokio::pin!(opening);
                let mut queued = Vec::new();
                let mut ws = loop {
                    tokio::select! {
                        biased;
                        message = pending.recv() => match message {
                            Some(message) => queued.push(message),
                            None => return,
                        },
                        result = &mut opening => match result {
                            Ok(Ok(ws)) => break ws,
                            Ok(Err(error)) => { unreachable(&error); log_open_failure(&target, &error, venue.as_deref(), report_user.as_ref()); let _ = events.send(HostEvent::WsClosed(socket, 1006)); return; }
                            Err(_) => { unreachable("timed out"); log_open_failure(&target, "timed out after 15s", venue.as_deref(), report_user.as_ref()); let _ = events.send(HostEvent::WsClosed(socket, 1006)); return; }
                        },
                    }
                };
                if pending.is_closed() {
                    if !io_allowed(&guard) {
                        return;
                    }
                    let _ = tokio::time::timeout(Duration::from_secs(5), ws.close(None)).await;
                    return;
                }
                writer.opened(ws);
                for message in queued {
                    if !io_allowed(&guard) {
                        let _ = events.send(HostEvent::WsClosed(socket, 4100));
                        return;
                    }
                    if !matches!(
                        tokio::time::timeout(Duration::from_secs(5), writer.send(message)).await,
                        Ok(Ok(()))
                    ) {
                        let _ = events.send(HostEvent::WsClosed(socket, 1006));
                        return;
                    }
                }
                writer.enable_writes();
                let _ = events.send(HostEvent::WsOpened(socket));
                let opened_at = std::time::Instant::now();
                let (code, reason) = loop {
                    tokio::select! {
                        message = writer.next() => match message {
                            Ok(Some(Message::Text(text))) => {
                                if let (Some(state), Some(key)) = (&routing, &key) { state.message(key, &text); }
                                if let Some(lease) = lease.as_ref().filter(|_| crate::stream_addresses::is_refusal(&text))
                                    && lease.refused(std::time::Instant::now())
                                {
                                    break (1006, "this address is full; trying another".to_owned());
                                }
                                let _ = events.send(HostEvent::WsMessage(socket, text.to_string()));
                            }
                            Ok(Some(Message::Binary(bytes))) if binary => {
                                if let (Some(state), Some(key)) = (&routing, &key) { state.binary_message(key); }
                                let _ = events.send(HostEvent::WsBinary(socket, bytes.to_vec()));
                            }
                            Ok(Some(Message::Binary(bytes))) => {
                                let Ok(text) = decode_message(&bytes) else { break (1007, "undecodable binary frame".to_owned()) };
                                if let (Some(state), Some(key)) = (&routing, &key) { state.message(key, &text); }
                                let _ = events.send(HostEvent::WsMessage(socket, text));
                            }
                            Ok(Some(Message::Ping(_))) => {
                                if !io_allowed(&guard) { break (4100, "account IO authority expired".to_owned()); }
                                if !matches!(tokio::time::timeout(Duration::from_secs(5), writer.flush()).await, Ok(Ok(()))) { break (1006, "pong send failed".to_owned()); }
                            }
                            Ok(Some(Message::Close(frame))) => break frame.map_or((1005, String::new()), |frame| (u16::from(frame.code), frame.reason.to_string())),
                            Ok(Some(_)) => {}
                            Err(error) => break (1006, error.to_string()),
                            Ok(None) => break (1006, "stream ended".to_owned()),
                        },
                        text = pending.recv() => match text {
                            Some(text) => {
                                if !io_allowed(&guard) { break (4100, "account IO authority expired".to_owned()); }
                                if !matches!(tokio::time::timeout(Duration::from_secs(5), writer.send(text)).await, Ok(Ok(()))) { break (1006, "send failed".to_owned()); }
                            }
                            None => { if io_allowed(&guard) { let _ = tokio::time::timeout(Duration::from_secs(5), writer.close()).await; } return; }
                        },
                    }
                };
                let _ = log_failure(|failures| {
                    failures.note_close(
                        &target,
                        code,
                        &reason,
                        opened_at.elapsed(),
                        std::time::Instant::now(),
                    )
                });
                let _ = events.send(HostEvent::WsClosed(socket, code));
            };
            tokio::select! {
                biased;
                _ = canceled.closed() => {},
                _ = operation => {},
            }
        });
        SocketConnection {
            outgoing,
            writer: Some(Arc::new(writer)),
        }
    }

    fn prepare_http(
        &self,
        request: HttpRequest,
        intent: safe_cex_engine::request_context::RoutingIntent,
    ) -> HttpPrepareFuture {
        http::prepare(self, request, Some(intent), None)
    }

    fn prepare_http_classified(
        &self,
        request: HttpRequest,
        intent: safe_cex_engine::request_context::RoutingIntent,
        class: safe_cex_engine::request_budget::RequestClass,
    ) -> HttpPrepareFuture {
        http::prepare(self, request, Some(intent), Some(class))
    }

    fn request(&self, request: HttpRequest, events: Events) {
        self.request_legacy(request, events, None, None, true, None);
    }
    fn request_bounded(&self, request: HttpRequest, deadline_ms: f64, events: Events) {
        self.request_legacy(request, events, Some(deadline_ms), None, true, None);
    }
    fn request_account(
        &self,
        request: HttpRequest,
        deadline: Option<f64>,
        class: safe_cex_engine::request_budget::RequestClass,
        startup: bool,
        fence: Option<crate::CommandFence>,
        events: Events,
    ) {
        self.request_legacy(request, events, deadline, Some(class), startup, fence);
    }
}

impl NetworkTransport {
    fn request_legacy(
        &self,
        request: HttpRequest,
        events: Events,
        deadline_ms: Option<f64>,
        class: Option<safe_cex_engine::request_budget::RequestClass>,
        startup: bool,
        fence: Option<crate::CommandFence>,
    ) {
        // The transitional path uses the same prepared executor. Only its route
        // classification remains legacy until its venue declares context.
        let id = request.id;
        let packet = request.clone();
        let preparation =
            http::prepare_account(self, request, None, class, deadline_ms, startup, false);
        tokio::spawn(async move {
            let result = tokio::select! {
                biased;
                _ = events.closed() => return,
                result = preparation => result,
            };
            match result.and_then(|prepared| prepared.bind(packet)) {
                Ok(bound) => {
                    if let Err(refusal) = bound.dispatch_with_fence(events.clone(), fence) {
                        let _ = events.send(HostEvent::HttpNotSent(id, refusal));
                    }
                }
                Err(HttpPrepareError::BudgetRefused) => {
                    let _ = events.send(HostEvent::HttpBudgetRefused(id));
                }
                Err(error) => {
                    let _ = events.send(HostEvent::HttpFailed(id, error.message().into()));
                }
            }
        });
    }
}

#[cfg(test)]
mod stream_address_tests {
    use super::*;
    use crate::stream_addresses::StreamAddresses;
    use futures_util::{SinkExt, StreamExt};

    /// A proxy that says `first` on every socket it is given.
    async fn proxy(first: &'static str) -> std::net::SocketAddr {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((tcp, _)) = listener.accept().await {
                let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
                let said = ws.send(Message::Text(first.into()));
                let _ = tokio::time::timeout(Duration::from_secs(5), said).await;
                tokio::spawn(async move { while ws.next().await.is_some() {} });
            }
        });
        address
    }

    async fn first_event(transport: &NetworkTransport, socket: u64) -> (HostEvent, impl Sized) {
        let (events, mut heard) = mpsc::unbounded_channel();
        // Nothing resolves this name, so only a dial through an address can open it.
        let connection = transport.connect_socket(
            false,
            SocketId(socket),
            "ws://streams.invalid/ws".into(),
            vec![],
            Some(safe_cex_engine::SocketChannel::Private),
            None,
            events,
        );
        loop {
            let event = tokio::time::timeout(Duration::from_secs(10), heard.recv())
                .await
                .unwrap()
                .unwrap();
            if !matches!(event, HostEvent::WsOpened(_)) {
                // The socket lives as long as both of these.
                return (event, (connection, heard));
            }
        }
    }

    #[tokio::test]
    async fn an_answer_of_the_venue_itself_closes_no_address() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut tcp, _)) = listener.accept().await {
                let work = async {
                    let _ = tcp.read(&mut [0; 2048]).await;
                    let busy = b"HTTP/1.1 503 Service Unavailable\r\ncontent-length: 0\r\n\r\n";
                    let _ = tcp.write_all(busy).await;
                };
                let _ = tokio::time::timeout(Duration::from_secs(5), work).await;
            }
        });
        let addresses = StreamAddresses::new(vec![address], 3, 10);
        let transport = NetworkTransport::new().with_stream_addresses(addresses.clone(), "0xa");
        let (event, _) = first_event(&transport, 1).await;
        assert!(matches!(event, HostEvent::WsClosed(_, 1006)));
        assert_eq!(addresses.health().free, Some(3), "open to everybody");
    }

    #[tokio::test]
    async fn a_refused_or_dead_address_is_left_for_the_next_and_none_left_is_said() {
        let refusing =
            proxy(r#"{"channel":"error","data":"Cannot track more than 15 total users."}"#).await;
        let dead = {
            let gone = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            gone.local_addr().unwrap()
        };
        let good = proxy("hello").await;
        let addresses = StreamAddresses::new(vec![refusing, dead, good], 1, 10);
        let transport = NetworkTransport::new().with_stream_addresses(addresses.clone(), "0xa");
        for socket in 1..=2 {
            let (event, _) = first_event(&transport, socket).await;
            assert!(matches!(event, HostEvent::WsClosed(_, 1006)), "{socket}");
        }
        let (event, _open) = first_event(&transport, 3).await;
        assert!(matches!(event, HostEvent::WsMessage(_, text) if text == "hello"));
        assert_eq!(addresses.health().per_proxy, [0, 0, 1]);
        assert_eq!(addresses.health().refusals, 1);

        let full = StreamAddresses::new(vec![good], 1, 10);
        let first = NetworkTransport::new().with_stream_addresses(full.clone(), "0xa");
        let (_, _held) = first_event(&first, 4).await;
        let other = NetworkTransport::new().with_stream_addresses(full, "0xb");
        let (event, _) = first_event(&other, 5).await;
        let full = safe_cex_engine::socket::ADDRESSES_FULL;
        assert!(matches!(event, HostEvent::WsClosed(_, code) if code == full));
    }
}

#[cfg(test)]
mod security_tests {
    use super::*;
    use futures_util::{SinkExt, StreamExt};
    use std::io::Write;

    #[tokio::test]
    async fn io_guard_drops_a_queued_socket_write_when_the_open_finishes_after_fencing() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}/private", listener.local_addr().unwrap());
        let (connected, waiting) = tokio::sync::oneshot::channel();
        let (release, held) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            connected.send(()).unwrap();
            held.await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(tcp).await.unwrap();
            let message = tokio::time::timeout(Duration::from_secs(2), socket.next())
                .await
                .unwrap();
            assert!(!matches!(message, Some(Ok(Message::Text(_)))));
        });
        let allowed = Arc::new(AtomicBool::new(true));
        let gate = allowed.clone();
        let transport =
            NetworkTransport::new().with_io_guard(Arc::new(move || gate.load(Ordering::Acquire)));
        let (events, mut replies) = mpsc::unbounded_channel();
        let socket = transport.connect(SocketId(1), url, events);
        socket.send("queued-order-sentinel".into()).unwrap();
        waiting.await.unwrap();
        allowed.store(false, Ordering::Release);
        release.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if matches!(
                    replies.recv().await,
                    Some(HostEvent::WsClosed(SocketId(1), 4100))
                ) {
                    break;
                }
            }
        })
        .await
        .unwrap();
        server.await.unwrap();
    }

    #[test]
    fn a_failed_venue_socket_open_is_logged_by_host_at_most_once_a_minute() {
        let mut failures = OpenFailures::default();
        let start = std::time::Instant::now();
        let url = "wss://relay.example/tunnel?ts-relay=wss%3A%2F%2Fvenue&token=abc";
        let line = failures
            .note(url, "HTTP error: 429 Too Many Requests", start)
            .unwrap();
        assert!(
            line.contains("relay.example") && line.contains("429"),
            "{line}"
        );
        assert!(
            !line.contains("token") && !line.contains("ts-relay"),
            "never the URI: {line}"
        );
        for second in 1..60 {
            let at = start + Duration::from_secs(second);
            assert!(failures.note(url, "timed out after 15s", at).is_none());
        }
        let other = failures.note(
            "wss://other.example/ws",
            "IO error",
            start + Duration::from_secs(1),
        );
        assert!(other.is_some(), "each host on its own");
        let again = failures
            .note(url, "timed out after 15s", start + Duration::from_secs(60))
            .unwrap();
        assert!(again.contains("60 failures"), "{again}");
    }

    #[test]
    fn a_failed_venue_request_is_logged_by_route_with_its_elapsed_time() {
        let mut failures = OpenFailures::default();
        let start = std::time::Instant::now();
        let line = failures
            .note_request(
                "api.bitget.com via proxy-jp.example",
                "transport request timed out",
                Duration::from_millis(20_004),
                start,
            )
            .unwrap();
        assert!(
            line.contains("venue request failed: api.bitget.com via proxy-jp.example")
                && line.contains("timed out")
                && line.contains("after 20.0s"),
            "{line}"
        );
        assert!(
            failures
                .note_request(
                    "api.bitget.com via proxy-jp.example",
                    "x",
                    Duration::ZERO,
                    start
                )
                .is_none(),
            "throttled like socket opens"
        );
    }

    #[test]
    fn a_venue_socket_closed_from_the_far_side_is_logged_with_code_reason_and_age() {
        let mut failures = OpenFailures::default();
        let start = std::time::Instant::now();
        let url = "wss://relay.example/tunnel?ts-relay=wss%3A%2F%2Fvenue&token=abc";
        let line = failures
            .note_close(url, 1000, "idle timeout", Duration::from_secs(31), start)
            .unwrap();
        assert!(
            line.contains("venue socket closed: relay.example")
                && line.contains("1000 idle timeout")
                && line.contains("open 31s"),
            "{line}"
        );
        assert!(
            !line.contains("token") && !line.contains("ts-relay"),
            "{line}"
        );
        assert!(
            failures
                .note_close(url, 1000, "idle timeout", Duration::from_secs(30), start)
                .is_none(),
            "throttled per host"
        );
    }

    /// A refused upgrade names its status: Cloudflare's 429 or 403 is the evidence.
    #[tokio::test]
    async fn a_refused_websocket_upgrade_reports_its_http_status() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = [0u8; 2048];
            let _ = stream.read(&mut request).await;
            let _ = stream
                .write_all(b"HTTP/1.1 429 Too Many Requests\r\ncontent-length: 0\r\n\r\n")
                .await;
        });
        let error = open_socket(&format!("ws://127.0.0.1:{port}/tunnel"), vec![])
            .await
            .err()
            .unwrap();
        assert!(error.contains("429"), "{error}");
    }

    /// A WebSocket listener on loopback that completes one upgrade.
    async fn upgrade_once() -> std::net::SocketAddr {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
            let _ = socket.next().await;
        });
        address
    }

    /// A non-routable address: its SYN goes unanswered, so only the timeout ends the try.
    const BLACKHOLE: &str = "10.255.255.1:443";

    #[tokio::test]
    async fn a_silent_first_address_fails_over_to_the_second_within_the_timeout() {
        let live = upgrade_once().await;
        let request = format!("ws://tunnel-vpc.tealstreet.io:{}/tunnel", live.port())
            .into_client_request()
            .unwrap();
        let started = std::time::Instant::now();
        let mut socket = open_socket_at(
            request,
            &[BLACKHOLE.parse().unwrap(), live],
            Duration::from_millis(300),
        )
        .await
        .unwrap();
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "{:?}",
            started.elapsed()
        );
        tokio::time::timeout(Duration::from_secs(1), socket.send(Message::text("ping")))
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn the_first_answering_address_wins_and_a_silent_one_reports_its_timeout() {
        let live = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let live = live.local_addr().map(|a| (live, a)).unwrap();
        let (_, index) = connect_first(
            &[live.1, BLACKHOLE.parse().unwrap()],
            Duration::from_millis(300),
        )
        .await
        .unwrap();
        assert_eq!(index, 0);
        let error = connect_first(&[BLACKHOLE.parse().unwrap()], Duration::from_millis(200))
            .await
            .err()
            .unwrap();
        assert!(
            error.starts_with("IO error: ")
                && (error.contains("timed out") || error.contains("unreachable")),
            "{error}"
        );
        assert_eq!(
            connect_first(&[], Duration::from_millis(1))
                .await
                .err()
                .unwrap(),
            "IO error: no address resolved"
        );
    }

    #[test]
    fn the_dialled_authority_defaults_the_port_by_scheme() {
        let authority = |url: &str| socket_authority(&url.into_client_request().unwrap());
        assert_eq!(
            authority("wss://tunnel-vpc.tealstreet.io/tunnel").unwrap(),
            ("tunnel-vpc.tealstreet.io".into(), 443)
        );
        assert_eq!(authority("ws://[::1]:9/x").unwrap(), ("::1".into(), 9));
    }

    #[test]
    fn compressed_messages_cannot_expand_past_limit() {
        for gzip in [false, true] {
            let data = vec![b'x'; MAX_DECOMPRESSED_BYTES + 1];
            let compressed = if gzip {
                let mut encoder =
                    flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
                encoder.write_all(&data).unwrap();
                encoder.finish().unwrap()
            } else {
                let mut encoder =
                    flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::fast());
                encoder.write_all(&data).unwrap();
                encoder.finish().unwrap()
            };
            assert!(decode_message(&compressed).is_err());
        }
        assert_eq!(decode_message(b"valid text").unwrap(), "valid text");
    }

    type Reported = (
        &'static str,
        String,
        Option<String>,
        Option<String>,
        [Option<&'static str>; 3],
    );
    static REPORTED: std::sync::Mutex<Vec<Reported>> = std::sync::Mutex::new(Vec::new());

    fn record(report: &crate::report::ErrorReport<'_>) {
        REPORTED.lock().unwrap().push((
            report.kind.as_str(),
            report.target.unwrap_or_default().to_owned(),
            report.venue.map(str::to_owned),
            report.user.map(|user| user.as_str().to_owned()),
            [report.route, report.endpoint_class, report.cause],
        ));
    }

    /// The sink is process-wide, so one test owns it: direct logging, then a
    /// real refused request through a venue-attributed transport. Its route
    /// (`localhost`) is one no other test in this binary logs inside the window.
    #[tokio::test]
    async fn a_logged_failure_reaches_the_error_sink_once_per_window_with_its_venue() {
        assert!(crate::report::set_error_sink(record));
        let url = "wss://sink-test.example/tunnel?ts-relay=wss%3A%2F%2Fvenue&token=t";
        log_open_failure(url, "tunnel relay refused", Some("bybitdemo"), None);
        log_open_failure(url, "tunnel relay refused", Some("bybitdemo"), None);
        log_request_failure(
            "sink-test.example via HTTP tunnel",
            "tunnel",
            "orderRead",
            "HTTP tunnel closed: IO error: Connection reset by peer (os error 104)",
            Duration::ZERO,
            None,
            None,
        );
        let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = closed.local_addr().unwrap();
        drop(closed);
        let (events, mut received) = mpsc::unbounded_channel();
        NetworkTransport::new()
            .with_venue("okx")
            .with_report_user(crate::report::ReportUser::new("auth0|captured-owner"))
            .request(
                HttpRequest {
                    id: safe_cex_engine::RequestId(1),
                    method: safe_cex_engine::Method::Get,
                    route: None,
                    timeout_ms: Some(5_000),
                    url: format!("http://localhost:{}/v5/order?sign=s", address.port()),
                    headers: vec![],
                    signer_headers: vec![],
                    body: None,
                },
                events,
            );
        assert!(matches!(
            received.recv().await,
            Some(HostEvent::HttpFailed(..))
        ));
        let reported: Vec<_> = REPORTED
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, target, ..)| {
                target.starts_with("sink-test.example") || target.starts_with("localhost")
            })
            .cloned()
            .collect();
        assert_eq!(
            reported,
            [
                (
                    "transport.socket_open_failed",
                    "sink-test.example".to_owned(),
                    Some("bybitdemo".to_owned()),
                    None,
                    [None, None, Some("relay_refused")]
                ),
                (
                    "transport.request_failed",
                    "sink-test.example via HTTP tunnel".to_owned(),
                    None,
                    None,
                    [Some("tunnel"), Some("orderRead"), Some("tunnel_closed")]
                ),
                (
                    "transport.request_failed",
                    "localhost direct".to_owned(),
                    Some("okx".to_owned()),
                    Some("auth0|captured-owner".to_owned()),
                    [Some("direct"), Some("orderRead"), Some("send_failed")]
                ),
            ]
        );
    }

    /// Every wording the boxes' journals logged in 14 days maps to one closed
    /// class, so a Sentry fingerprint never carries error text.
    #[test]
    fn transport_failures_map_to_closed_cause_classes() {
        for (error, cause) in [
            (
                "HTTP tunnel closed: WebSocket protocol error: Connection reset without closing handshake (class=orderRead budget=20000ms elapsed=3ms)",
                "tunnel_closed",
            ),
            (
                "HTTP tunnel closed: IO error: Connection reset by peer (os error 104)",
                "tunnel_closed",
            ),
            ("HTTP tunnel closed: tunnel closed", "tunnel_closed"),
            (
                "HTTP tunnel handoff failed (class=history)",
                "tunnel_handoff",
            ),
            (
                "HTTP tunnel sign-in ended before the request was sent (class=orderWrite)",
                "tunnel_sign_in",
            ),
            ("HTTP tunnel connection failed: timed out", "tunnel_open"),
            (
                "tunnel request failed: HTTP request error: error sending request for url (https://proxies.tyo.tealstreet.io/api/exchange_proxy/https://open-api.bingx.com/x?signature=82",
                "tunnel_upstream",
            ),
            (
                "HTTP request timed out (class=read budget=20000ms elapsed=20000ms)",
                "timeout",
            ),
            ("error sending request (class=orderRead)", "send_failed"),
            ("error decoding response body", "body_read"),
            (
                "Tealstreet proxy refused our proxy authorization (HTTP 401: Invalid JWT)",
                "proxy_auth",
            ),
            ("account IO authority expired", "io_expired"),
            ("something new", "other"),
        ] {
            assert_eq!(request_cause(error), cause, "{error}");
        }
        for (error, cause) in [
            ("HTTP error: 502 Bad Gateway", "http_5xx"),
            ("HTTP error: 403 Forbidden", "http_4xx"),
            ("tunnel relay refused", "relay_refused"),
            ("timed out after 15s", "timeout"),
            ("IO error: Network is unreachable (os error 101)", "io"),
            ("something new", "other"),
        ] {
            assert_eq!(open_cause(error), cause, "{error}");
        }
    }

    #[test]
    fn diagnostic_owner_is_captured_per_transport_and_hidden_from_config_debug() {
        let owner = crate::report::ReportUser::new("auth0|owner-a");
        let old = NetworkTransport::new().with_report_user(owner.clone());
        let replacement = old
            .clone()
            .with_report_user(crate::report::ReportUser::new("auth0|owner-b"));
        assert_eq!(old.report_user.as_ref().unwrap().as_str(), "auth0|owner-a");
        assert_eq!(
            replacement.report_user.as_ref().unwrap().as_str(),
            "auth0|owner-b"
        );
        let config = crate::ServerConfig {
            report_user: Some(owner),
            ..Default::default()
        };
        assert!(!format!("{config:?}").contains("owner-a"));
        assert!(NetworkTransport::new().report_user.is_none());
    }
}
