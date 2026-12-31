//! Preparation and final handoff for the existing native HTTP executor.
use super::NetworkTransport;
use super::egress_bans::{self, Ban, Egress, Table};
use crate::how_pool::HowConnection;
use crate::routing::{HttpRoute, HttpRouteMode, http_packet, insert_header};
use crate::{Events, HostEvent};
use futures_util::StreamExt;
use safe_cex_engine::request_budget::RequestClass;
use safe_cex_engine::request_context::RoutingIntent;
use safe_cex_engine::{HttpRequest, Method, RequestId, RequestRoute};
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::time::Duration;
use tokio::task::AbortHandle;
use tokio::time::Instant;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HttpPrepareError {
    Unsupported,
    BudgetRefused,
    Expired,
    ExpiredWithBudget(String),
    Invalid(&'static str),
    Transport(String),
}
impl HttpPrepareError {
    pub fn message(&self) -> &str {
        match self {
            Self::BudgetRefused => super::REQUEST_BUDGET_MESSAGE,
            Self::Unsupported => "HTTP transport preparation is unsupported",
            Self::Expired => "transport request timed out",
            Self::ExpiredWithBudget(message) => message,
            Self::Invalid(message) => message,
            Self::Transport(message) => message,
        }
    }
}

/// Why a request was refused before any of it was handed to a socket. Constructing one is
/// the claim that nothing was sent: a send that began, or may have, is `HttpFailed`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SendRefusal {
    /// The command behind the write lost its send authority.
    Authority(&'static str),
    AccountAuthority,
    Expired,
    /// The tunnel had no open socket to hand the request to.
    Tunnel,
    /// The tunnel answered that its sign-in had ended, so it forwarded nothing.
    TunnelSignIn,
    /// Tealstreet's edge refused our proxy login, which it checks before forwarding.
    ProxyAuthorization,
}
impl SendRefusal {
    pub fn message(&self) -> &'static str {
        match self {
            Self::Authority(message) => message,
            Self::AccountAuthority => "account IO authority expired",
            Self::Expired => "transport request timed out",
            Self::Tunnel => "HTTP tunnel handoff failed",
            Self::TunnelSignIn => "HTTP tunnel sign-in ended before the request was sent",
            Self::ProxyAuthorization => "Tealstreet proxy refused our proxy authorization",
        }
    }
    pub(crate) fn into_parts(
        self,
    ) -> (
        safe_cex_engine::request_context::Error,
        safe_cex_engine::VenueError,
    ) {
        use safe_cex_engine::ErrorKind;
        use safe_cex_engine::request_context::Error;
        let error = safe_cex_engine::VenueError::new(self.message());
        match self {
            Self::Authority(_) | Self::AccountAuthority => (Error::Revoked, error),
            Self::Expired => (Error::TimedOut, error.kind(ErrorKind::Timeout)),
            Self::Tunnel | Self::TunnelSignIn => (Error::State, error.kind(ErrorKind::Network)),
            Self::ProxyAuthorization => (
                Error::State,
                safe_cex_engine::VenueError::proxy_authorization(),
            ),
        }
    }
}

/// How a dispatched request ended without an answer.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum SendFailure {
    NotSent(SendRefusal),
    /// The send began, or may have.
    Unconfirmed(String),
}
impl SendFailure {
    pub(crate) fn message(&self) -> &str {
        match self {
            Self::NotSent(refusal) => refusal.message(),
            Self::Unconfirmed(message) => message,
        }
    }
}

pub type HttpPrepareFuture =
    Pin<Box<dyn Future<Output = Result<Box<dyn PreparedHttp>, HttpPrepareError>> + Send>>;

/// Route/token/tunnel preparation is complete. Bind the exact signed packet
/// before claiming release; this step can validate and allocate but cannot send.
pub trait PreparedHttp: Send + fmt::Debug {
    fn bind(self: Box<Self>, packet: HttpRequest) -> Result<Box<dyn BoundHttp>, HttpPrepareError>;
}

/// Held by the engine-owning actor. After its synchronous final claim, call
/// dispatch immediately: no message to a task which might resume much later.
pub trait BoundHttp: Send + fmt::Debug {
    fn ready(&self) -> bool;
    fn dispatch(self: Box<Self>, events: Events) -> AbortHandle;

    /// Carry command authority to the last controllable send for deferred transports.
    /// An error means nothing was sent and no event will follow.
    fn dispatch_with_fence(
        self: Box<Self>,
        events: Events,
        fence: Option<crate::CommandFence>,
    ) -> Result<AbortHandle, SendRefusal> {
        if let Some(check) = fence {
            check().map_err(SendRefusal::Authority)?;
        }
        Ok(self.dispatch(events))
    }
}

struct Prepared {
    started: Instant,
    class: RequestClass,
    budget_ms: u32,
    http: reqwest::Client,
    request: RequestId,
    method: Method,
    route_hint: Option<RequestRoute>,
    managed: bool,
    origin: String,
    deadline: Instant,
    engine_deadline_ms: Option<f64>,
    route: Option<HttpRoute>,
    proxy_header: Option<(String, String)>,
    tunnel: Option<HowConnection>,
    guard: Option<super::IoGuard>,
    venue: Option<std::sync::Arc<str>>,
    report_user: Option<crate::report::ReportUser>,
    bans: &'static Table,
}
impl fmt::Debug for Prepared {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PreparedHttp")
            .field("request", &self.request)
            .finish_non_exhaustive()
    }
}

enum Packet {
    Direct(reqwest::Client, Box<reqwest::Request>),
    How(HowConnection, String),
}
struct Bound {
    started: Instant,
    class: RequestClass,
    budget_ms: u32,
    request: RequestId,
    deadline: Instant,
    engine_deadline_ms: Option<f64>,
    packet: Packet,
    /// Sent through the Tealstreet REST proxy, whose own 401 is not the venue's.
    proxied: bool,
    /// Venue host and the way it went, for a transport failure's log line; never a URL.
    route: String,
    route_mode: &'static str,
    /// Where a direct Binance send leaves from, for the bans shared across accounts.
    egress: Option<Egress>,
    read: bool,
    /// False for `/sapi/`, whose limits are per UID: its refusals hold nobody else.
    arms: bool,
    bans: &'static Table,
    guard: Option<super::IoGuard>,
    fence_refusal: std::sync::Arc<std::sync::OnceLock<&'static str>>,
    venue: Option<std::sync::Arc<str>>,
    report_user: Option<crate::report::ReportUser>,
}

/// The venue and, when it differs, the proxy a direct Binance send goes to. A
/// tunnelled send has none: the tunnel applies its own ban policy. Only Binance's
/// refusal shape is known to be IP-wide.
fn egress(origin: &str, packet: &Packet, venue: Option<&str>) -> Option<Egress> {
    let Packet::Direct(_, request) = packet else {
        return None;
    };
    let origin_url = reqwest::Url::parse(origin).ok()?;
    let binance_host = origin_url
        .host_str()
        .is_some_and(|host| host == "binance.com" || host.ends_with(".binance.com"));
    if !(binance_host || venue.is_some_and(|venue| venue.starts_with("binance"))) {
        return None;
    }
    let authority = |url: &reqwest::Url| {
        Some(format!(
            "{}:{}",
            url.host_str()?,
            url.port_or_known_default()?
        ))
    };
    let venue = authority(&origin_url)?;
    let sent = authority(request.url())?;
    Some(Egress {
        via: (sent != venue).then_some(sent),
        venue,
    })
}

/// `api.venue.com direct`, `api.venue.com via proxy.host` or `api.venue.com via HTTP tunnel`,
/// with its mode (`direct`, `proxy` or `tunnel`) for a stable Sentry fingerprint.
fn route_label(origin: &str, packet: &Packet) -> (String, &'static str) {
    let host = |url: &str| {
        reqwest::Url::parse(url)
            .ok()
            .and_then(|url| url.host_str().map(str::to_owned))
            .unwrap_or_else(|| "unparsable url".to_owned())
    };
    let venue = host(origin);
    match packet {
        Packet::How(..) => (format!("{venue} via HTTP tunnel"), "tunnel"),
        Packet::Direct(_, request) => match request.url().host_str() {
            Some(sent) if sent != venue => (format!("{venue} via {sent}"), "proxy"),
            _ => (format!("{venue} direct"), "direct"),
        },
    }
}
impl fmt::Debug for Bound {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BoundHttp")
            .field("request", &self.request)
            .finish_non_exhaustive()
    }
}

fn origin(url: &str) -> Result<String, HttpPrepareError> {
    let mut url =
        reqwest::Url::parse(url).map_err(|_| HttpPrepareError::Invalid("Invalid HTTP URL"))?;
    if !matches!(url.scheme(), "http" | "https")
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return Err(HttpPrepareError::Invalid("Invalid HTTP URL"));
    }
    url.set_query(None);
    url.set_fragment(None);
    Ok(url.into())
}

pub(super) fn prepare(
    transport: &NetworkTransport,
    request: HttpRequest,
    intent: Option<RoutingIntent>,
    class: Option<RequestClass>,
) -> HttpPrepareFuture {
    prepare_before(transport, request, intent, class, None)
}

pub(super) fn prepare_before(
    transport: &NetworkTransport,
    request: HttpRequest,
    intent: Option<RoutingIntent>,
    class: Option<RequestClass>,
    deadline_ms: Option<f64>,
) -> HttpPrepareFuture {
    prepare_account(transport, request, intent, class, deadline_ms, true, false)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn prepare_account(
    transport: &NetworkTransport,
    request: HttpRequest,
    intent: Option<RoutingIntent>,
    class: Option<RequestClass>,
    deadline_ms: Option<f64>,
    startup: bool,
    write_owned: bool,
) -> HttpPrepareFuture {
    let class = class.unwrap_or_else(|| RequestClass::legacy(request.method, &request.url));
    let budget_class = if write_owned {
        RequestClass::OrderWrite
    } else {
        class
    };
    if !transport.admit_request(budget_class, startup) {
        return Box::pin(async { Err(HttpPrepareError::BudgetRefused) });
    }
    let http = transport.http.clone();
    let routing = transport.routing.clone();
    let guard = transport.io_guard.clone();
    let venue = transport.venue.clone();
    let report_user = transport.report_user.clone();
    let bans = transport.bans;
    let started = Instant::now();
    let budget_ms = class.timeout_ms(request.timeout_ms);
    let budget_ms = deadline_ms.map_or(budget_ms, |deadline| {
        let remaining = deadline - crate::now_ms();
        if !remaining.is_finite() || remaining <= 0. {
            0
        } else {
            budget_ms.min(remaining.floor() as u32)
        }
    });
    let deadline = started + Duration::from_millis(u64::from(budget_ms));
    let timeout_message = move || {
        format!(
            "HTTP request timed out ({})",
            class.diagnostic(budget_ms, started.elapsed().as_millis())
        )
    };
    Box::pin(async move {
        let operation = async {
            if !super::io_allowed(&guard) {
                return Err(HttpPrepareError::Invalid("account IO authority expired"));
            }
            let origin = origin(&request.url)?;
            let route = match routing.as_ref() {
                Some(state) => Some(
                    match intent {
                        Some(intent) => state.managed_http(&request, intent),
                        None => state.http(&request),
                    }
                    .map_err(|_| HttpPrepareError::Invalid("HTTP route is unavailable"))?,
                ),
                None if request.route == Some(RequestRoute::PublicCors) => {
                    return Err(HttpPrepareError::Invalid(
                        "Public CORS request routing is not configured",
                    ));
                }
                None => None,
            };
            let mut proxy_header = None;
            let mut tunnel = None;
            if let Some(route) = &route {
                if route.authorize {
                    let state = routing.as_ref().expect("route has a routing state");
                    let token = (state.tokens)().await.map_err(|_| {
                        HttpPrepareError::Transport("Proxy authorization failed".into())
                    })?;
                    // Without a token the edge answers a plain 401 that venues read as a
                    // refused key; the request is refused here instead, as our own failure.
                    if token.is_empty() {
                        return Err(HttpPrepareError::Transport(
                            PROXY_AUTHORIZATION_MISSING.into(),
                        ));
                    }
                    proxy_header = Some((
                        route.authorization_header.clone(),
                        format!("Bearer {token}"),
                    ));
                }
                if route.mode == HttpRouteMode::How {
                    let state = routing.as_ref().expect("route has a routing state");
                    let url = route
                        .tunnel_url
                        .as_deref()
                        .ok_or(HttpPrepareError::Invalid("HOW route missing tunnelUrl"))?;
                    let headers = state
                        .plan
                        .ws_headers
                        .iter()
                        .map(|(name, value)| (name.clone(), value.clone()))
                        .collect();
                    // The account's open socket for this route, opened (or reopened) on demand.
                    let connection = state.how.connection(url, headers, state.tokens.clone());
                    let readiness = deadline.min(started + Duration::from_secs(30));
                    tokio::time::timeout_at(readiness, connection.ready())
                        .await
                        .map_err(|_| {
                            HttpPrepareError::ExpiredWithBudget(format!(
                                "HTTP tunnel readiness timed out ({})",
                                class.diagnostic(budget_ms, started.elapsed().as_millis())
                            ))
                        })?
                        .map_err(|error| {
                            HttpPrepareError::Transport(format!(
                                "{error} ({})",
                                class.diagnostic(budget_ms, started.elapsed().as_millis())
                            ))
                        })?;
                    tunnel = Some(connection);
                }
            }
            Ok(Box::new(Prepared {
                started,
                class,
                budget_ms,
                http,
                request: request.id,
                method: request.method,
                route_hint: request.route,
                managed: intent.is_some(),
                origin,
                deadline,
                engine_deadline_ms: deadline_ms,
                route,
                proxy_header,
                tunnel,
                guard,
                venue,
                report_user,
                bans,
            }) as Box<dyn PreparedHttp>)
        };
        tokio::time::timeout_at(deadline, operation)
            .await
            .map_err(|_| HttpPrepareError::ExpiredWithBudget(timeout_message()))?
    })
}

impl PreparedHttp for Prepared {
    fn bind(
        mut self: Box<Self>,
        mut packet: HttpRequest,
    ) -> Result<Box<dyn BoundHttp>, HttpPrepareError> {
        if !super::io_allowed(&self.guard) {
            return Err(HttpPrepareError::Invalid("account IO authority expired"));
        }
        if Instant::now() >= self.deadline || !before_engine_deadline(self.engine_deadline_ms) {
            return Err(HttpPrepareError::ExpiredWithBudget(format!(
                "HTTP request timed out ({})",
                self.class
                    .diagnostic(self.budget_ms, self.started.elapsed().as_millis())
            )));
        }
        if packet.id != self.request
            || packet.method != self.method
            || packet.route != self.route_hint
            || origin(&packet.url)? != self.origin
        {
            return Err(HttpPrepareError::Invalid(
                "Signed HTTP packet differs from its prepared route",
            ));
        }
        let mut headers: Vec<_> = packet
            .headers
            .iter()
            .map(|(name, value)| ((*name).to_owned(), value.clone()))
            .chain(packet.signer_headers.iter().cloned())
            .collect();
        if let Some(route) = &self.route {
            if !route.prefix.is_empty() {
                packet.url = format!("{}/{}", route.prefix, packet.url);
            }
            for (name, value) in &route.headers {
                if self.managed
                    && headers
                        .iter()
                        .any(|(key, previous)| key.eq_ignore_ascii_case(name) && previous != value)
                {
                    return Err(HttpPrepareError::Invalid(
                        "HTTP routing changed a signed header",
                    ));
                }
                insert_header(&mut headers, name.clone(), value.clone());
            }
            route.alias_headers(&mut headers).map_err(|_| {
                HttpPrepareError::Invalid("HTTP header alias conflicts with signed packet")
            })?;
        }
        if let Some((name, value)) = self.proxy_header.take() {
            if self.managed
                && headers
                    .iter()
                    .any(|(key, previous)| key.eq_ignore_ascii_case(&name) && previous != &value)
            {
                return Err(HttpPrepareError::Invalid(
                    "Proxy authorization changed a signed header",
                ));
            }
            insert_header(&mut headers, name, value);
        }
        let proxied =
            self.tunnel.is_none() && self.route.as_ref().is_some_and(|route| route.authorize);
        let packet = if let Some(tunnel) = self.tunnel.take() {
            let packet = http_packet(&packet, &headers)
                .map_err(|_| HttpPrepareError::Invalid("Invalid HTTP tunnel packet"))?;
            Packet::How(tunnel, packet)
        } else {
            let method = match packet.method {
                Method::Get => reqwest::Method::GET,
                Method::Post => reqwest::Method::POST,
                Method::Put => reqwest::Method::PUT,
                Method::Patch => reqwest::Method::PATCH,
                Method::Delete => reqwest::Method::DELETE,
            };
            let mut builder = self
                .http
                .request(method, &packet.url)
                .timeout(self.deadline.saturating_duration_since(Instant::now()));
            for (name, value) in headers {
                builder = builder.header(name, value);
            }
            if let Some(body) = packet.body {
                builder = builder.body(body);
            }
            Packet::Direct(
                self.http.clone(),
                Box::new(
                    builder
                        .build()
                        .map_err(|_| HttpPrepareError::Invalid("Invalid HTTP request packet"))?,
                ),
            )
        };
        let (route, route_mode) = route_label(&self.origin, &packet);
        let egress = egress(&self.origin, &packet, self.venue.as_deref());
        let arms =
            reqwest::Url::parse(&self.origin).is_ok_and(|url| !url.path().starts_with("/sapi/"));
        Ok(Box::new(Bound {
            started: self.started,
            class: self.class,
            budget_ms: self.budget_ms,
            request: self.request,
            deadline: self.deadline,
            engine_deadline_ms: self.engine_deadline_ms,
            packet,
            proxied,
            route,
            route_mode,
            egress,
            read: self.method == Method::Get,
            arms,
            bans: self.bans,
            guard: self.guard.clone(),
            fence_refusal: Default::default(),
            venue: self.venue.clone(),
            report_user: self.report_user.clone(),
        }))
    }
}

fn before_engine_deadline(deadline_ms: Option<f64>) -> bool {
    deadline_ms.is_none_or(|deadline| deadline.is_finite() && crate::now_ms() < deadline)
}

impl BoundHttp for Bound {
    fn ready(&self) -> bool {
        Instant::now() < self.deadline
            && before_engine_deadline(self.engine_deadline_ms)
            && super::io_allowed(&self.guard)
    }

    fn dispatch_with_fence(
        mut self: Box<Self>,
        events: Events,
        fence: Option<crate::CommandFence>,
    ) -> Result<AbortHandle, SendRefusal> {
        if let Some(check) = fence {
            check().map_err(SendRefusal::Authority)?;
            let account_guard = self.guard.take();
            let refusal = self.fence_refusal.clone();
            self.guard = Some(std::sync::Arc::new(move || {
                super::io_allowed(&account_guard)
                    && check()
                        .inspect_err(|message| {
                            let _ = refusal.set(message);
                        })
                        .is_ok()
            }));
        }
        Ok(self.dispatch(events))
    }

    fn dispatch(self: Box<Self>, events: Events) -> AbortHandle {
        let Self {
            started: request_started,
            class,
            budget_ms,
            request,
            deadline,
            engine_deadline_ms,
            packet,
            proxied,
            route,
            route_mode,
            egress,
            read,
            arms,
            bans,
            guard,
            fence_refusal,
            venue,
            report_user,
        } = *self;
        // A read into an egress the venue has banned is answered here, never sent;
        // writes always go, so nothing the venue might still accept is refused. Expired
        // IO authority still fails as itself, below.
        if read
            && super::io_allowed(&guard)
            && let Some(ban) = egress
                .as_ref()
                .and_then(|egress| bans.held(egress, egress_bans::now_ms()))
        {
            return tokio::spawn(async move { answer_held(request, &ban, &events) }).abort_handle();
        }
        let started = Instant::now();
        // These are the last controllable transport API calls. Route/token/HOW
        // preparation and packet validation have all finished before this point.
        let response_events = events.clone();
        let response = async move {
            if !super::io_allowed(&guard) {
                return Err(SendFailure::NotSent(SendRefusal::AccountAuthority));
            }
            if Instant::now() >= deadline || !before_engine_deadline(engine_deadline_ms) {
                return Err(SendFailure::NotSent(SendRefusal::Expired));
            }
            match packet {
                Packet::Direct(http, packet) => {
                    direct_response(
                        http.execute(*packet),
                        request,
                        response_events,
                        proxied,
                        egress.filter(|_| arms).map(|egress| (egress, bans)),
                    )
                    .await
                }
                Packet::How(tunnel, packet) => {
                    let deadline_guard: super::IoGuard = std::sync::Arc::new(move || {
                        Instant::now() < deadline
                            && before_engine_deadline(engine_deadline_ms)
                            && super::io_allowed(&guard)
                    });
                    tunnel
                        .request(request, packet, response_events, Some(deadline_guard))
                        .await
                }
            }
        };
        tokio::spawn(async move {
            let result = tokio::select! {
                biased;
                _ = events.closed() => return,
                result = tokio::time::timeout_at(deadline, response) => result,
            };
            let failure = match result {
                Ok(Ok(())) => return,
                Ok(Err(SendFailure::NotSent(refusal))) => {
                    // The tunnel runs every guard as one, so name the one that refused.
                    let expired =
                        Instant::now() >= deadline || !before_engine_deadline(engine_deadline_ms);
                    SendFailure::NotSent(match fence_refusal.get() {
                        Some(message) => SendRefusal::Authority(message),
                        None if refusal == SendRefusal::AccountAuthority && expired => {
                            SendRefusal::Expired
                        }
                        None => refusal,
                    })
                }
                Ok(Err(failure)) => failure,
                // The send may have begun, even if it only sat in the tunnel's queue.
                Err(_) => SendFailure::Unconfirmed(format!(
                    "HTTP request timed out ({})",
                    class.diagnostic(budget_ms, request_started.elapsed().as_millis())
                )),
            };
            super::log_request_failure(
                &route,
                route_mode,
                class.as_str(),
                &format!(
                    "{} ({})",
                    failure.message(),
                    class.diagnostic(budget_ms, request_started.elapsed().as_millis())
                ),
                started.elapsed(),
                venue.as_deref(),
                report_user.as_ref(),
            );
            let _ = events.send(match failure {
                SendFailure::NotSent(refusal) => HostEvent::HttpNotSent(request, refusal),
                SendFailure::Unconfirmed(error) => HostEvent::HttpFailed(request, error),
            });
        })
        .abort_handle()
    }
}

fn header_lines(response: &reqwest::Response) -> String {
    response
        .headers()
        .iter()
        .filter_map(|(name, value)| Some(format!("{name}: {}", value.to_str().ok()?)))
        .collect::<Vec<_>>()
        .join("\n")
}

fn emit_buffered(events: &Events, request: RequestId, status: u16, headers: String, body: &[u8]) {
    let _ = events.send(HostEvent::HttpStart {
        request,
        status,
        headers,
    });
    for piece in body.chunks(16 * 1024) {
        let _ = events.send(HostEvent::HttpChunk(request, piece.to_vec()));
    }
    let _ = events.send(HostEvent::HttpEnd(request));
}

/// The venue's own refusal, so its rate-limit handling runs unchanged, with the
/// seconds left as Retry-After and a marker that nothing was sent.
fn answer_held(request: RequestId, ban: &Ban, events: &Events) {
    let left = ((ban.until_ms - egress_bans::now_ms()) / 1_000.0)
        .ceil()
        .max(1.0);
    let headers = format!("retry-after: {left}\nx-tealstreet-egress-hold: 1");
    emit_buffered(events, request, ban.status, headers, ban.body.as_bytes());
}

const PROXY_AUTHORIZATION_MISSING: &str =
    "Tealstreet proxy authorization missing: no proxy token, so the private request was not sent";

/// The edge's own refusal of our proxy authorization, as opposed to a venue's 401.
fn is_proxy_auth_refusal(body: &str) -> bool {
    let message = serde_json::from_str::<serde_json::Value>(body)
        .ok()
        .and_then(|value| value["message"].as_str().map(str::to_owned))
        .unwrap_or_else(|| body.trim().to_owned());
    message == "Authorization header is missing" || message == "Invalid JWT"
}

/// The edge's exact answers, given before it forwards anything. They stand in for its
/// `x-ts-edge-refusal` mark: TEAL-1120, remove once every proxy sends the header.
fn edge_refused(status: u16, body: &str) -> bool {
    matches!(
        (status, body),
        (401, "Authorization header is missing") | (403, "Invalid JWT")
    )
}

async fn direct_response(
    response: impl Future<Output = Result<reqwest::Response, reqwest::Error>>,
    request: RequestId,
    events: Events,
    proxied: bool,
    egress: Option<(Egress, &'static Table)>,
) -> Result<(), SendFailure> {
    let unconfirmed =
        |error: reqwest::Error| SendFailure::Unconfirmed(error.without_url().to_string());
    let response = response.await.map_err(unconfirmed)?;
    let status = response.status().as_u16();
    if let Some((egress, bans)) = egress.filter(|_| matches!(status, 418 | 429)) {
        let headers = header_lines(&response);
        let retry_after = response
            .headers()
            .get("retry-after")
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned);
        let body = response.bytes().await.map_err(unconfirmed)?;
        let text = String::from_utf8_lossy(&body);
        let now = egress_bans::now_ms();
        if let Some((ip, until_ms)) = egress_bans::parse(status, &text, retry_after.as_deref(), now)
        {
            let named = ip.clone();
            // One line per new or longer ban, not per refusal: a held fleet node
            // answers every read that lands on it.
            if bans.record(&egress, ip, Ban::new(status, &text, until_ms), now) {
                eprintln!(
                    "venue banned egress: {} via {} ip={} for {}s",
                    egress.venue,
                    egress.via.as_deref().unwrap_or("this host"),
                    named.as_deref().unwrap_or("unnamed"),
                    ((until_ms - now) / 1_000.0).ceil()
                );
            }
        }
        emit_buffered(&events, request, status, headers, &body);
        return Ok(());
    }
    // The edge's 401 or 403 fails as a transport error (retried by the venue's read
    // policy), never as one the venue would classify as a refused key.
    if proxied && matches!(status, 401 | 403) {
        let headers = header_lines(&response);
        let marked = response
            .headers()
            .get("x-ts-edge-refusal")
            .is_some_and(|value| value == "1");
        if marked {
            return Err(SendFailure::NotSent(SendRefusal::ProxyAuthorization));
        }
        let body = response.bytes().await.map_err(unconfirmed)?;
        let text = String::from_utf8_lossy(&body);
        if edge_refused(status, &text) {
            return Err(SendFailure::NotSent(SendRefusal::ProxyAuthorization));
        }
        if is_proxy_auth_refusal(&text) {
            return Err(SendFailure::Unconfirmed(format!(
                "Tealstreet proxy refused our proxy authorization (HTTP {status})"
            )));
        }
        emit_buffered(&events, request, status, headers, &body);
        return Ok(());
    }
    let headers = header_lines(&response);
    let _ = events.send(HostEvent::HttpStart {
        request,
        status,
        headers,
    });
    let mut body = response.bytes_stream();
    while let Some(chunk) = body.next().await {
        let chunk = chunk.map_err(unconfirmed)?;
        for piece in chunk.chunks(16 * 1024) {
            let _ = events.send(HostEvent::HttpChunk(request, piece.to_vec()));
        }
    }
    let _ = events.send(HostEvent::HttpEnd(request));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ProxyTokenProvider, RoutingPlan, Transport};

    #[test]
    fn a_failed_request_is_named_by_venue_host_and_route_never_its_url() {
        let client = NetworkTransport::new().http.clone();
        let direct = client
            .get("https://api.bitget.com/api/v2/mix/market/contracts?productType=x")
            .build();
        assert_eq!(
            route_label(
                "https://api.bitget.com",
                &Packet::Direct(client.clone(), Box::new(direct.unwrap()))
            ),
            ("api.bitget.com direct".to_owned(), "direct")
        );
        let proxied = client
            .get("https://proxy-jp.example/https://api.bitget.com/api/v2/mix/market/contracts?token=t")
            .build()
            .unwrap();
        assert_eq!(
            route_label(
                "https://api.bitget.com",
                &Packet::Direct(client, Box::new(proxied))
            ),
            ("api.bitget.com via proxy-jp.example".to_owned(), "proxy")
        );
    }
    use std::sync::Arc;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::sync::{mpsc, oneshot};

    fn request(url: &str) -> HttpRequest {
        HttpRequest {
            id: RequestId(17),
            method: Method::Post,
            route: None,
            timeout_ms: Some(5_000),
            url: url.into(),
            headers: vec![],
            signer_headers: vec![],
            body: None,
        }
    }

    #[tokio::test]
    async fn custom_transport_without_preparation_fails_closed_without_legacy_fallback() {
        struct NoPreparation;
        impl Transport for NoPreparation {
            fn connect(
                &self,
                _: safe_cex_engine::SocketId,
                _: String,
                _: Events,
            ) -> mpsc::UnboundedSender<String> {
                panic!("HTTP preparation must not open a socket")
            }
            fn request(&self, _: HttpRequest, _: Events) {
                panic!("managed preparation must not use the legacy sender")
            }
        }
        let result = NoPreparation
            .prepare_http(
                request("https://venue.invalid/order"),
                RoutingIntent::Primary,
            )
            .await;
        assert!(matches!(result, Err(HttpPrepareError::Unsupported)));
    }

    #[tokio::test]
    async fn io_guard_rechecks_bound_and_scheduled_packets_without_sending_them() {
        use std::sync::atomic::{AtomicBool, Ordering};
        for after_dispatch in [false, true] {
            let (url, server) = answer_once("200 OK", "ok").await;
            let allowed = Arc::new(AtomicBool::new(true));
            let gate = allowed.clone();
            let transport = NetworkTransport::new()
                .with_io_guard(Arc::new(move || gate.load(Ordering::Acquire)));
            let packet = request(&url);
            let prepared = transport
                .prepare_http(packet.clone(), RoutingIntent::Primary)
                .await
                .unwrap();
            let bound = prepared.bind(packet).unwrap();
            assert!(bound.ready());
            let (events, mut replies) = tokio::sync::mpsc::unbounded_channel();
            if after_dispatch {
                bound.dispatch(events);
                allowed.store(false, Ordering::Release);
            } else {
                allowed.store(false, Ordering::Release);
                assert!(!bound.ready());
                bound.dispatch(events);
            }
            let failure = tokio::time::timeout(Duration::from_secs(2), replies.recv())
                .await
                .unwrap()
                .unwrap();
            assert!(matches!(
                failure,
                HostEvent::HttpNotSent(_, SendRefusal::AccountAuthority)
            ));
            assert!(!server.is_finished());
            server.abort();
            assert!(server.await.unwrap_err().is_cancelled());
        }
        // Working control uses the same executor and a real loopback HTTP responder.
        let (url, server) = answer_once("200 OK", "ok").await;
        let transport = NetworkTransport::new().with_io_guard(Arc::new(|| true));
        let packet = request(&url);
        let bound = transport
            .prepare_http(packet.clone(), RoutingIntent::Primary)
            .await
            .unwrap()
            .bind(packet)
            .unwrap();
        let (events, _replies) = tokio::sync::mpsc::unbounded_channel();
        bound.dispatch(events);
        assert!(
            tokio::time::timeout(Duration::from_secs(2), server)
                .await
                .unwrap()
                .unwrap()
                .contains("/private/order")
        );
    }

    #[tokio::test]
    async fn expired_command_fence_stops_a_scheduled_native_http_send() {
        use std::sync::atomic::{AtomicBool, Ordering};

        let (url, server) = answer_once("200 OK", "ok").await;
        let transport = NetworkTransport::new().with_io_guard(Arc::new(|| true));
        let packet = request(&url);
        let bound = transport
            .prepare_http(packet.clone(), RoutingIntent::Primary)
            .await
            .unwrap()
            .bind(packet)
            .unwrap();
        let expired = Arc::new(AtomicBool::new(false));
        let gate = expired.clone();
        let fence = Arc::new(move || {
            if gate.load(Ordering::Acquire) {
                Err("deadline expired")
            } else {
                Ok(())
            }
        });
        let (events, mut replies) = mpsc::unbounded_channel();

        assert!(bound.dispatch_with_fence(events, Some(fence)).is_ok());
        expired.store(true, Ordering::Release);

        let event = tokio::time::timeout(Duration::from_secs(2), replies.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(
            event,
            HostEvent::HttpNotSent(_, SendRefusal::Authority("deadline expired"))
        ));
        assert!(!server.is_finished());
        server.abort();
        assert!(server.await.unwrap_err().is_cancelled());
    }

    /// `passes` counts the checks that still allow the write: none refuses the handoff,
    /// one lets it be scheduled and refuses the send itself.
    #[tokio::test]
    async fn an_unmanaged_write_refused_by_its_fence_is_typed_not_sent() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        for passes in [0, 1, usize::MAX] {
            let (url, server) = answer_once("200 OK", "ok").await;
            let checks = Arc::new(AtomicUsize::new(0));
            let seen = checks.clone();
            let fence: crate::CommandFence = Arc::new(move || {
                if seen.fetch_add(1, Ordering::SeqCst) < passes {
                    Ok(())
                } else {
                    Err("deadline expired")
                }
            });
            let (events, mut replies) = mpsc::unbounded_channel();
            let packet = request(&url);
            let id = packet.id;
            NetworkTransport::new().request_account(
                packet,
                None,
                RequestClass::OrderWrite,
                false,
                Some(fence),
                events,
            );
            let event = tokio::time::timeout(Duration::from_secs(2), replies.recv())
                .await
                .unwrap()
                .unwrap();
            if passes == usize::MAX {
                assert!(matches!(event, HostEvent::HttpStart { status: 200, .. }));
                assert!(server.await.unwrap().contains("/private/order"));
                continue;
            }
            assert!(
                matches!(event, HostEvent::HttpNotSent(request, SendRefusal::Authority("deadline expired")) if request == id),
                "{passes}"
            );
            assert!(replies.recv().await.is_none(), "one terminal event");
            assert!(!server.is_finished());
            server.abort();
            assert!(server.await.unwrap_err().is_cancelled());
        }
    }

    #[tokio::test]
    async fn bounded_native_packet_cannot_bind_after_its_absolute_deadline() {
        let transport = NetworkTransport::new();
        let packet = request("https://example.test/cancel");
        let prepared = prepare_before(
            &transport,
            packet.clone(),
            None,
            None,
            Some(crate::now_ms() + 100.),
        )
        .await
        .unwrap();
        tokio::time::sleep(Duration::from_millis(110)).await;
        assert!(matches!(
            prepared.bind(packet),
            Err(HttpPrepareError::ExpiredWithBudget(_))
        ));
    }

    #[tokio::test(start_paused = true)]
    async fn bounded_native_packet_rechecks_wall_deadline_with_monotonic_time_held() {
        for stage in ["bind", "ready", "scheduled"] {
            let (url, server) = answer_once("200 OK", "ok").await;
            let packet = request(&url);
            let before = Instant::now();
            let prepared = prepare_before(
                &NetworkTransport::new(),
                packet.clone(),
                None,
                None,
                Some(crate::now_ms() + 40.),
            )
            .await
            .unwrap();
            if stage == "bind" {
                std::thread::sleep(Duration::from_millis(60));
                assert_eq!(Instant::now(), before);
                assert!(prepared.bind(packet).is_err());
            } else {
                let bound = prepared.bind(packet).unwrap();
                assert!(bound.ready());
                let (events, mut replies) = mpsc::unbounded_channel();
                if stage == "scheduled" {
                    bound.dispatch(events);
                    std::thread::sleep(Duration::from_millis(60));
                } else {
                    std::thread::sleep(Duration::from_millis(60));
                    assert!(!bound.ready());
                    bound.dispatch(events);
                }
                assert_eq!(Instant::now(), before);
                assert!(matches!(
                    replies.recv().await,
                    Some(HostEvent::HttpNotSent(_, SendRefusal::Expired))
                ));
            }
            assert!(!server.is_finished());
            server.abort();
            assert!(server.await.unwrap_err().is_cancelled());
        }
    }

    #[tokio::test]
    async fn prepared_route_binds_exact_signed_bytes_before_synchronous_handoff() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/private/order", listener.local_addr().unwrap());
        let transport = NetworkTransport::new();
        let packet = request(&url);
        let prepared = transport
            .prepare_http(packet.clone(), RoutingIntent::Primary)
            .await
            .unwrap();
        let mut signed = packet;
        signed
            .url
            .push_str("?timestamp=123&signature=outbound-sentinel");
        signed
            .headers
            .push(("X-Test-Auth", "outbound-header-sentinel".into()));
        signed.body = Some("{ \"amount\": 1.000, \"id\": 18446744073709551615 }".into());
        let bound = prepared.bind(signed).unwrap();
        assert!(bound.ready());
        // A prepared/bound object has no task which can send. Only dispatch
        // below invokes reqwest::Client::execute.
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut bytes = Vec::new();
            let end = loop {
                let mut next = [0; 1024];
                let n = socket.read(&mut next).await.unwrap();
                assert!(n > 0);
                bytes.extend_from_slice(&next[..n]);
                if let Some(end) = bytes.windows(4).position(|b| b == b"\r\n\r\n") {
                    break end + 4;
                }
            };
            let headers = String::from_utf8(bytes[..end].to_vec()).unwrap();
            let length: usize = headers
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse().unwrap())
                })
                .unwrap();
            while bytes.len() < end + length {
                let mut next = [0; 1024];
                let n = socket.read(&mut next).await.unwrap();
                assert!(n > 0);
                bytes.extend_from_slice(&next[..n]);
            }
            socket
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}")
                .await
                .unwrap();
            String::from_utf8(bytes).unwrap()
        });
        let (events, mut inbox) = mpsc::unbounded_channel();
        let _request_task = bound.dispatch(events);
        let mut body = Vec::new();
        loop {
            match inbox.recv().await.unwrap() {
                HostEvent::HttpStart {
                    request, status, ..
                } => {
                    assert_eq!(request, RequestId(17));
                    assert_eq!(status, 200);
                }
                HostEvent::HttpChunk(_, chunk) => body.extend(chunk),
                HostEvent::HttpEnd(_) => break,
                other => panic!("unexpected request event: {other:?}"),
            }
        }
        assert_eq!(body, b"{}");
        let wire = server.await.unwrap();
        assert!(wire.starts_with(
            "POST /private/order?timestamp=123&signature=outbound-sentinel HTTP/1.1\r\n"
        ));
        assert!(
            wire.to_lowercase()
                .contains("x-test-auth: outbound-header-sentinel\r\n")
        );
        assert!(wire.ends_with("{ \"amount\": 1.000, \"id\": 18446744073709551615 }"));
    }

    #[tokio::test(start_paused = true)]
    async fn stalled_how_upgrade_cannot_outlive_the_request_deadline() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let transport = NetworkTransport::with_routing(
            RoutingPlan {
                http: HttpRoute {
                    mode: HttpRouteMode::How,
                    tunnel_url: Some(format!("ws://{}/tunnel", listener.local_addr().unwrap())),
                    ..HttpRoute::default()
                },
                ..RoutingPlan::default()
            },
            Arc::new(|| Box::pin(async { Ok("fixture-token".into()) })),
        );
        let mut packet = request("https://venue.invalid/private");
        packet.timeout_ms = Some(1_000);
        // A running blocking task stops the paused clock advancing on its own, which would
        // otherwise pass the deadline while the real loopback connection is still opening.
        let (release_clock, held) = std::sync::mpsc::channel::<()>();
        tokio::task::spawn_blocking(move || held.recv_timeout(Duration::from_secs(10)));
        let mut task = tokio::spawn(transport.prepare_http(packet, RoutingIntent::Primary));
        // Receive the whole WebSocket upgrade, but never answer it.
        let upgrade = async {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut bytes = Vec::new();
            while !bytes.ends_with(b"\r\n\r\n") {
                assert!(socket.read_buf(&mut bytes).await.unwrap() > 0);
            }
            assert!(bytes.starts_with(b"GET /tunnel"));
            socket
        };
        let _socket = tokio::select! {
            socket = upgrade => socket,
            ended = &mut task => panic!("preparation ended before the upgrade stalled: {ended:?}"),
        };
        tokio::time::advance(Duration::from_millis(999)).await;
        // `advance` returns before a task it woke has run, so an early expiry needs turns to show.
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
        assert!(!task.is_finished());
        drop(release_clock);
        tokio::time::advance(Duration::from_millis(1)).await;
        let error = task.await.unwrap().unwrap_err();
        assert!(matches!(error, HttpPrepareError::ExpiredWithBudget(_)));
        assert_eq!(
            error.message(),
            "HTTP tunnel readiness timed out (class=orderWrite budget=1000ms elapsed=1000ms)"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn every_class_bounds_preparation_and_reports_the_original_budget() {
        for class in [
            RequestClass::Discovery,
            RequestClass::OrderRead,
            RequestClass::OrderWrite,
            RequestClass::History,
            RequestClass::Read,
        ] {
            let transport = NetworkTransport::with_routing(
                RoutingPlan {
                    http: HttpRoute {
                        authorize: true,
                        ..HttpRoute::default()
                    },
                    ..RoutingPlan::default()
                },
                Arc::new(|| Box::pin(std::future::pending())),
            );
            let mut packet = request("https://venue.invalid/private?signature=secret-sentinel");
            packet.timeout_ms = None;
            let future = transport.prepare_http_classified(packet, RoutingIntent::Primary, class);
            let task = tokio::spawn(future);
            tokio::task::yield_now().await;
            tokio::time::advance(Duration::from_millis(u64::from(class.budget_ms() - 1))).await;
            assert!(!task.is_finished());
            tokio::time::advance(Duration::from_millis(1)).await;
            let error = task.await.unwrap().unwrap_err();
            assert!(matches!(error, HttpPrepareError::ExpiredWithBudget(_)));
            assert_eq!(
                error.message(),
                format!(
                    "HTTP request timed out ({})",
                    class.diagnostic(class.budget_ms(), u128::from(class.budget_ms()))
                )
            );
            assert!(!error.message().contains("secret-sentinel"));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn proxy_token_wait_and_bound_packet_share_the_original_transport_deadline() {
        let (release, wait) = oneshot::channel();
        let wait = Arc::new(std::sync::Mutex::new(Some(wait)));
        let tokens: ProxyTokenProvider = Arc::new(move || {
            let wait = wait.lock().unwrap().take().unwrap();
            Box::pin(async move { wait.await.map_err(|_| "token cancelled".into()) })
        });
        let transport = NetworkTransport::with_routing(
            RoutingPlan {
                http: HttpRoute {
                    authorize: true,
                    ..HttpRoute::default()
                },
                ..RoutingPlan::default()
            },
            tokens,
        );
        let mut packet = request("https://venue.invalid/private");
        packet.timeout_ms = Some(100);
        let preparation = transport.prepare_http(packet.clone(), RoutingIntent::Primary);
        let pending = tokio::spawn(preparation);
        tokio::task::yield_now().await;
        assert!(!pending.is_finished());
        tokio::time::advance(Duration::from_millis(80)).await;
        release.send("proxy-token-sentinel".into()).unwrap();
        let prepared = pending.await.unwrap().unwrap();
        let bound = prepared.bind(packet).unwrap();
        assert!(bound.ready());
        tokio::time::advance(Duration::from_millis(21)).await;
        assert!(!bound.ready()); // neither signing/binding nor claim resets it
    }

    fn proxied(tokens: ProxyTokenProvider) -> NetworkTransport {
        NetworkTransport::with_routing(
            RoutingPlan {
                http: HttpRoute {
                    authorize: true,
                    ..HttpRoute::default()
                },
                ..RoutingPlan::default()
            },
            tokens,
        )
    }

    /// One HTTP exchange: answers `status` with `body`, returning the request head.
    async fn answer_once(
        status: &str,
        body: &'static str,
    ) -> (String, tokio::task::JoinHandle<String>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/private/order", listener.local_addr().unwrap());
        let response = format!(
            "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut bytes = Vec::new();
            while !bytes.windows(4).any(|b| b == b"\r\n\r\n") {
                let mut next = [0; 1024];
                let n = socket.read(&mut next).await.unwrap();
                assert!(n > 0);
                bytes.extend_from_slice(&next[..n]);
            }
            socket.write_all(response.as_bytes()).await.unwrap();
            String::from_utf8(bytes).unwrap()
        });
        (url, server)
    }

    #[tokio::test]
    async fn a_proxied_request_with_no_token_is_refused_not_sent_bare() {
        let transport = proxied(Arc::new(|| Box::pin(async { Ok(String::new()) })));
        let result = transport
            .prepare_http(
                request("https://venue.invalid/private"),
                RoutingIntent::Primary,
            )
            .await;
        let Err(HttpPrepareError::Transport(message)) = result else {
            panic!("{result:?}")
        };
        assert!(
            message.starts_with("Tealstreet proxy authorization missing"),
            "{message}"
        );
    }

    #[tokio::test]
    async fn the_edges_own_refusal_never_reads_as_a_venue_refusal() {
        for (status, body, unforwarded) in [
            ("401 Unauthorized", "Authorization header is missing", true),
            ("403 Forbidden", "Invalid JWT", true),
            (
                "403 Forbidden\r\nX-Ts-Edge-Refusal: 1",
                "login refused",
                true,
            ),
            ("401 Unauthorized", r#"{"message":"Invalid JWT"}"#, false),
            ("403 Forbidden", "Invalid JWT\n", false),
        ] {
            let (url, server) = answer_once(status, body).await;
            let transport = proxied(Arc::new(|| Box::pin(async { Ok("edge-token".to_owned()) })));
            let packet = request(&url);
            let prepared = transport
                .prepare_http(packet.clone(), RoutingIntent::Primary)
                .await
                .unwrap();
            let (events, mut inbox) = mpsc::unbounded_channel();
            let _task = prepared.bind(packet).unwrap().dispatch(events);
            match inbox.recv().await.unwrap() {
                HostEvent::HttpNotSent(request, SendRefusal::ProxyAuthorization) => {
                    assert_eq!(request, RequestId(17));
                    assert!(unforwarded, "{status} {body:?}");
                }
                HostEvent::HttpFailed(request, error) => {
                    assert_eq!(request, RequestId(17));
                    assert!(!unforwarded, "{status} {body:?}");
                    let code = &status[..3];
                    assert!(
                        error.starts_with(&format!(
                            "Tealstreet proxy refused our proxy authorization (HTTP {code}"
                        )),
                        "{error}"
                    );
                }
                other => panic!("{body}: {other:?}"),
            }
            let head = server.await.unwrap().to_lowercase();
            assert!(
                head.contains("authorization: bearer edge-token\r\n"),
                "{head}"
            );
        }
    }

    /// The fleet's route (`PROXY_PRIVATE_URL`) is unauthorized: it admits by network and
    /// forwards every header, so the venue would receive our token.
    #[tokio::test]
    async fn a_fleet_route_sends_no_token_of_ours_and_keeps_the_venues_own_authorization() {
        let fleet = |tokens: ProxyTokenProvider| {
            NetworkTransport::with_routing(
                RoutingPlan {
                    http: HttpRoute {
                        authorize: false,
                        ..HttpRoute::default()
                    },
                    ..RoutingPlan::default()
                },
                tokens,
            )
        };
        for venue_authorization in [None, Some("Bearer venue-jwt")] {
            let (url, server) = answer_once("200 OK", "{}").await;
            let transport = fleet(Arc::new(|| Box::pin(async { Ok("edge-token".to_owned()) })));
            let mut packet = request(&url);
            if let Some(value) = venue_authorization {
                packet.headers.push(("Authorization", value.into()));
            }
            let prepared = transport
                .prepare_http(packet.clone(), RoutingIntent::Primary)
                .await
                .unwrap();
            let (events, mut inbox) = mpsc::unbounded_channel();
            let _task = prepared.bind(packet).unwrap().dispatch(events);
            while !matches!(inbox.recv().await.unwrap(), HostEvent::HttpEnd(_)) {}
            let head = server.await.unwrap().to_lowercase();
            assert!(!head.contains("edge-token"), "{head}");
            match venue_authorization {
                Some(_) => assert!(
                    head.contains("authorization: bearer venue-jwt\r\n"),
                    "{head}"
                ),
                None => assert!(!head.contains("authorization:"), "{head}"),
            }
        }
    }

    #[tokio::test]
    async fn a_venues_own_401_or_403_through_the_proxy_reaches_the_engine_unchanged() {
        for status in ["401 Unauthorized", "403 Forbidden"] {
            venue_refusal_passes_through(status).await;
        }
    }

    /// Only an authorized route's 401 or 403 can be a refusal of our login.
    #[tokio::test]
    async fn an_answer_that_cannot_refuse_our_login_reaches_the_engine_unchanged() {
        for (authorize, status, body) in [
            (false, "401 Unauthorized", "Authorization header is missing"),
            (false, "403 Forbidden", "Invalid JWT"),
            (
                false,
                "403 Forbidden\r\nX-Ts-Edge-Refusal: 1",
                "Invalid JWT",
            ),
            (true, "200 OK\r\nX-Ts-Edge-Refusal: 1", "{}"),
            (true, "403 Forbidden\r\nX-Ts-Edge-Refusal: 0", "{}"),
        ] {
            let (url, _server) = answer_once(status, body).await;
            let transport = NetworkTransport::with_routing(
                RoutingPlan {
                    http: HttpRoute {
                        authorize,
                        ..HttpRoute::default()
                    },
                    ..RoutingPlan::default()
                },
                Arc::new(|| Box::pin(async { Ok("edge-token".to_owned()) })),
            );
            let packet = request(&url);
            let prepared = transport
                .prepare_http(packet.clone(), RoutingIntent::Primary)
                .await
                .unwrap();
            let (events, mut inbox) = mpsc::unbounded_channel();
            let _task = prepared.bind(packet).unwrap().dispatch(events);
            let mut answer = Vec::new();
            loop {
                match inbox.recv().await.unwrap() {
                    HostEvent::HttpStart { status: seen, .. } => {
                        assert_eq!(seen.to_string(), status[..3])
                    }
                    HostEvent::HttpChunk(_, chunk) => answer.extend(chunk),
                    HostEvent::HttpEnd(_) => break,
                    other => panic!("{authorize} {status}: {other:?}"),
                }
            }
            assert_eq!(answer, body.as_bytes(), "{authorize} {status}");
        }
    }

    async fn venue_refusal_passes_through(refusal: &'static str) {
        let venue = r#"{"retCode":10003,"retMsg":"API key is invalid."}"#;
        let (url, _server) = answer_once(refusal, venue).await;
        let transport = proxied(Arc::new(|| Box::pin(async { Ok("edge-token".to_owned()) })));
        let packet = request(&url);
        let prepared = transport
            .prepare_http(packet.clone(), RoutingIntent::Primary)
            .await
            .unwrap();
        let (events, mut inbox) = mpsc::unbounded_channel();
        let _task = prepared.bind(packet).unwrap().dispatch(events);
        let mut body = Vec::new();
        loop {
            match inbox.recv().await.unwrap() {
                HostEvent::HttpStart { status, .. } => {
                    assert_eq!(status.to_string(), refusal[..3])
                }
                HostEvent::HttpChunk(_, chunk) => body.extend(chunk),
                HostEvent::HttpEnd(_) => break,
                other => panic!("unexpected request event: {other:?}"),
            }
        }
        assert_eq!(body, venue.as_bytes());
    }

    #[tokio::test(start_paused = true)]
    async fn hung_proxy_preparation_expires_without_producing_a_dispatchable_resource() {
        let tokens: ProxyTokenProvider = Arc::new(|| Box::pin(std::future::pending()));
        let transport = NetworkTransport::with_routing(
            RoutingPlan {
                http: HttpRoute {
                    authorize: true,
                    ..HttpRoute::default()
                },
                ..RoutingPlan::default()
            },
            tokens,
        );
        let mut packet = request("https://venue.invalid/private");
        packet.timeout_ms = Some(10);
        let result = transport.prepare_http(packet, RoutingIntent::Primary).await;
        assert!(matches!(
            result,
            Err(HttpPrepareError::ExpiredWithBudget(_))
        ));
    }

    #[tokio::test]
    async fn binding_rejects_changed_request_identity_method_route_or_origin() {
        let transport = NetworkTransport::new();
        for change in 0..4 {
            let packet = request("https://venue.invalid/private");
            let prepared = transport
                .prepare_http(packet.clone(), RoutingIntent::Primary)
                .await
                .unwrap();
            let mut changed = packet;
            match change {
                0 => changed.id = RequestId(18),
                1 => changed.method = Method::Get,
                2 => changed.route = Some(RequestRoute::Direct),
                _ => changed.url = "https://other.invalid/private".into(),
            }
            assert!(matches!(
                prepared.bind(changed),
                Err(HttpPrepareError::Invalid(_))
            ));
        }
    }

    #[tokio::test]
    async fn managed_routing_cannot_replace_a_signed_header_or_expose_it_in_debug() {
        let transport = NetworkTransport::with_routing(
            RoutingPlan {
                http: HttpRoute {
                    headers: [("X-Test-Auth".into(), "route-sentinel".into())].into(),
                    ..HttpRoute::default()
                },
                ..RoutingPlan::default()
            },
            Arc::new(|| Box::pin(async { Ok(String::new()) })),
        );
        let mut packet = request("https://venue.invalid/private");
        let prepared = transport
            .prepare_http(packet.clone(), RoutingIntent::Primary)
            .await
            .unwrap();
        assert!(!format!("{prepared:?}").contains("sentinel"));
        packet
            .headers
            .push(("X-Test-Auth", "signed-sentinel".into()));
        assert!(matches!(
            prepared.bind(packet),
            Err(HttpPrepareError::Invalid(_))
        ));

        let transport = NetworkTransport::new();
        let mut packet = request("https://venue.invalid/private");
        let prepared = transport
            .prepare_http(packet.clone(), RoutingIntent::Primary)
            .await
            .unwrap();
        packet
            .headers
            .push(("X-Test-Auth", "signed-sentinel".into()));
        let bound = prepared.bind(packet).unwrap();
        assert!(!format!("{bound:?}").contains("sentinel"));
        assert!(!format!("{bound:?}").contains("venue.invalid"));
    }

    /// Dispatches `packet` and collects its events up to its end or failure.
    async fn exchange(transport: &NetworkTransport, packet: HttpRequest) -> Vec<HostEvent> {
        let bound = transport
            .prepare_http(packet.clone(), RoutingIntent::Primary)
            .await
            .unwrap()
            .bind(packet)
            .unwrap();
        let (events, mut replies) = tokio::sync::mpsc::unbounded_channel();
        bound.dispatch(events);
        let mut seen = Vec::new();
        while let Ok(Some(event)) =
            tokio::time::timeout(Duration::from_secs(3), replies.recv()).await
        {
            let last = matches!(event, HostEvent::HttpEnd(_) | HostEvent::HttpFailed(..));
            seen.push(event);
            if last {
                break;
            }
        }
        seen
    }

    /// Answers one connection per reply, in order, returning each request head.
    async fn answer_each(
        replies: Vec<(&'static str, &'static str, String)>,
    ) -> (String, tokio::task::JoinHandle<Vec<String>>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let mut heads = Vec::new();
            for (status, headers, body) in replies {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut bytes = Vec::new();
                while !bytes.windows(4).any(|b| b == b"\r\n\r\n") {
                    let mut next = [0; 1024];
                    let n = socket.read(&mut next).await.unwrap();
                    assert!(n > 0);
                    bytes.extend_from_slice(&next[..n]);
                }
                let response = format!(
                    "HTTP/1.1 {status}\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                socket.write_all(response.as_bytes()).await.unwrap();
                heads.push(String::from_utf8(bytes).unwrap());
            }
            heads
        });
        (origin, server)
    }

    fn table() -> &'static Table {
        Box::leak(Box::default())
    }

    fn get(url: &str) -> HttpRequest {
        HttpRequest {
            method: Method::Get,
            ..request(url)
        }
    }

    fn banned(ip: &str, until: f64) -> String {
        format!(
            r#"{{"code":-1003,"msg":"Way too many requests; IP({ip}) banned until {until}. Please use the websocket for live updates to avoid bans."}}"#
        )
    }

    fn held_status(events: &[HostEvent]) -> Option<u16> {
        match events.first() {
            Some(HostEvent::HttpStart {
                status, headers, ..
            }) if headers.contains("x-tealstreet-egress-hold: 1") => Some(*status),
            _ => None,
        }
    }

    #[tokio::test]
    async fn a_ban_on_this_hosts_ip_holds_every_accounts_reads_but_never_writes() {
        let bans = table();
        let account = || {
            NetworkTransport::new()
                .with_venue("binance")
                .with_bans(bans)
        };
        let body = banned("203.0.113.9", egress_bans::now_ms() + 5_000.0);
        let (origin, server) = answer_each(vec![("418 I'm a teapot", "", body.clone())]).await;
        let url = format!("{origin}/fapi/v1/klines");
        let first = exchange(&account(), get(&url)).await;
        assert!(
            matches!(first[0], HostEvent::HttpStart { status: 418, .. }),
            "{first:?}"
        );
        server.await.unwrap();

        // Another account on this host: the venue is not asked again (its only
        // connection is spent, so a send would fail), it gets the same refusal.
        let other = account();
        let held = exchange(&other, get(&url)).await;
        let HostEvent::HttpStart {
            status, headers, ..
        } = &held[0]
        else {
            panic!("{held:?}")
        };
        assert_eq!(*status, 418);
        assert!(headers.contains("x-tealstreet-egress-hold: 1"), "{headers}");
        let left: f64 = headers
            .lines()
            .find_map(|line| line.strip_prefix("retry-after: "))
            .unwrap()
            .parse()
            .unwrap();
        assert!((1.0..=5.0).contains(&left), "{left}");
        assert!(matches!(&held[1], HostEvent::HttpChunk(_, bytes) if bytes == body.as_bytes()));
        assert!(matches!(held[2], HostEvent::HttpEnd(_)));

        // A write is always sent: here it reaches the closed listener and fails.
        let write = exchange(&other, request(&url)).await;
        assert!(
            matches!(write.last(), Some(HostEvent::HttpFailed(..))),
            "{write:?}"
        );
    }

    #[tokio::test]
    async fn another_venues_418_records_no_ban() {
        // The shared table is Binance's alone: a 418 or an IP-naming body from any other
        // venue belongs to that venue's own engine and must not hold anyone's reads.
        let bans = table();
        let account = || NetworkTransport::new().with_venue("bybit").with_bans(bans);
        let body = banned("203.0.113.9", egress_bans::now_ms() + 60_000.0);
        let (origin, server) = answer_each(vec![
            ("418 I'm a teapot", "Retry-After: 30\r\n", body),
            ("200 OK", "", "[]".into()),
        ])
        .await;
        let url = format!("{origin}/v5/market/kline");
        exchange(&account(), get(&url)).await;
        let next = exchange(&account(), get(&url)).await;
        assert_eq!(held_status(&next), None, "{next:?}");
        assert!(
            matches!(next[0], HostEvent::HttpStart { status: 200, .. }),
            "{next:?}"
        );
        assert_eq!(server.await.unwrap().len(), 2);
    }

    #[tokio::test]
    async fn only_an_ip_wide_429_holds_another_accounts_read() {
        let orders = r#"{"code":-1015,"msg":"Too many new orders; current limit is 300 orders per TEN_SECONDS."}"#;
        let weight = r#"{"code":-1003,"msg":"Too many requests; current limit of IP(203.0.113.9) is 2400 requests per minute."}"#;
        for (body, holds) in [(orders, false), (weight, true)] {
            let bans = table();
            let account = || {
                NetworkTransport::new()
                    .with_venue("binance")
                    .with_bans(bans)
            };
            let (origin, server) = answer_each(vec![
                ("429 Too Many Requests", "Retry-After: 30\r\n", body.into()),
                ("200 OK", "", "[]".into()),
            ])
            .await;
            let url = format!("{origin}/fapi/v1/klines");
            exchange(&account(), get(&url)).await;
            let next = exchange(&account(), get(&url)).await;
            assert_eq!(held_status(&next), holds.then_some(429), "{body}: {next:?}");
            if holds {
                server.abort();
            } else {
                assert_eq!(server.await.unwrap().len(), 2);
            }
        }
    }

    #[tokio::test]
    async fn a_sapi_limit_is_one_uid_and_holds_no_other_read() {
        let bans = table();
        let account = || {
            NetworkTransport::new()
                .with_venue("binance")
                .with_bans(bans)
        };
        let uid = r#"{"code":-1003,"msg":"Too many requests; current limit of IP(203.0.113.9) UID is 180000 request weight per 1 MINUTE."}"#;
        let (origin, server) = answer_each(vec![
            ("429 Too Many Requests", "Retry-After: 30\r\n", uid.into()),
            ("200 OK", "", "[]".into()),
        ])
        .await;
        exchange(
            &account(),
            get(&format!("{origin}/sapi/v1/capital/config/getall")),
        )
        .await;
        let next = exchange(&account(), get(&format!("{origin}/api/v3/klines"))).await;
        assert_eq!(held_status(&next), None, "{next:?}");
        assert_eq!(server.await.unwrap().len(), 2);
    }

    #[tokio::test]
    async fn a_held_read_with_expired_io_authority_fails_as_that() {
        let bans = table();
        let body = banned("203.0.113.9", egress_bans::now_ms() + 5_000.0);
        let (origin, server) = answer_each(vec![("418 I'm a teapot", "", body)]).await;
        let url = format!("{origin}/fapi/v1/klines");
        exchange(
            &NetworkTransport::new()
                .with_venue("binance")
                .with_bans(bans),
            get(&url),
        )
        .await;
        server.await.unwrap();
        let allowed = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let gate = allowed.clone();
        let account = NetworkTransport::new()
            .with_venue("binance")
            .with_bans(bans)
            .with_io_guard(Arc::new(move || {
                gate.load(std::sync::atomic::Ordering::Acquire)
            }));
        let packet = get(&url);
        let bound = account
            .prepare_http(packet.clone(), RoutingIntent::Primary)
            .await
            .unwrap()
            .bind(packet)
            .unwrap();
        allowed.store(false, std::sync::atomic::Ordering::Release);
        let (events, mut replies) = tokio::sync::mpsc::unbounded_channel();
        bound.dispatch(events);
        let failure = tokio::time::timeout(Duration::from_secs(2), replies.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(
            matches!(
                failure,
                HostEvent::HttpNotSent(_, SendRefusal::AccountAuthority)
            ),
            "{failure:?}"
        );
    }

    /// Hosted Binance goes through the fleet's prefix route: one node's ban is that
    /// node's own, and only several named nodes refusing hold the pool's reads.
    #[tokio::test]
    async fn a_fleet_pool_holds_only_once_several_named_nodes_refuse() {
        let until = egress_bans::now_ms() + 60_000.0;
        let (proxy, server) = answer_each(vec![
            ("418 I'm a teapot", "", banned("10.20.0.3", until)),
            ("200 OK", "", "[]".into()),
            ("418 I'm a teapot", "", banned("10.20.0.4", until)),
            ("418 I'm a teapot", "", banned("10.20.0.5", until)),
        ])
        .await;
        let bans = table();
        let account = || {
            NetworkTransport::with_routing(
                RoutingPlan {
                    http: HttpRoute {
                        prefix: format!("{proxy}/api/exchange_proxy"),
                        ..HttpRoute::default()
                    },
                    ..RoutingPlan::default()
                },
                Arc::new(|| Box::pin(async { Ok(String::new()) })),
            )
            .with_bans(bans)
        };
        let url = "https://fapi.binance.com/fapi/v1/klines?symbol=BTCUSDT";
        let mut statuses = Vec::new();
        for _ in 0..4 {
            let events = exchange(&account(), get(url)).await;
            assert_eq!(held_status(&events), None, "{events:?}");
            statuses.push(match events[0] {
                HostEvent::HttpStart { status, .. } => status,
                _ => panic!("{events:?}"),
            });
        }
        // One banned node: the next read went out and another node served it.
        assert_eq!(statuses, [418, 200, 418, 418]);
        let heads = server.await.unwrap();
        assert!(heads[0].contains("/api/exchange_proxy/https://fapi.binance.com/fapi/v1/klines"));
        let held = exchange(&account(), get(url)).await;
        assert_eq!(held_status(&held), Some(418), "{held:?}");
    }
}
