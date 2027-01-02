//! HTTP routes and the `/account` upgrade. Nothing here logs a URI, header or
//! query string: the proxy token rides in the query.
use crate::accounts::{Registry, now_ms};
use crate::auth::Verifier;
use crate::config::Config;
use crate::out::{OUTBOUND_CAPACITY, Out};
use crate::session::{Close, Identity, Session};
use crate::state::{Log, Metrics};
use crate::user_drain::IdleReleasePurpose;
use axum::Router;
use axum::extract::ws::rejection::WebSocketUpgradeRejection;
use axum::extract::ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade};
use axum::extract::{ConnectInfo, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use serde_json::json;
use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Grace after `exp` before the socket closes, as `PROXY_TOKEN_RECONNECT_GRACE_MS`.
const TOKEN_GRACE: Duration = Duration::from_secs(30);
const KEEPALIVE: Duration = Duration::from_secs(10);
const MAX_MESSAGE_BYTES: usize = 256 * 1024;
/// A peer that stops reading cannot hold its socket: every write has a deadline.
const SEND_TIMEOUT: Duration = Duration::from_secs(10);

pub struct App {
    pub registry: Arc<Registry>,
    pub metrics: Arc<Metrics>,
    pub verifier: Arc<Verifier>,
    pub config: Config,
    pub started: Instant,
    pub public_per_ip: Mutex<HashMap<IpAddr, usize>>,
    /// True once sockets must close: the process is stopping.
    pub closing: tokio::sync::watch::Sender<bool>,
}

/// Inside the 30 s a roll allows, with room for the close frames.
const DRAIN_DEADLINE: Duration = Duration::from_secs(25);
const CLOSE_FRAMES_DEADLINE: Duration = Duration::from_secs(2);

/// SIGTERM: settle every account while browsers can still sign, then close each
/// socket 1001 so its page reconnects to the next process.
pub async fn drain(app: &App) {
    if !app.registry.drain(DRAIN_DEADLINE).await {
        let summary = "drain passed its deadline; orders may rest";
        Log::error(
            summary,
            &crate::telemetry::Report {
                kind: "drain.deadline_passed",
                summary,
                ..Default::default()
            },
        );
    }
    let _ = app.closing.send(true);
    let until = tokio::time::Instant::now() + CLOSE_FRAMES_DEADLINE;
    while app.metrics.snapshot().0 > 0 && tokio::time::Instant::now() < until {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// Break-glass: stop every chase and TWAP, telling each page what stopped, then
/// move every socket. False if some account had not ended by the deadline.
pub async fn drain_now(app: &App) -> bool {
    let settled = app.registry.break_glass(DRAIN_DEADLINE).await;
    if !settled {
        let summary = "break-glass drain passed its deadline; orders may rest";
        Log::error(
            summary,
            &crate::telemetry::Report {
                kind: "drain.break_glass_deadline_passed",
                summary,
                ..Default::default()
            },
        );
    }
    settled
}

pub fn router(app: Arc<App>) -> Router {
    let access = Arc::new(crate::access::Verifier::new(app.config.access.clone()));
    router_with_access(app, access)
}

fn router_with_access(app: Arc<App>, access: Arc<crate::access::Verifier>) -> Router {
    let proof = Arc::new(Proof {
        registry: app.registry.clone(),
        verifier: access,
        limiter: crate::access::Limiter::default(),
        idle_release_ttl: app.config.idle_release_ttl,
        heartbeat_limiter: crate::access::Limiter::router_heartbeats(),
        idle_limiter: crate::access::Limiter::idle_asks(),
    });
    let weak = Arc::downgrade(&app.registry);
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_millis(100));
        loop {
            tick.tick().await;
            let Some(registry) = weak.upgrade() else {
                return;
            };
            registry.park_expired_router_leases();
            registry.router_lease_counts();
        }
    });
    let box_lease = (app.config.box_lease == crate::box_lease::Mode::Shadow).then(|| {
        crate::box_lease::routes(
            Arc::new(crate::box_lease::BoxLease::new(
                app.registry.router_leases.box_id().map(str::to_owned),
            )),
            &app.registry,
            proof.verifier.clone(),
        )
    });
    let served = routes(app, proof);
    match box_lease {
        Some(box_lease) => served.merge(box_lease),
        None => served,
    }
}

fn routes(app: Arc<App>, proof: Arc<Proof>) -> Router {
    let access = proof.verifier.clone();
    Router::new()
        .route(
            "/proof/user-drain",
            post(user_drain_proof).with_state(proof.clone()),
        )
        .route(
            "/proof/user-stop",
            post(user_stop)
                .with_state(proof.clone())
                .layer(axum::extract::DefaultBodyLimit::max(2048)),
        )
        .route(
            "/proof/user-idle-release",
            post(user_idle_release).with_state(proof.clone()),
        )
        .route(
            "/proof/user-automations",
            post(user_automations)
                .with_state(proof.clone())
                .layer(axum::extract::DefaultBodyLimit::max(1024)),
        )
        .route(
            "/proof/live-activity/position",
            post(live_activity_position).with_state(proof.clone()),
        )
        .route(
            "/proof/live-activity/algos",
            post(live_activity_algos)
                .with_state(proof.clone())
                .layer(axum::extract::DefaultBodyLimit::max(2048)),
        )
        .route(
            "/proof/automation/dispatch",
            post(automation_dispatch).with_state(proof.clone()).layer(
                axum::extract::DefaultBodyLimit::max(crate::automation::BODY_MAX),
            ),
        )
        .route(
            "/proof/risk-policy",
            post(risk_policy_notice)
                .with_state(proof.clone())
                .layer(axum::extract::DefaultBodyLimit::max(2048)),
        )
        .route(
            "/lease/router-heartbeat",
            post(router_heartbeat)
                .with_state(proof)
                .layer(axum::extract::DefaultBodyLimit::max(256 * 1024)),
        )
        .route("/metrics", get(metrics))
        .route(
            "/admin/public-topics",
            post(public_topics).layer(axum::extract::DefaultBodyLimit::max(1024)),
        )
        .route("/admin/router-lease/status", post(router_lease_status))
        .route(
            "/admin/router-lease/summary",
            post(router_lease_summary).layer(axum::extract::DefaultBodyLimit::max(1024)),
        )
        .route("/health", get(health).options(preflight))
        .route("/admin/drain", post(admin_drain))
        .route("/admin/undrain", post(admin_undrain))
        .route("/admin/users", post(admin_users))
        .route("/admin/user-drain/start", post(user_drain_start))
        .route("/admin/user-drain/status", post(user_drain_status))
        .route("/admin/user-drain/cancel", post(user_drain_cancel))
        .route("/admin/user-drain/force", post(user_drain_force))
        .route("/capabilities", get(capabilities).options(preflight))
        .route(
            "/account/capabilities",
            get(capabilities).options(preflight),
        )
        .route("/", get(upgrade))
        .route("/account", get(upgrade))
        .layer(axum::extract::DefaultBodyLimit::max(2048))
        .with_state(app)
        .layer(axum::Extension(access))
}

fn cors(mut response: Response) -> Response {
    let headers = response.headers_mut();
    headers.insert("access-control-allow-origin", HeaderValue::from_static("*"));
    headers.insert(
        "access-control-allow-methods",
        HeaderValue::from_static("GET, OPTIONS"),
    );
    headers.insert(
        "access-control-allow-headers",
        HeaderValue::from_static("content-type"),
    );
    response
}

async fn preflight() -> Response {
    cors(StatusCode::NO_CONTENT.into_response())
}

pub(crate) fn delegated_memory_health() -> serde_json::Value {
    crate::delegated_memory::health_detail()
}

async fn health(State(app): State<Arc<App>>) -> Response {
    let (connections, inits, disposes) = app.metrics.snapshot();
    let draining = app.registry.drain_state() != crate::accounts::Drain::Off;
    let (chases, twaps) = app.registry.running_algos();
    let streams = app.registry.hyperliquid_streams();
    let body = json!({
        // A draining box takes no new users: its load balancer pool fails over.
        "ok": !draining,
        "draining": draining,
        "algos": {"chases": chases, "twaps": twaps},
        "runtime": "rust",
        "bootId": app.registry.router_leases.boot_id(),
        "uptime": app.started.elapsed().as_secs(),
        "release": app.config.release,
        "riskPolicyRead": app.registry.policy_reads.state(),
        "region": app.config.region,
        "sharedFeed": app.registry.shared_feeds.state(),
        "connections": connections,
        "accounts": app.registry.account_count(),
        "hyperliquidStreams": {
            "accounts": streams.accounts,
            "perProxy": streams.per_proxy,
            "free": streams.free,
            "refusals": streams.refusals,
        },
        "engineThreads": app.registry.threads().thread_count(),
        "accountStartPanics": app.registry.threads().panics(),
        "inits": inits,
        "disposes": disposes,
        "typedOutcomes": crate::audit::typed_outcomes(),
        "delegatedMemory": delegated_memory_health(),
        "delegatedSleep": app.registry.sleep_counts(),
    });
    let status = if draining {
        StatusCode::SERVICE_UNAVAILABLE
    } else {
        StatusCode::OK
    };
    let mut response = cors((status, axum::Json(body)).into_response());
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

/// Prometheus text for the agent on this box alone: counts, never an identity.
async fn metrics(
    State(app): State<Arc<App>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
) -> Response {
    if !admin_peer(&headers, peer) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let text =
        app.registry.policy_reads.metrics(&app.registry) + &app.registry.shared_feeds.metrics();
    let kind = [(header::CONTENT_TYPE, "text/plain; version=0.0.4")];
    (kind, text).into_response()
}

/// Headers an edge or proxy adds. cloudflared dials this port from loopback, so a
/// loopback peer alone does not prove the operator is on the box.
const FORWARDED_HEADERS: [&str; 6] = [
    "cf-connecting-ip",
    "cf-ray",
    "cdn-loop",
    "x-forwarded-for",
    "x-real-ip",
    "forwarded",
];

/// Admin routes answer only a peer on this box (loopback, or the Docker bridge the
/// published port arrives through) whose request no proxy forwarded.
pub fn admin_peer(headers: &HeaderMap, peer: SocketAddr) -> bool {
    let on_box = match peer.ip().to_canonical() {
        std::net::IpAddr::V4(ip) => ip.is_loopback() || ip.is_private(),
        std::net::IpAddr::V6(ip) => ip.is_loopback() || ip.is_unique_local(),
    };
    on_box
        && !FORWARDED_HEADERS
            .iter()
            .any(|name| headers.contains_key(*name))
}

#[derive(Deserialize)]
struct DrainQuery {
    now: Option<String>,
}

fn drain_status(app: &App) -> serde_json::Value {
    let (chases, twaps) = app.registry.running_algos();
    let drain = match app.registry.drain_state() {
        crate::accounts::Drain::Off => "off",
        crate::accounts::Drain::Waiting => "waiting",
        crate::accounts::Drain::Now => "now",
    };
    json!({"drain": drain, "algos": {"chases": chases, "twaps": twaps}})
}

/// `POST /admin/drain` starts a drain; `?now=1` is break-glass.
async fn admin_drain(
    State(app): State<Arc<App>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Query(query): Query<DrainQuery>,
) -> Response {
    if !admin_peer(&headers, peer) {
        return (StatusCode::FORBIDDEN, "admin routes are local only").into_response();
    }
    if query.now.as_deref() == Some("1") {
        Log::info("admin: break-glass drain");
        let settled = drain_now(&app).await;
        let mut body = drain_status(&app);
        body["settled"] = settled.into();
        return axum::Json(body).into_response();
    }
    Log::info("admin: drain");
    app.registry.start_drain();
    axum::Json(drain_status(&app)).into_response()
}

/// `POST /admin/undrain` ends a drain that did not end in a restart.
async fn admin_undrain(
    State(app): State<Arc<App>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
) -> Response {
    if !admin_peer(&headers, peer) {
        return (StatusCode::FORBIDDEN, "admin routes are local only").into_response();
    }
    if *app.closing.borrow() {
        return (StatusCode::CONFLICT, "the process is stopping").into_response();
    }
    Log::info("admin: undrain");
    app.registry.undrain();
    axum::Json(drain_status(&app)).into_response()
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct UserDrainRequest {
    user_id: String,
    drain_id: Option<String>,
    cap_ms: Option<u64>,
    #[serde(default)]
    protect_residents: bool,
    #[serde(default, deserialize_with = "deserialize_rebalance_attempt")]
    rebalance_attempt: Option<crate::user_drain::RebalanceAttempt>,
}

struct Proof {
    registry: Arc<Registry>,
    verifier: Arc<crate::access::Verifier>,
    limiter: crate::access::Limiter,
    heartbeat_limiter: crate::access::Limiter,
    /// `return-home` asks: the router sends one for each idle user, so they must not use up
    /// the budget of proofs a connecting user waits for.
    idle_limiter: crate::access::Limiter,
    idle_release_ttl: Duration,
}

impl Proof {
    async fn authorize(&self, headers: &HeaderMap, peer: SocketAddr) -> Result<(), StatusCode> {
        self.authorize_within(&self.limiter, headers, peer).await
    }

    async fn authorize_within(
        &self,
        limiter: &crate::access::Limiter,
        headers: &HeaderMap,
        peer: SocketAddr,
    ) -> Result<(), StatusCode> {
        if !limiter.allow(peer.ip()) {
            return Err(StatusCode::TOO_MANY_REQUESTS);
        }
        self.access(headers).await
    }

    async fn access(&self, headers: &HeaderMap) -> Result<(), StatusCode> {
        let token = headers
            .get("Cf-Access-Jwt-Assertion")
            .and_then(|token| token.to_str().ok())
            .ok_or(StatusCode::FORBIDDEN)?;
        if !self.verifier.verify(token).await {
            return Err(StatusCode::FORBIDDEN);
        }
        Ok(())
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct IdleReleaseRequest {
    user_id: String,
    request_id: String,
    #[serde(default)]
    purpose: IdleReleasePurpose,
    /// The process the router means. Another one refuses, and releases nothing.
    expected_boot_id: Option<String>,
}

fn idle_request(body: &[u8]) -> Result<IdleReleaseRequest, StatusCode> {
    let request: IdleReleaseRequest =
        serde_json::from_slice(body).map_err(|_| StatusCode::BAD_REQUEST)?;
    let uuid = request.request_id.as_bytes();
    if body.len() > 2048
        || request.user_id.is_empty()
        || request.user_id.len() > 512
        || request.user_id.chars().any(char::is_control)
        || uuid.len() != 36
        || !uuid.iter().enumerate().all(|(i, c)| {
            if matches!(i, 8 | 13 | 18 | 23) {
                *c == b'-'
            } else {
                c.is_ascii_hexdigit()
            }
        })
    {
        return Err(StatusCode::BAD_REQUEST);
    }
    Ok(request)
}

/// The router's word that a user's webhooks or alert commands changed (TEAL-1581).
async fn user_automations(
    State(proof): State<Arc<Proof>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    if let Err(status) = proof.authorize(&headers, peer).await {
        return status.into_response();
    }
    match serde_json::from_slice::<crate::user_automations::Notice>(&body) {
        Ok(notice) if !notice.user_id.is_empty() => {
            axum::Json(proof.registry.user_automations.notice(&notice)).into_response()
        }
        _ => StatusCode::BAD_REQUEST.into_response(),
    }
}

async fn user_idle_release(
    State(proof): State<Arc<Proof>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    // Read first only to pick the budget; nothing is answered from it before the identity check.
    let request = idle_request(&body);
    let limiter = match &request {
        Ok(request) if request.purpose == IdleReleasePurpose::ReturnHome => &proof.idle_limiter,
        _ => &proof.limiter,
    };
    if let Err(status) = proof.authorize_within(limiter, &headers, peer).await {
        return status.into_response();
    }
    let request = match request {
        Ok(request) => request,
        Err(status) => return status.into_response(),
    };
    let other_process = request
        .expected_boot_id
        .as_deref()
        .is_some_and(|expected| expected != crate::state::boot_id());
    let answer = match request.purpose {
        _ if other_process => Err(crate::user_drain::IdleReleaseError::Refused(json!({
            "released": false,
            "reason": "boot-changed",
            "checkedAt": now_ms(),
        }))),
        IdleReleasePurpose::Recovery => proof.registry.user_drains.idle_release(
            &request.user_id,
            &request.request_id,
            proof.idle_release_ttl,
        ),
        IdleReleasePurpose::ReturnHome => proof.registry.return_home_release(
            &request.user_id,
            &request.request_id,
            proof.idle_release_ttl,
        ),
    };
    let (status, body) = match answer {
        Ok(proof) => (StatusCode::OK, proof),
        Err(crate::user_drain::IdleReleaseError::Refused(refusal)) => {
            (StatusCode::CONFLICT, refusal)
        }
        Err(crate::user_drain::IdleReleaseError::Capacity) => {
            return StatusCode::TOO_MANY_REQUESTS.into_response();
        }
    };
    let mut response = (status, axum::Json(body)).into_response();
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ProofRequest {
    user_id: String,
    drain_id: String,
}

async fn user_drain_proof(
    State(proof): State<Arc<Proof>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    if let Err(status) = proof.authorize(&headers, peer).await {
        return status.into_response();
    }
    let Ok(request) = serde_json::from_slice::<ProofRequest>(&body) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    if request.user_id.len() > 512 || request.drain_id.len() > 128 {
        return StatusCode::BAD_REQUEST.into_response();
    }
    let mut response = axum::Json(
        proof
            .registry
            .user_drains
            .proof(&request.user_id, &request.drain_id),
    )
    .into_response();
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

/// The router's word that a user's risk policy changes. 404 where this server does not read it
/// (`risk_policy_read::URL_ENV` unset), as on one that does not know the route.
async fn risk_policy_notice(
    State(proof): State<Arc<Proof>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    if let Err(status) = proof.authorize(&headers, peer).await {
        return status.into_response();
    }
    let reads = &proof.registry.policy_reads;
    if !reads.on() {
        return StatusCode::NOT_FOUND.into_response();
    }
    let notice = serde_json::from_slice::<crate::risk_policy_read::Notice>(&body).ok();
    let Some(notice) = notice.filter(|notice| (1..=512).contains(&notice.user_id.len())) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let mut response = axum::Json(reads.notice(&proof.registry, &notice).await).into_response();
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct UserStopRequest {
    user_id: String,
}

async fn user_stop(
    State(proof): State<Arc<Proof>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    if let Err(status) = proof.authorize(&headers, peer).await {
        return status.into_response();
    }
    let request = match serde_json::from_slice::<UserStopRequest>(&body) {
        Ok(request) if !request.user_id.is_empty() && request.user_id.len() <= 512 => request,
        _ => return StatusCode::BAD_REQUEST.into_response(),
    };
    let Some(task) = proof.registry.stop_user(&request.user_id) else {
        return StatusCode::CONFLICT.into_response();
    };
    let stopped = task.await.unwrap_or(false);
    Log::info(&format!(
        "user stop user_tag={} stopped={stopped}",
        crate::accounts::user_tag(&request.user_id)
    ));
    let mut response = axum::Json(json!({ "stopped": stopped })).into_response();
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct LivePositionRequest {
    #[serde(default)]
    kind: Option<String>,
    #[serde(default)]
    job_id: Option<String>,
    #[serde(default)]
    algo_type: Option<String>,
    user_id: String,
    exchange: String,
    account_name: String,
    symbol: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct LiveAlgosRequest {
    user_id: String,
}

async fn live_activity_algos(
    State(proof): State<Arc<Proof>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    if let Err(status) = proof.authorize(&headers, peer).await {
        return status.into_response();
    }
    let Ok(request) = serde_json::from_slice::<LiveAlgosRequest>(&body) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    if request.user_id.is_empty()
        || request.user_id.len() > 512
        || request.user_id.chars().any(char::is_control)
    {
        return StatusCode::BAD_REQUEST.into_response();
    }
    let answer = crate::live_algos::read(proof.registry.clone(), request.user_id).await;
    let mut response = axum::Json(answer).into_response();
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

/// The router DO's signed automation dispatch (REALTIME_EVENTS_v1 §13.2b, TEAL-656). Access
/// alone is not enough: the envelope must carry the router's own Ed25519 signature. The work
/// runs to completion even if the router's fetch disconnects. Its rate is each signed owner's
/// own (`automation_lanes`), not the `/proof/*` budget the router's one address shares.
async fn automation_dispatch(
    State(proof): State<Arc<Proof>>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    dispatch_with(proof, headers, body, crate::automation::dispatch_key()).await
}

async fn dispatch_with(
    proof: Arc<Proof>,
    headers: HeaderMap,
    body: axum::body::Bytes,
    key: Option<[u8; 32]>,
) -> Response {
    if let Err(status) = proof.access(&headers).await {
        return status.into_response();
    }
    let registry = proof.registry.clone();
    let task = tokio::spawn(async move {
        crate::automation::run(registry, key, &body, crate::accounts::now_ms()).await
    });
    let (status, answer) = match task.await {
        Ok(answered) => answered,
        Err(_) => (500, serde_json::json!({"reason": "unknown"})),
    };
    let mut response = (
        StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
        axum::Json(answer),
    )
        .into_response();
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

/// How long the account's engine thread may take to answer the read.
const LIVE_POSITION_READ: Duration = Duration::from_millis(1000);

/// One user's DELEGATED position on one symbol, for the router's Live Activity
/// read (TEAL-267/268). Access-checked like every `/proof/*` route; the router
/// asks only the user's owner boxes. Logs nothing about the user or position.
async fn live_activity_position(
    State(proof): State<Arc<Proof>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    if let Err(status) = proof.authorize(&headers, peer).await {
        return status.into_response();
    }
    let Ok(request) = serde_json::from_slice::<LivePositionRequest>(&body) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    if request.user_id.is_empty()
        || request.user_id.len() > 512
        || request.exchange.is_empty()
        || request.exchange.len() > 32
        || request.account_name.is_empty()
        // Characters, as the router and news-gateway count an account name.
        || request.account_name.chars().count() > 128
        || request.symbol.is_empty()
        || request.symbol.len() > 64
    {
        return StatusCode::BAD_REQUEST.into_response();
    }
    if request.kind.as_deref() == Some("algo") {
        let (Some(job), Some(kind)) = (&request.job_id, &request.algo_type) else {
            return StatusCode::BAD_REQUEST.into_response();
        };
        if job.is_empty() || job.len() > 128 || !matches!(kind.as_str(), "twap" | "chaser" | "exec")
        {
            return StatusCode::BAD_REQUEST.into_response();
        }
        let unavailable = serde_json::json!({"status":"unavailable"});
        let answer =
            proof
                .registry
                .hosted_by_label(&request.user_id, &request.exchange, &request.account_name)
                .and_then(|account| {
                    let answer = account.running.algo_snapshots.lock().ok()?.read(
                        job,
                        &request.symbol,
                        kind,
                    );
                    let same = proof.registry.hosted_by_label(
                        &request.user_id,
                        &request.exchange,
                        &request.account_name,
                    )?;
                    std::sync::Arc::ptr_eq(&account, &same).then_some(answer)
                })
                .unwrap_or(unavailable);
        let mut response = axum::Json(answer).into_response();
        response
            .headers_mut()
            .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
        return response;
    }
    if request
        .kind
        .as_deref()
        .is_some_and(|kind| kind != "position")
        || request.job_id.is_some()
        || request.algo_type.is_some()
    {
        return StatusCode::BAD_REQUEST.into_response();
    }
    let answer = match proof.registry.delegated_by_label(
        &request.user_id,
        &request.exchange,
        &request.account_name,
    ) {
        None => crate::live_position::LivePosition::Unavailable,
        Some(account) => {
            let registry = proof.registry.clone();
            let handle = account.handle.clone();
            let read = handle.read(move |store| {
                let LivePositionRequest {
                    user_id,
                    exchange,
                    account_name,
                    symbol,
                    ..
                } = request;
                crate::live_position::read_resolved(
                    &registry,
                    &account,
                    (&user_id, &exchange, &account_name),
                    store,
                    &symbol,
                )
            });
            match tokio::time::timeout(LIVE_POSITION_READ, read).await {
                Ok(Some(answer)) => answer,
                _ => crate::live_position::LivePosition::Unavailable,
            }
        }
    };
    let mut response = axum::Json(answer.to_json()).into_response();
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

async fn router_heartbeat(
    State(proof): State<Arc<Proof>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    let refuse = |status: StatusCode| {
        if proof.heartbeat_limiter.allow(peer.ip()) {
            status
        } else {
            StatusCode::TOO_MANY_REQUESTS
        }
        .into_response()
    };
    let Some(token) = headers
        .get("Cf-Access-Jwt-Assertion")
        .and_then(|v| v.to_str().ok())
    else {
        return refuse(StatusCode::FORBIDDEN);
    };
    if !proof.verifier.verify(token).await {
        return refuse(StatusCode::FORBIDDEN);
    }
    let Ok(heartbeat) = serde_json::from_slice::<crate::router_lease::Heartbeat>(&body) else {
        return refuse(StatusCode::BAD_REQUEST);
    };
    match proof.registry.router_leases.accept_budgeted(&heartbeat) {
        Ok(mut ack) => {
            // The reply names no user, so only a one-user heartbeat can carry them.
            if let [assertion] = heartbeat.users.as_slice() {
                ack.open_addresses = proof.registry.partner_accounts.open(&assertion.user_id);
            }
            let mut response = axum::Json(ack).into_response();
            response
                .headers_mut()
                .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
            response
        }
        Err(crate::router_lease::HeartbeatError::Invalid(_)) => refuse(StatusCode::BAD_REQUEST),
        Err(crate::router_lease::HeartbeatError::RateLimited) => {
            StatusCode::TOO_MANY_REQUESTS.into_response()
        }
    }
}

async fn public_topics(
    State(app): State<Arc<App>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    if !admin_peer(&headers, peer) {
        return StatusCode::FORBIDDEN.into_response();
    }
    if !body.is_empty()
        && !serde_json::from_slice::<HashMap<String, serde::de::IgnoredAny>>(&body)
            .is_ok_and(|fields| fields.is_empty())
    {
        return StatusCode::BAD_REQUEST.into_response();
    }
    let summary = app.registry.public_topics.snapshot();
    let mut response = axum::Json(summary).into_response();
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

async fn router_lease_summary(
    State(app): State<Arc<App>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    if !admin_peer(&headers, peer) {
        return StatusCode::FORBIDDEN.into_response();
    }
    if !body.is_empty()
        && !serde_json::from_slice::<HashMap<String, serde::de::IgnoredAny>>(&body)
            .is_ok_and(|fields| fields.is_empty())
    {
        return StatusCode::BAD_REQUEST.into_response();
    }
    let counts = app.registry.router_lease_counts();
    let summary = app.registry.router_leases.summary(counts);
    let mut response = axum::Json(summary).into_response();
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

async fn router_lease_status(
    State(app): State<Arc<App>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    if !admin_peer(&headers, peer) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let request = match user_request(&body) {
        Ok(request) => request,
        Err(status) => return status.into_response(),
    };
    let Some(user) = app.registry.router_leases.lookup(&request.user_id) else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let mut status = serde_json::to_value(user.status()).unwrap();
    status["userTag"] = crate::accounts::user_tag(&request.user_id).into();
    status["routerBoxId"] = serde_json::json!(app.registry.router_leases.box_id());
    axum::Json(status).into_response()
}

fn deserialize_rebalance_attempt<'de, D>(
    deserializer: D,
) -> Result<Option<crate::user_drain::RebalanceAttempt>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use crate::user_drain::RebalanceAttempt;
    use serde::de::{MapAccess, Visitor, value::MapAccessDeserializer};

    struct AttemptObject;

    impl<'de> Visitor<'de> for AttemptObject {
        type Value = RebalanceAttempt;

        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("a rebalance attempt object")
        }

        fn visit_map<M: MapAccess<'de>>(self, map: M) -> Result<Self::Value, M::Error> {
            RebalanceAttempt::deserialize(MapAccessDeserializer::new(map))
        }
    }

    let attempt = deserializer.deserialize_map(AttemptObject)?;
    if [&attempt.boot_id, &attempt.start_token, &attempt.attempt_id]
        .iter()
        .any(|id| {
            id.is_empty()
                || id.len() > 64
                || !id
                    .bytes()
                    .all(|byte| byte.is_ascii_hexdigit() || byte == b'-')
        })
    {
        return Err(serde::de::Error::custom(
            "invalid rebalance attempt identifier",
        ));
    }
    Ok(Some(attempt))
}

fn user_request(body: &[u8]) -> Result<UserDrainRequest, StatusCode> {
    if body.len() > 2048 {
        return Err(StatusCode::BAD_REQUEST);
    }
    let request: UserDrainRequest =
        serde_json::from_slice(body).map_err(|_| StatusCode::BAD_REQUEST)?;
    if request.user_id.is_empty()
        || request.user_id.len() > 512
        || request.user_id.chars().any(char::is_control)
        || request
            .drain_id
            .as_ref()
            .is_some_and(|id| id.is_empty() || id.len() > 64 || !id.is_ascii())
    {
        return Err(StatusCode::BAD_REQUEST);
    }
    Ok(request)
}

async fn admin_users(
    State(app): State<Arc<App>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
) -> Response {
    if !admin_peer(&headers, peer) {
        return StatusCode::FORBIDDEN.into_response();
    }
    match app.registry.user_drains.list() {
        Ok(mut users) => {
            users["rebalanceStartV1"] = true.into();
            users["rebalanceRefusalSpendsToken"] = true.into();
            users["bootId"] = app.registry.router_leases.boot_id().into();
            axum::Json(users).into_response()
        }
        Err(message) => (
            StatusCode::SERVICE_UNAVAILABLE,
            axum::Json(json!({"error":message})),
        )
            .into_response(),
    }
}

async fn user_drain_start(
    State(app): State<Arc<App>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    if !admin_peer(&headers, peer) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let request = match user_request(&body) {
        Ok(request) => request,
        Err(status) => return status.into_response(),
    };
    user_admin_action(app, request, "start").await
}

async fn user_drain_status(
    State(app): State<Arc<App>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    if !admin_peer(&headers, peer) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let request = match user_request(&body) {
        Ok(request) => request,
        Err(status) => return status.into_response(),
    };
    user_admin_action(app, request, "status").await
}

async fn user_drain_cancel(
    State(app): State<Arc<App>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    if !admin_peer(&headers, peer) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let request = match user_request(&body) {
        Ok(request) => request,
        Err(status) => return status.into_response(),
    };
    user_admin_action(app, request, "cancel").await
}

async fn user_drain_force(
    State(app): State<Arc<App>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    if !admin_peer(&headers, peer) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let request = match user_request(&body) {
        Ok(request) => request,
        Err(status) => return status.into_response(),
    };
    user_admin_action(app, request, "force").await
}

async fn user_admin_action(app: Arc<App>, request: UserDrainRequest, action: &str) -> Response {
    let user = request.user_id.as_str();
    if request.rebalance_attempt.is_some() && (action != "start" || request.drain_id.is_some()) {
        return StatusCode::BAD_REQUEST.into_response();
    }
    match action {
        "start" => {
            if *app.closing.borrow() {
                return StatusCode::CONFLICT.into_response();
            }
            let cap = request.cap_ms.unwrap_or(crate::user_drain::DEFAULT_CAP_MS);
            if !(1..=crate::user_drain::MAX_CAP_MS).contains(&cap) {
                return StatusCode::BAD_REQUEST.into_response();
            }
            Log::info(&format!(
                "admin user drain start user_tag={}",
                crate::accounts::user_tag(user)
            ));
            let guarded = if let Some(attempt) = request.rebalance_attempt {
                app.registry.start_rebalance_user_drain(
                    user,
                    cap,
                    request.protect_residents,
                    attempt,
                )
            } else if request.protect_residents {
                app.registry.start_protected_user_drain(user, cap)
            } else {
                return axum::Json(app.registry.start_user_drain(user, cap)).into_response();
            };
            match guarded {
                Ok(status) => axum::Json(status).into_response(),
                Err(reason) => (
                    StatusCode::CONFLICT,
                    axum::Json(json!({"released":false,"reason":reason})),
                )
                    .into_response(),
            }
        }
        "cancel" => {
            if *app.closing.borrow()
                || !request
                    .drain_id
                    .as_deref()
                    .is_some_and(|id| app.registry.user_drains.cancel(user, id))
            {
                return StatusCode::CONFLICT.into_response();
            }
            Log::info(&format!(
                "admin user drain cancel user_tag={}",
                crate::accounts::user_tag(user)
            ));
            axum::Json(app.registry.user_drains.status(user)).into_response()
        }
        "force" => {
            let Some(task) = request
                .drain_id
                .as_deref()
                .and_then(|id| app.registry.force_user_drain(user, id))
            else {
                return StatusCode::CONFLICT.into_response();
            };
            Log::info(&format!(
                "admin user drain force user_tag={}",
                crate::accounts::user_tag(user)
            ));
            let settled = task.await.unwrap_or(false);
            let mut status = app.registry.user_drains.status(user);
            status["settled"] = settled.into();
            axum::Json(status).into_response()
        }
        _ => axum::Json(app.registry.user_drains.status(user)).into_response(),
    }
}

pub fn capabilities_json() -> serde_json::Value {
    capabilities_json_for(None)
}

/// Hosts select the joined account's venue; this grants no account admission.
pub fn capabilities_json_for(venue: Option<&str>) -> serde_json::Value {
    json!({
        "service": "exchange-server",
        "version": 1,
        "runtime": "rust",
        "transports": {"accountWorkerWebSocket": {
            "edgePath": "/account",
            "rawPath": "/",
            "auth": "Tealstreet proxy JWT in the proxyToken query parameter",
            "privateSigning": "browser remote signer for COSIGNED; keys enter only in DELEGATED, memory-only",
            "delegatedOrderFramesV1": crate::order_contract::runtime_enabled(),
            "delegatedOrderActionsV1": crate::order_contract::runtime_enabled(),
            "delegatedFullWriteActionsV1": crate::order_contract::runtime_enabled(),
            // The typed `grid:*` ops, not whether one may start: that is asked when it does.
            "delegatedGridV1": crate::order_contract::runtime_enabled(),
            "delegatedActivationScopeV1": crate::order_contract::action_capabilities(venue),
            "delegatedVenueV1": venue,
        }},
        "publicData": {"unauthenticated": {
            "exchange": crate::accounts::PUBLIC_EXCHANGE,
            "accountName": crate::accounts::PUBLIC_ACCOUNT,
            "operations": ["sendSnapshot", "subscribeOHLCV", "subscribeOrderBook", "unsubscribeOHLCV", "unsubscribeOrderBook"],
        }},
        "storeData": "SCXF frames in msg op 'frame'",
    })
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CapabilitiesQuery {
    exchange_name: Option<String>,
}

async fn capabilities(Query(query): Query<CapabilitiesQuery>) -> Response {
    cors(axum::Json(capabilities_json_for(query.exchange_name.as_deref())).into_response())
}

#[derive(Deserialize)]
struct UpgradeQuery {
    #[serde(rename = "proxyToken")]
    proxy_token: Option<String>,
    token: Option<String>,
    resume: Option<String>,
    resumable: Option<String>,
}

/// Cloudflare's published edge ranges (cloudflare.com/ips). Only a peer inside
/// them may name the client with `cf-connecting-ip`; anyone else is the client.
const CLOUDFLARE: [&str; 22] = [
    "173.245.48.0/20",
    "103.21.244.0/22",
    "103.22.200.0/22",
    "103.31.4.0/22",
    "141.101.64.0/18",
    "108.162.192.0/18",
    "190.93.240.0/20",
    "188.114.96.0/20",
    "197.234.240.0/22",
    "198.41.128.0/17",
    "162.158.0.0/15",
    "104.16.0.0/13",
    "104.24.0.0/14",
    "172.64.0.0/13",
    "131.0.72.0/22",
    "2400:cb00::/32",
    "2606:4700::/32",
    "2803:f800::/32",
    "2405:b500::/32",
    "2405:8100::/32",
    "2a06:98c0::/29",
    "2c0f:f248::/32",
];

fn in_cidr(ip: IpAddr, cidr: &str) -> bool {
    let Some((base, bits)) = cidr.split_once('/') else {
        return false;
    };
    let (Ok(base), Ok(bits)) = (base.parse::<IpAddr>(), bits.parse::<u32>()) else {
        return false;
    };
    match (ip, base) {
        (IpAddr::V4(ip), IpAddr::V4(base)) => {
            let mask = u32::MAX.checked_shl(32 - bits).unwrap_or(0);
            u32::from(ip) & mask == u32::from(base) & mask
        }
        (IpAddr::V6(ip), IpAddr::V6(base)) => {
            let mask = u128::MAX.checked_shl(128 - bits).unwrap_or(0);
            u128::from(ip) & mask == u128::from(base) & mask
        }
        _ => false,
    }
}

/// The client address: `cf-connecting-ip` only from a Cloudflare edge peer.
pub fn client_ip(headers: &HeaderMap, peer: SocketAddr) -> IpAddr {
    // A dual-stack listener reports IPv4 peers as ::ffff:a.b.c.d.
    let peer_ip = peer.ip().to_canonical();
    let from_edge = CLOUDFLARE.iter().any(|cidr| in_cidr(peer_ip, cidr));
    headers
        .get("cf-connecting-ip")
        .filter(|_| from_edge)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().parse().ok())
        .unwrap_or(peer_ip)
}

/// A header only the router sets, and only its own identity makes believable.
async fn trusted_header<'a>(
    verifier: &crate::access::Verifier,
    headers: &'a HeaderMap,
    name: &str,
) -> Option<&'a str> {
    let raw = headers.get(name)?.to_str().ok()?;
    let jwt = headers.get("Cf-Access-Jwt-Assertion")?.to_str().ok()?;
    verifier.verify(jwt).await.then_some(raw)
}

async fn trusted_interruption(
    verifier: &crate::access::Verifier,
    headers: &HeaderMap,
) -> Option<crate::interruption::Marker> {
    let raw = trusted_header(verifier, headers, "X-Tealstreet-Interrupted").await?;
    crate::interruption::Marker::parse(raw, now_ms())
}

/// Flowstack's sockets may take one in this many of the box's connections.
const FLOWSTACK_CONNECTION_SHARE: usize = 8;

fn flowstack_share_full() -> Response {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        "Too many Flowstack connections",
    )
        .into_response()
}

/// A browser cannot read a 401 on an upgrade, so this opens the socket only to close it with the
/// reason. It never becomes a session, and while it lasts it counts as a Flowstack connection.
fn refuse_flowstack(app: Arc<App>, upgrade: WebSocketUpgrade) -> Response {
    let Ok(share) = app.registry.open_flowstack_socket(
        crate::auth::FLOWSTACK_USER_PREFIX,
        app.config.max_connections / FLOWSTACK_CONNECTION_SHARE,
    ) else {
        return flowstack_share_full();
    };
    upgrade.on_upgrade(move |mut socket| async move {
        app.metrics.connections.fetch_add(1, Ordering::Relaxed);
        let _ = tokio::time::timeout(
            SEND_TIMEOUT,
            socket.send(Message::Close(Some(CloseFrame {
                code: 1008,
                reason: crate::auth::TOKEN_REFUSED.into(),
            }))),
        )
        .await;
        drop(socket);
        app.metrics.connections.fetch_sub(1, Ordering::Relaxed);
        drop(share);
    })
}

async fn upgrade(
    State(app): State<Arc<App>>,
    axum::Extension(access): axum::Extension<Arc<crate::access::Verifier>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Query(query): Query<UpgradeQuery>,
    upgrade: Result<WebSocketUpgrade, WebSocketUpgradeRejection>,
) -> Response {
    let Ok(upgrade) = upgrade else {
        return (StatusCode::UPGRADE_REQUIRED, "Expected WebSocket").into_response();
    };
    if app.metrics.connections.load(Ordering::Relaxed) >= app.config.max_connections {
        return (StatusCode::SERVICE_UNAVAILABLE, "Too many connections").into_response();
    }
    let token = query
        .proxy_token
        .filter(|token| !token.is_empty())
        .or(query.token.filter(|token| !token.is_empty()));
    let identity = match token {
        Some(token) => {
            // A resume re-verifies here too: an expired token never takes a session back.
            let Some(verified) = app.verifier.verify(&token, now_ms()) else {
                // Tealstreet's own clients read an open socket as signed in, so theirs stays a 401.
                if crate::auth::names_flowstack(&token) {
                    return refuse_flowstack(app, upgrade);
                }
                return (
                    StatusCode::UNAUTHORIZED,
                    "Valid Tealstreet proxy token required",
                )
                    .into_response();
            };
            Identity {
                user: Some(verified.user_id),
                chat_handle: verified.chat_handle,
                token: Some((token, verified.expires_at_ms)),
                resume_from: query.resume,
                resumable: query.resumable.as_deref() == Some("1"),
                builder_fee_exempt: verified.builder_fee_exempt,
                blofin_broker_id: verified.blofin_broker_id,
            }
        }
        None => Identity {
            user: None,
            chat_handle: None,
            token: None,
            resume_from: None,
            resumable: false,
            builder_fee_exempt: false,
            blofin_broker_id: None,
        },
    };
    let Ok(flowstack_socket) = app.registry.open_flowstack_socket(
        identity.user.as_deref().unwrap_or_default(),
        app.config.max_connections / FLOWSTACK_CONNECTION_SHARE,
    ) else {
        return flowstack_share_full();
    };
    let pending_socket = match identity
        .user
        .as_deref()
        .map(|user| app.registry.user_drains.reserve_socket(user))
        .transpose()
    {
        Ok(reservation) => reservation,
        Err(()) => {
            return upgrade.on_upgrade(|mut socket| async move {
                let _ = tokio::time::timeout(
                    SEND_TIMEOUT,
                    socket.send(Message::Close(Some(CloseFrame {
                        code: crate::session::MOVED_CODE,
                        reason: crate::session::MOVED_REASON.into(),
                    }))),
                )
                .await;
            });
        }
    };
    if let Some(user) = &identity.user
        && app.registry.policy_reads.on()
    {
        let name = crate::risk_policy_read::REVISION_HEADER;
        let revision = trusted_header(&access, &headers, name).await;
        if let Some(revision) = revision.and_then(crate::risk_policy_read::named_revision) {
            app.registry.policy_reads.named(user, revision);
        }
    }
    if let Some(user) = &identity.user
        && let Some(marker) = trusted_interruption(&access, &headers).await
        && app.registry.interruptions.record(user, marker).is_err()
    {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    }
    if let Some(user) = &identity.user {
        let told = trusted_header(&access, &headers, "X-Tealstreet-Automations").await;
        let told = told.and_then(crate::user_automations::Told::parse);
        app.registry.user_automations.heard(user, told);
    }
    let public_ip = identity.user.is_none().then(|| client_ip(&headers, peer));
    if let Some(ip) = public_ip {
        let mut counts = app.public_per_ip.lock().unwrap();
        let count = counts.entry(ip).or_default();
        if *count >= app.config.max_public_per_ip {
            return (StatusCode::TOO_MANY_REQUESTS, "Too many public connections").into_response();
        }
        *count += 1;
    }
    let mut response =
        upgrade
            .max_message_size(MAX_MESSAGE_BYTES)
            .on_upgrade(move |socket| async move {
                serve(app.clone(), identity, socket, pending_socket).await;
                drop(flowstack_socket);
                if let Some(ip) = public_ip {
                    let mut counts = app.public_per_ip.lock().unwrap();
                    if let Some(count) = counts.get_mut(&ip) {
                        *count = count.saturating_sub(1);
                        if *count == 0 {
                            counts.remove(&ip);
                        }
                    }
                }
            });
    response.headers_mut().remove(header::SERVER);
    response
}

async fn send(
    sink: &mut futures_util::stream::SplitSink<WebSocket, Message>,
    message: Message,
) -> bool {
    matches!(
        tokio::time::timeout(SEND_TIMEOUT, sink.send(message)).await,
        Ok(Ok(()))
    )
}

/// What the page was already sent goes first (a break-glass stop notice), then the move.
async fn move_away(
    sink: &mut futures_util::stream::SplitSink<WebSocket, Message>,
    outgoing: &mut crate::out::Receiver,
    moved: Close,
) {
    while let Ok(text) = outgoing.try_recv() {
        if !send(sink, Message::Text(text.into())).await {
            return;
        }
    }
    let frame = CloseFrame {
        code: moved.code(),
        reason: moved.reason().into(),
    };
    send(sink, Message::Close(Some(frame))).await;
}

fn idle_dropped(socket: u64, user: Option<&str>) -> String {
    format!(
        "idle socket dropped: socket {socket} user {}",
        user.unwrap_or("none")
    )
}

async fn serve(
    app: Arc<App>,
    identity: Identity,
    socket: WebSocket,
    pending_socket: Option<crate::user_drain::Socket>,
) {
    app.metrics.connections.fetch_add(1, Ordering::Relaxed);
    let (mut sink, mut stream) = socket.split();
    let (out, mut outgoing, overflow) = Out::channel(OUTBOUND_CAPACITY);
    let expires = identity
        .token
        .as_ref()
        .map(|(_, expires_at_ms)| *expires_at_ms);
    let user = identity.user.clone();
    let mut session = Session::new(app.registry.clone(), app.metrics.clone(), identity, out);
    // Session now owns its live count; the pending upgrade never leaves a zero-count gap.
    drop(pending_socket);
    let mut loaded = session.take_loaded();
    let mut dropped = session.take_dropped();
    let mut verified = session.take_verified();
    let mut refused = session.open().await;
    let taken_over = session.taken_over();
    let mut closing = app.closing.subscribe();
    let mut drain = app.registry.watch_drain();
    let mut algos_ended = app.registry.watch_algos_ended();
    let close_at = expires.map(|expires_at_ms| {
        let remaining = Duration::from_millis(
            expires_at_ms
                .saturating_add(TOKEN_GRACE.as_millis() as u64)
                .saturating_sub(now_ms()),
        );
        tokio::time::Instant::now() + remaining
    });
    let expiry = async {
        match close_at {
            Some(deadline) => tokio::time::sleep_until(deadline).await,
            None => std::future::pending().await,
        }
    };
    tokio::pin!(expiry);
    let mut keepalive = tokio::time::interval(KEEPALIVE);
    let delivery = outgoing.delivery().clone();
    let mut last_seen = tokio::time::Instant::now();
    let idle = app.config.idle_timeout;
    let close = |code: u16, reason: &'static str| {
        Message::Close(Some(CloseFrame {
            code,
            reason: reason.into(),
        }))
    };
    loop {
        if session.user_draining()
            && let Some(moved) = session.drain_close()
        {
            move_away(&mut sink, &mut outgoing, moved).await;
            break;
        }
        if let Some(refusal) = refused.take() {
            send(&mut sink, close(refusal.code(), refusal.reason())).await;
            break;
        }
        tokio::select! {
            biased;
            _ = overflow.notified() => {
                Log::warn("slow client dropped: outbound queue full");
                send(&mut sink, close(1013, "Client is not reading; reconnect")).await;
                break;
            }
            _ = closing.changed() => {
                send(&mut sink, close(1001, "Server restarting")).await;
                break;
            }
            _ = &mut expiry => {
                send(&mut sink, close(1008, crate::auth::TOKEN_EXPIRED)).await;
                break;
            }
            Ok(()) = drain.changed() => if let Some(moved) = session.drain_close() {
                move_away(&mut sink, &mut outgoing, moved).await;
                break;
            },
            Ok(()) = algos_ended.changed() => if let Some(moved) = session.drain_close() {
                move_away(&mut sink, &mut outgoing, moved).await;
                break;
            },
            // A resume of this session arrived on a new socket: this one is dead.
            _ = taken_over.notified() => {
                Log::info("session taken over by a resume");
                break;
            }
            Some((name, client)) = loaded.recv() => session.account_loaded(&name, client).await,
            Some((name, client)) = dropped.recv() => session.client_dropped(&name, client).await,
            Some(completed) = verified.recv() => {
                if let Err(refusal) = session.verification_completed(completed).await {
                    if refusal == Close::Moved {
                        move_away(&mut sink, &mut outgoing, refusal).await;
                    } else {
                        send(&mut sink, close(refusal.code(), refusal.reason())).await;
                    }
                    break;
                }
            },
            text = outgoing.recv() => match text {
                Some(text) => if !send(&mut sink, Message::Text(text.into())).await { break },
                None => break,
            },
            // After the queue, so the Ping covers the frame that asked for it.
            _ = delivery.proof_wanted() => {
                if !send(&mut sink, Message::Ping(delivery.ping().into())).await { break }
            }
            incoming = stream.next() => {
                let Some(Ok(message)) = incoming else { break };
                last_seen = tokio::time::Instant::now();
                session.heard();
                match message {
                    Message::Text(text) => {
                        if let Err(refusal) = session.handle(text.as_str()).await {
                            if refusal == Close::Moved {
                                move_away(&mut sink, &mut outgoing, refusal).await;
                            } else {
                                send(&mut sink, close(refusal.code(), refusal.reason())).await;
                            }
                            break;
                        }
                    }
                    Message::Pong(payload) => outgoing.delivery().ponged(&payload),
                    Message::Close(_) => break,
                    _ => {}
                }
            }
            _ = keepalive.tick() => {
                session.expire_handovers();
                if last_seen.elapsed() > idle {
                    Log::warn(&idle_dropped(session.socket, user.as_deref()));
                    break;
                }
                if !send(&mut sink, Message::Ping(outgoing.delivery().ping().into())).await { break }
            }
        }
    }
    session.close();
    app.metrics.connections.fetch_sub(1, Ordering::Relaxed);
}

#[cfg(test)]
#[path = "activation_scope_tests.rs"]
mod activation_scope_tests;

#[cfg(test)]
mod tests {
    use super::*;

    /// Serves `registry` through `router()` with unsigned tokens; call in a `LocalSet`.
    async fn serve_unsigned(registry: Arc<crate::accounts::Registry>) -> SocketAddr {
        listen(router(unsigned_app(registry))).await
    }

    fn unsigned_app(registry: Arc<crate::accounts::Registry>) -> Arc<App> {
        Arc::new(App {
            registry,
            metrics: Arc::default(),
            verifier: Arc::new(Verifier::unsigned()),
            config: Config {
                port: 0,
                region: None,
                release: None,
                engine_threads: 1,
                max_connections: 16,
                max_public_per_ip: 2,
                idle_timeout: Duration::from_secs(30),
                resume_grace: Duration::from_secs(60),
                account_flush: Duration::from_millis(60),
                access: None,
                router_lease: Default::default(),
                box_lease: Default::default(),
                idle_release_ttl: Duration::from_millis(
                    crate::user_drain::DEFAULT_IDLE_RELEASE_TTL_MS,
                ),
            },
            started: Instant::now(),
            public_per_ip: Default::default(),
            closing: tokio::sync::watch::channel(false).0,
        })
    }

    async fn listen(router: Router) -> SocketAddr {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(
                listener,
                router.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
            .unwrap();
        });
        address
    }

    /// The upgrade accepted the token, which ended before the socket was served.
    #[tokio::test]
    async fn a_token_that_ended_while_opening_closes_the_socket_at_once() {
        use tokio_tungstenite::tungstenite::Message as ClientMessage;
        let app = unsigned_app(crate::accounts::tests::registry());
        let address = listen(Router::new().route(
            "/account",
            get(move |upgrade: WebSocketUpgrade| async move {
                let identity = Identity {
                    user: Some("u".into()),
                    chat_handle: None,
                    token: Some(("ended".into(), now_ms())),
                    resume_from: Some("r1".into()),
                    resumable: true,
                    builder_fee_exempt: false,
                    blofin_broker_id: None,
                };
                upgrade.on_upgrade(move |socket| serve(app, identity, socket, None))
            }),
        ))
        .await;
        let (mut socket, _) = tokio_tungstenite::connect_async(format!("ws://{address}/account"))
            .await
            .unwrap();
        let first = tokio::time::timeout(Duration::from_secs(5), socket.next())
            .await
            .expect("closed at once, not after the token's grace");
        let Some(Ok(ClientMessage::Close(Some(frame)))) = first else {
            panic!("no session frame goes first: {first:?}");
        };
        assert_eq!(u16::from(frame.code), 1008);
        assert_eq!(frame.reason.as_str(), crate::auth::TOKEN_EXPIRED);
    }

    /// A registered device's socket hears an algo error live and answers the
    /// keepalive Ping written after it: that Pong, reaching the ledger its join
    /// handed the algo host, proves the device has it, so its next socket is told nothing.
    #[tokio::test]
    async fn a_named_devices_pong_proves_an_algo_error_for_its_later_socket() {
        use tokio_tungstenite::tungstenite::{Message as ClientMessage, client::IntoClientRequest};
        tokio::task::LocalSet::new()
            .run_until(async {
                let registry = crate::accounts::tests::registry();
                let address = serve_unsigned(registry.clone()).await;
                let init = json!({"accountName":"acct","exchangeName":"bybit","key":"k",
                    "instanceId":"tab"});
                let account = crate::accounts::testing::trading_account(
                    &registry,
                    "u",
                    &serde_json::from_value(init.clone()).unwrap(),
                );
                let token = crate::auth::unsigned_token("u", now_ms() / 1000 + 3600);
                let connect = || async {
                    let request = format!("ws://{address}/account?proxyToken={token}")
                        .into_client_request()
                        .unwrap();
                    let (mut socket, _) = tokio_tungstenite::connect_async(request).await.unwrap();
                    for frame in [json!({"t":"init","d":init}), json!({"t":"ping","d":null})] {
                        socket
                            .send(ClientMessage::text(frame.to_string()))
                            .await
                            .unwrap();
                    }
                    socket
                };
                let errors = |frames: &[serde_json::Value]| {
                    frames
                        .iter()
                        .filter(|frame| frame["d"]["op"] == "error")
                        .count()
                };
                let mut first = connect().await;
                let mut heard = Vec::new();
                let mut pinged_after_error = false;
                tokio::time::timeout(Duration::from_secs(20), async {
                    let mut raised = false;
                    while !pinged_after_error {
                        match first.next().await.unwrap().unwrap() {
                            ClientMessage::Text(text) => {
                                let frame: serde_json::Value = serde_json::from_str(&text).unwrap();
                                if frame["t"] == "pong" && !raised {
                                    tokio::time::sleep(Duration::from_millis(200)).await;
                                    account
                                        .algos
                                        .as_ref()
                                        .unwrap()
                                        .send(crate::algos::AlgoInput::Op {
                                            op: "chaser:start".into(),
                                            data: "not a chase".into(),
                                            origin: "test".into(),
                                            twap_owner: account.twap_owner.snapshot(),
                                            action: None,
                                            signing: None,
                                        })
                                        .unwrap();
                                    raised = true;
                                }
                                heard.push(frame);
                            }
                            // tungstenite answers it; the next write flushes that Pong.
                            ClientMessage::Ping(_) if errors(&heard) == 1 => {
                                pinged_after_error = true;
                            }
                            _ => {}
                        }
                    }
                    first
                        .send(ClientMessage::text(
                            json!({"t":"ping","d":null}).to_string(),
                        ))
                        .await
                        .unwrap();
                })
                .await
                .expect("the keepalive Ping after the error");
                assert_eq!(errors(&heard), 1, "the first socket heard it live");
                tokio::time::sleep(Duration::from_millis(300)).await;
                let mut later = connect().await;
                let replayed = tokio::time::timeout(Duration::from_secs(15), async {
                    let mut frames = Vec::new();
                    loop {
                        let ClientMessage::Text(text) = later.next().await.unwrap().unwrap() else {
                            continue;
                        };
                        let frame: serde_json::Value = serde_json::from_str(&text).unwrap();
                        if frame["t"] == "pong" {
                            // Whatever the join replays arrives within a quiet second.
                            while let Ok(Some(Ok(message))) =
                                tokio::time::timeout(Duration::from_secs(1), later.next()).await
                            {
                                if let ClientMessage::Text(text) = message {
                                    frames.push(serde_json::from_str(&text).unwrap());
                                }
                            }
                            return frames;
                        }
                        frames.push(frame);
                    }
                })
                .await
                .unwrap();
                assert_eq!(errors(&replayed), 0, "{replayed:?}");
            })
            .await;
    }

    /// NX reloads re-init the same account on the same socket under a new
    /// `instanceId` (#3864). The socket then belongs to the new registration: an
    /// end its Pong proves is proved for "tab2", so tab2's next socket is told
    /// nothing, while the phone that left before it is still owed it.
    #[tokio::test]
    async fn a_same_socket_reinit_moves_the_socket_to_its_new_registration() {
        use tokio_tungstenite::tungstenite::{Message as ClientMessage, client::IntoClientRequest};
        tokio::task::LocalSet::new()
            .run_until(async {
                let registry = crate::accounts::tests::registry();
                let address = serve_unsigned(registry.clone()).await;
                let init = |instance: &str| {
                    json!({"accountName":"acct","exchangeName":"bybit","key":"k",
                        "instanceId":instance})
                };
                let account = crate::accounts::testing::trading_account(
                    &registry,
                    "u",
                    &serde_json::from_value(init("tab1")).unwrap(),
                );
                let token = crate::auth::unsigned_token("u", now_ms() / 1000 + 3600);
                let connect = || async {
                    let request = format!("ws://{address}/account?proxyToken={token}")
                        .into_client_request()
                        .unwrap();
                    tokio_tungstenite::connect_async(request).await.unwrap().0
                };
                let errors = |frames: &[serde_json::Value]| {
                    frames
                        .iter()
                        .filter(|frame| frame["d"]["op"] == "error")
                        .count()
                };
                // Sends `init`, then returns what arrives up to a quiet second after the pong.
                async fn init_on(
                    socket: &mut tokio_tungstenite::WebSocketStream<
                        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
                    >,
                    init: serde_json::Value,
                ) -> Vec<serde_json::Value> {
                    for frame in [json!({"t":"init","d":init}), json!({"t":"ping","d":null})] {
                        socket
                            .send(ClientMessage::text(frame.to_string()))
                            .await
                            .unwrap();
                    }
                    let mut frames = Vec::new();
                    let mut ponged = false;
                    tokio::time::timeout(Duration::from_secs(15), async {
                        while !ponged {
                            if let ClientMessage::Text(text) = socket.next().await.unwrap().unwrap()
                            {
                                let frame: serde_json::Value = serde_json::from_str(&text).unwrap();
                                ponged = frame["t"] == "pong";
                                frames.push(frame);
                            }
                        }
                    })
                    .await
                    .expect("the pong after init");
                    while let Ok(Some(Ok(message))) =
                        tokio::time::timeout(Duration::from_secs(1), socket.next()).await
                    {
                        if let ClientMessage::Text(text) = message {
                            frames.push(serde_json::from_str(&text).unwrap());
                        }
                    }
                    frames
                }
                // The phone holds the account but sleeps: never read, it never Pongs,
                // so the end stays kept while tab2's proof is checked.
                let mut phone = connect().await;
                init_on(&mut phone, init("phone")).await;
                let mut shared = connect().await;
                init_on(&mut shared, init("tab1")).await;
                init_on(&mut shared, init("tab2")).await;
                account
                    .algos
                    .as_ref()
                    .unwrap()
                    .send(crate::algos::AlgoInput::Op {
                        op: "chaser:start".into(),
                        data: "not a chase".into(),
                        origin: "test".into(),
                        twap_owner: account.twap_owner.snapshot(),
                        action: None,
                        signing: None,
                    })
                    .unwrap();
                let mut heard = Vec::new();
                tokio::time::timeout(Duration::from_secs(20), async {
                    loop {
                        match shared.next().await.unwrap().unwrap() {
                            ClientMessage::Text(text) => {
                                heard.push(
                                    serde_json::from_str::<serde_json::Value>(&text).unwrap(),
                                );
                            }
                            // tungstenite answers it; the next write flushes that Pong.
                            ClientMessage::Ping(_) if errors(&heard) == 1 => break,
                            _ => {}
                        }
                    }
                    shared
                        .send(ClientMessage::text(
                            json!({"t":"ping","d":null}).to_string(),
                        ))
                        .await
                        .unwrap();
                })
                .await
                .expect("the keepalive Ping after the error");
                assert_eq!(errors(&heard), 1, "the shared socket heard it live");
                tokio::time::sleep(Duration::from_millis(300)).await;
                let mut reloaded = connect().await;
                let replayed = init_on(&mut reloaded, init("tab2")).await;
                assert_eq!(errors(&replayed), 0, "tab2 proved it: {replayed:?}");
                let mut woken = connect().await;
                let replayed = init_on(&mut woken, init("phone")).await;
                assert_eq!(
                    errors(&replayed),
                    1,
                    "the phone never proved it: {replayed:?}"
                );
            })
            .await;
    }

    #[tokio::test]
    async fn authenticated_upgrade_marker_reaches_account_once_and_untrusted_headers_do_nothing() {
        use tokio_tungstenite::tungstenite::{Message as ClientMessage, client::IntoClientRequest};
        tokio::task::LocalSet::new()
            .run_until(async {
                let registry = crate::accounts::tests::registry();
                let app = Arc::new(App {
                    registry: registry.clone(),
                    metrics: Arc::default(),
                    verifier: Arc::new(Verifier::unsigned()),
                    config: Config {
                        port: 0,
                        region: None,
                        release: None,
                        engine_threads: 1,
                        max_connections: 16,
                        max_public_per_ip: 2,
                        idle_timeout: Duration::from_secs(30),
                        resume_grace: Duration::from_secs(60),
                        account_flush: Duration::from_millis(60),
                        access: None,
                        router_lease: Default::default(),
                        box_lease: Default::default(),
                        idle_release_ttl: Duration::from_millis(
                            crate::user_drain::DEFAULT_IDLE_RELEASE_TTL_MS,
                        ),
                    },
                    started: Instant::now(),
                    public_per_ip: Default::default(),
                    closing: tokio::sync::watch::channel(false).0,
                });
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                let address = listener.local_addr().unwrap();
                let router =
                    router_with_access(app, Arc::new(crate::access::tests::verifier().await));
                tokio::spawn(async move {
                    axum::serve(
                        listener,
                        router.into_make_service_with_connect_info::<SocketAddr>(),
                    )
                    .await
                    .unwrap();
                });
                let init: crate::envelope::InitPayload = serde_json::from_value(json!({
                    "accountName":"acct","exchangeName":"bybit","key":"k"
                }))
                .unwrap();
                let marker =
                    json!({"reason":"lease-expired","fromBox":"exchange-01","at":now_ms()})
                        .to_string();
                let jwt = crate::access::tests::token(json!({}), "test");
                let mut accounts = Vec::new();
                for (user, header, assertion, expected) in [
                    ("absent", false, None, 0),
                    ("forged", true, Some("forged"), 0),
                    ("trusted", true, Some(jwt.as_str()), 1),
                    ("trusted", true, Some(jwt.as_str()), 0),
                ] {
                    if user != "trusted" || accounts.len() == 2 {
                        accounts.push(crate::accounts::testing::trading_account(
                            &registry, user, &init,
                        ));
                    }
                    let token = crate::auth::unsigned_token(user, now_ms() / 1000 + 3600);
                    let mut request =
                        format!("ws://{address}/account?proxyToken={token}&resumable=1")
                            .into_client_request()
                            .unwrap();
                    if header {
                        request
                            .headers_mut()
                            .insert("X-Tealstreet-Interrupted", marker.parse().unwrap());
                    }
                    if let Some(jwt) = assertion {
                        request
                            .headers_mut()
                            .insert("Cf-Access-Jwt-Assertion", jwt.parse().unwrap());
                    }
                    let (mut socket, _) = tokio_tungstenite::connect_async(request).await.unwrap();
                    socket
                        .send(ClientMessage::text(
                            json!({"t":"init","d":init}).to_string(),
                        ))
                        .await
                        .unwrap();
                    socket
                        .send(ClientMessage::text(
                            json!({"t":"ping","d":null}).to_string(),
                        ))
                        .await
                        .unwrap();
                    let notices = tokio::time::timeout(Duration::from_secs(3), async {
                        let mut notices = 0;
                        loop {
                            let ClientMessage::Text(text) = socket.next().await.unwrap().unwrap()
                            else {
                                continue;
                            };
                            let frame: serde_json::Value = serde_json::from_str(&text).unwrap();
                            if frame["d"]["op"] == "error" {
                                assert_eq!(frame["d"]["data"][1]["forceToast"], true, "{frame}");
                                assert!(
                                    frame["d"]["data"][0]
                                        .as_str()
                                        .unwrap()
                                        .contains("previous server")
                                );
                                notices += 1;
                            }
                            if frame["t"] == "pong" {
                                return notices;
                            }
                        }
                    })
                    .await
                    .unwrap();
                    assert_eq!(notices, expected, "{user}");
                    socket.close(None).await.unwrap();
                }
            })
            .await;
    }

    #[tokio::test]
    async fn live_activity_box_proof_returns_running_algo_with_exact_identity() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let registry = crate::accounts::tests::registry();
                let (account, _inbox) = crate::accounts::tests::held_account_with(
                    Some(safe_cex_remote_signer::SignerLink::new(
                        7,
                        Arc::new(|_| true),
                    )),
                    String::new(),
                );
                crate::accounts::testing::register(&registry, &account);
                account.running.algo_snapshots.lock().unwrap().update(
                    json!([{"id":"running-chaser","symbol":"BTCUSDT","side":"buy","size":0.04}]),
                    json!([]),
                    &[],
                );
                let proof = Arc::new(Proof {
                    registry,
                    verifier: Arc::new(crate::access::tests::verifier().await),
                    limiter: crate::access::Limiter::default(),
                    heartbeat_limiter: crate::access::Limiter::router_heartbeats(),
                    idle_limiter: crate::access::Limiter::idle_asks(),
                    idle_release_ttl: Duration::from_millis(
                        crate::user_drain::DEFAULT_IDLE_RELEASE_TTL_MS,
                    ),
                });
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                let url = format!(
                    "http://{}/proof/live-activity/position",
                    listener.local_addr().unwrap()
                );
                let route = Router::new().route(
                    "/proof/live-activity/position",
                    post(live_activity_position).with_state(proof),
                );
                let server = tokio::spawn(async move {
                    axum::serve(
                        listener,
                        route.into_make_service_with_connect_info::<SocketAddr>(),
                    )
                    .await
                    .unwrap();
                });
                let client = reqwest::Client::new();
                let body = json!({"userId":"u","exchange":"bitget","accountName":"acct",
                    "symbol":"BTCUSDT","kind":"algo","jobId":"running-chaser","algoType":"chaser"});
                assert_eq!(
                    client.post(&url).json(&body).send().await.unwrap().status(),
                    StatusCode::FORBIDDEN
                );
                let response = client
                    .post(&url)
                    .header(
                        "cf-access-jwt-assertion",
                        crate::access::tests::token(json!({}), "test"),
                    )
                    .json(&body)
                    .send()
                    .await
                    .unwrap();
                assert_eq!(response.status(), StatusCode::OK);
                assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
                let answer: serde_json::Value = response.json().await.unwrap();
                assert_eq!(answer["status"], "algo", "{answer}");
                assert_eq!(answer["algo"]["jobId"], body["jobId"]);
                assert_eq!(answer["algo"]["algoType"], body["algoType"]);
                assert_eq!(answer["algo"]["symbol"], body["symbol"]);
                assert_eq!(answer["algo"]["status"], "running");
                server.abort();
            })
            .await;
    }

    const DISPATCH_SEED: [u8; 32] = [7; 32];

    /// A router-signed close for `owner`, who has no account here.
    fn signed_dispatch(owner: &str, n: u32) -> Vec<u8> {
        use base64::Engine as _;
        let now = now_ms();
        let ms = format!("{now:012x}");
        let intent = format!("{}-{}-7000-8000-{n:012x}", &ms[..8], &ms[8..]);
        let action = json!({"kind":"close","target":{"kind":"all"}});
        let envelope = json!({"v":1,"owner":owner,"accountDigest":"a".repeat(64),"venue":"bybit",
            "triggerId":"trg_1","automationId":"auto_1","source":"webhook","intentId":intent,
            "fingerprint":crate::automation::fingerprint(&intent, "bybit", &action).unwrap(),
            "limits":{"maxOrderUsd":100},"riskRevision":1,"expiresAtMs":now + 9_000,"action":action})
        .to_string();
        let message = [crate::automation::ENVELOPE_DOMAIN, envelope.as_bytes()].concat();
        let signature = safe_cex_crypto::ed25519::sign(&message, &DISPATCH_SEED).unwrap();
        let standard = base64::engine::general_purpose::STANDARD;
        json!({"envelope":standard.encode(envelope),"signature":standard.encode(signature)})
            .to_string()
            .into_bytes()
    }

    /// One request to the dispatch route: its status and JSON body, `Null` when it has none.
    async fn dispatched(
        proof: &Arc<Proof>,
        access: bool,
        key: bool,
        body: Vec<u8>,
    ) -> (u16, serde_json::Value) {
        let mut headers = HeaderMap::new();
        if access {
            headers.insert(
                "Cf-Access-Jwt-Assertion",
                HeaderValue::from_str(&crate::access::tests::token(json!({}), "test")).unwrap(),
            );
        }
        let key = key.then(|| safe_cex_crypto::ed25519::public_key(&DISPATCH_SEED).unwrap());
        let response = dispatch_with(proof.clone(), headers, body.into(), key).await;
        let status = response.status().as_u16();
        if access {
            assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
        }
        let body = axum::body::to_bytes(response.into_body(), 16 * 1024).await;
        (
            status,
            serde_json::from_slice(&body.unwrap()).unwrap_or_default(),
        )
    }

    #[tokio::test]
    async fn the_dispatch_route_answers_each_refusal_as_the_router_reads_it() {
        let proof = heartbeat_test_proof(false).await;
        assert_eq!(
            dispatched(&proof, false, true, signed_dispatch("A", 1)).await,
            (403, serde_json::Value::Null)
        );
        assert_eq!(
            dispatched(&proof, true, false, signed_dispatch("A", 1)).await,
            (503, json!({"reason":"unavailable"}))
        );
        assert_eq!(
            dispatched(&proof, true, true, b"{}".to_vec()).await,
            (400, json!({"reason":"invalidEnvelope"}))
        );
        let mut forged: serde_json::Value =
            serde_json::from_slice(&signed_dispatch("A", 1)).unwrap();
        let other: serde_json::Value = serde_json::from_slice(&signed_dispatch("B", 1)).unwrap();
        forged["signature"] = other["signature"].clone();
        assert_eq!(
            dispatched(&proof, true, true, forged.to_string().into_bytes()).await,
            (403, json!({"reason":"badSignature"}))
        );
        let (status, receipt) = dispatched(&proof, true, true, signed_dispatch("A", 1)).await;
        assert_eq!(status, 200);
        assert_eq!(receipt["error"]["reason"], "noSession");
    }

    #[tokio::test]
    async fn each_signed_user_has_its_own_dispatch_rate_and_past_it_hears_busy_not_sent() {
        let proof = heartbeat_test_proof(false).await;
        let mut busy = None;
        // Well past the 40 at once that `/proof/*` allows one address.
        for n in 0..2_000 {
            let body = signed_dispatch("A", n);
            let (status, receipt) = dispatched(&proof, true, true, body.clone()).await;
            assert_eq!(status, 200, "never a bare 429");
            if receipt["error"]["reason"] == "busy" {
                busy = Some((n, body, receipt));
                break;
            }
            assert_eq!(receipt["error"]["reason"], "noSession");
        }
        let (admitted, body, refused) = busy.expect("the rate is bounded");
        assert!(admitted >= 300, "{admitted}");
        assert_eq!(refused["outcome"], "refused");
        assert_eq!(refused["error"]["outcome"], "notSent");
        assert_eq!(dispatched(&proof, true, true, body).await.1, refused);
        // Neither another user nor the other proof routes paid for it.
        let (_, other) = dispatched(&proof, true, true, signed_dispatch("B", 0)).await;
        assert_eq!(other["error"]["reason"], "noSession");
        assert!(proof.limiter.allow("127.0.0.1".parse().unwrap()));
    }

    #[tokio::test]
    async fn interruption_header_is_trusted_only_with_a_valid_access_assertion() {
        let verifier = crate::access::tests::verifier().await;
        let mut headers = HeaderMap::new();
        assert!(trusted_interruption(&verifier, &headers).await.is_none());
        headers.insert(
            "X-Tealstreet-Interrupted",
            HeaderValue::from_str(
                &json!({
                    "reason":"owner-released","fromBox":"exchange-01","at":now_ms(),
                })
                .to_string(),
            )
            .unwrap(),
        );
        assert!(trusted_interruption(&verifier, &headers).await.is_none());
        headers.insert(
            "Cf-Access-Jwt-Assertion",
            HeaderValue::from_static("forged"),
        );
        assert!(trusted_interruption(&verifier, &headers).await.is_none());
        headers.insert(
            "Cf-Access-Jwt-Assertion",
            HeaderValue::from_str(&crate::access::tests::token(json!({}), "test")).unwrap(),
        );
        assert_eq!(
            trusted_interruption(&verifier, &headers)
                .await
                .unwrap()
                .reason,
            crate::interruption::Reason::OwnerReleased
        );
        assert!(
            trusted_interruption(&crate::access::Verifier::new(None), &headers)
                .await
                .is_none()
        );
        headers.remove("X-Tealstreet-Interrupted");
        assert!(trusted_interruption(&verifier, &headers).await.is_none());
    }

    async fn heartbeat_test_proof(enforce: bool) -> Arc<Proof> {
        Arc::new(Proof {
            registry: Arc::new(
                Registry::new(
                    crate::threads::EngineThreads::start(1).unwrap(),
                    Duration::from_millis(60),
                    Duration::from_secs(60),
                )
                .with_router_lease(crate::router_lease::Config {
                    box_id: Some("exchange-01".into()),
                    enforce,
                    ..Default::default()
                }),
            ),
            verifier: Arc::new(crate::access::tests::verifier().await),
            limiter: crate::access::Limiter::default(),
            heartbeat_limiter: crate::access::Limiter::router_heartbeats(),
            idle_limiter: crate::access::Limiter::idle_asks(),
            idle_release_ttl: Duration::from_millis(crate::user_drain::DEFAULT_IDLE_RELEASE_TTL_MS),
        })
    }

    async fn test_heartbeat(proof: &Arc<Proof>, user: &str, sequence: u64) -> Response {
        let mut headers = HeaderMap::new();
        headers.insert(
            "Cf-Access-Jwt-Assertion",
            HeaderValue::from_str(&crate::access::tests::token(json!({}), "test")).unwrap(),
        );
        let now = now_ms();
        router_heartbeat(
            State(proof.clone()),
            ConnectInfo("127.0.0.1:5000".parse().unwrap()),
            headers,
            json!({"box":"exchange-01","issuedAt":now,"users":[{
                "userId":user,"ownerEpoch":1,"sequence":sequence,"notAfter":now+45000
            }]})
            .to_string()
            .into(),
        )
        .await
    }

    #[tokio::test(start_paused = true)]
    async fn router_heartbeat_placement_flood_does_not_fence_another_user() {
        let proof = heartbeat_test_proof(true).await;
        assert_eq!(
            test_heartbeat(&proof, "steady-user", 1).await.status(),
            StatusCode::OK
        );
        let lease = proof.registry.router_leases.get("steady-user").unwrap();
        let permit = lease.permit();
        for tick in 1..=6 {
            let mut limited = 0;
            for placement in 1..=2048 {
                let status = test_heartbeat(&proof, "busy-user", tick * 2048 + placement)
                    .await
                    .status();
                if status == StatusCode::TOO_MANY_REQUESTS {
                    limited += 1;
                } else {
                    assert_eq!(status, StatusCode::OK);
                }
            }
            assert!(limited > 0, "placement traffic must remain bounded");
            let reply = test_heartbeat(&proof, "steady-user", tick + 1).await;
            assert_eq!(
                reply.status(),
                StatusCode::OK,
                "another user's traffic must not drop a renewal"
            );
            let ack: serde_json::Value = serde_json::from_slice(
                &axum::body::to_bytes(reply.into_body(), 4096).await.unwrap(),
            )
            .unwrap();
            assert_eq!(ack["accepted"], 1);
            assert_eq!(ack["enforcing"], true);
            assert!(ack["graceUntil"].is_null());
            assert_eq!(ack["bootId"], proof.registry.router_leases.boot_id());
            tokio::time::advance(Duration::from_secs(10)).await;
            proof.registry.park_expired_router_leases();
            assert!(permit.allowed());
            assert!(!lease.status().fenced);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn router_heartbeat_active_renewal_survives_shared_budget_exhaustion() {
        let proof = heartbeat_test_proof(true).await;
        assert_eq!(
            test_heartbeat(&proof, "steady-user", 1).await.status(),
            StatusCode::OK
        );
        let lease = proof.registry.router_leases.lookup("steady-user").unwrap();
        let permit = lease.permit();
        tokio::time::advance(Duration::from_secs(10)).await;
        for index in 0..1024 {
            assert_eq!(
                test_heartbeat(&proof, &format!("new-user-{index}"), 1)
                    .await
                    .status(),
                StatusCode::OK
            );
        }
        assert_eq!(
            test_heartbeat(&proof, "over-budget-new-user", 1)
                .await
                .status(),
            StatusCode::TOO_MANY_REQUESTS
        );
        assert!(
            proof
                .registry
                .router_leases
                .lookup("over-budget-new-user")
                .is_none()
        );
        assert_eq!(
            test_heartbeat(&proof, "steady-user", 2).await.status(),
            StatusCode::OK
        );
        assert!(permit.allowed());
        assert_eq!(lease.status().sequence, Some(2));
    }

    async fn heartbeat_json(reply: Response) -> serde_json::Value {
        assert_eq!(reply.status(), StatusCode::OK);
        let body = axum::body::to_bytes(reply.into_body(), 4096).await.unwrap();
        serde_json::from_slice(&body).unwrap()
    }

    /// Boxes and routers of different versions meet during a roll: an older router's
    /// named fields must be unchanged, and a reply with nothing to report is the older one.
    #[tokio::test]
    async fn router_heartbeat_open_addresses_only_add_a_field_to_one_partner_users_reply() {
        const PARTNER: &str = "fs:one:0123456789abcdef0123456789abcdef";
        let address = format!("0x{}", "a".repeat(40));
        let proof = heartbeat_test_proof(true).await;
        let named = [
            "accepted",
            "bootId",
            "checkedAt",
            "enforcing",
            "graceUntil",
            "untracked",
        ];
        let keys = |reply: &serde_json::Value| -> Vec<String> {
            let mut keys: Vec<_> = reply.as_object().unwrap().keys().cloned().collect();
            keys.sort();
            keys
        };
        let before = heartbeat_json(test_heartbeat(&proof, PARTNER, 1).await).await;
        assert_eq!(keys(&before), named);

        let partners = &proof.registry.partner_accounts;
        partners.report_for_test(PARTNER, &address);
        let with = heartbeat_json(test_heartbeat(&proof, PARTNER, 2).await).await;
        assert_eq!(with["openAddresses"], json!([address]));
        let mut older = with.clone();
        older.as_object_mut().unwrap().remove("openAddresses");
        older["checkedAt"] = before["checkedAt"].clone();
        assert_eq!(older, before, "an older router reads the same reply");

        let other = heartbeat_json(test_heartbeat(&proof, "auth0|someone", 1).await).await;
        assert_eq!(keys(&other), named);

        let mut headers = HeaderMap::new();
        headers.insert(
            "Cf-Access-Jwt-Assertion",
            HeaderValue::from_str(&crate::access::tests::token(json!({}), "test")).unwrap(),
        );
        let now = now_ms();
        let user = |id: &str, sequence: u64| json!({"userId":id,"ownerEpoch":1,"sequence":sequence,"notAfter":now+45000});
        let batch = json!({"box":"exchange-01","issuedAt":now,
            "users":[user(PARTNER, 3), user("auth0|someone", 2)]});
        let peer = ConnectInfo("127.0.0.1:5000".parse().unwrap());
        let batch = batch.to_string().into();
        let reply = router_heartbeat(State(proof.clone()), peer, headers, batch).await;
        assert_eq!(keys(&heartbeat_json(reply).await), named);
    }

    #[tokio::test(start_paused = true)]
    async fn router_heartbeat_normal_multi_account_reconnects_keep_the_same_lease() {
        let proof = heartbeat_test_proof(true).await;
        for user in ["multi-account-user", "second-user"] {
            assert_eq!(
                test_heartbeat(&proof, user, 1).await.status(),
                StatusCode::OK
            );
            let lease = proof.registry.router_leases.get(user).unwrap();
            let permit = lease.permit();
            let generation = lease.status().generation;
            for sequence in 2..=33 {
                let reply = test_heartbeat(&proof, user, sequence).await;
                assert_eq!(reply.status(), StatusCode::OK);
                let ack: serde_json::Value = serde_json::from_slice(
                    &axum::body::to_bytes(reply.into_body(), 4096).await.unwrap(),
                )
                .unwrap();
                assert_eq!(ack["accepted"], 1);
                assert!(permit.allowed());
                assert_eq!(lease.status().generation, generation);
            }
        }
    }

    #[tokio::test]
    async fn router_heartbeat_requires_access_and_reports_shadow_without_identity_leaks() {
        let registry = Arc::new(
            Registry::new(
                crate::threads::EngineThreads::start(1).unwrap(),
                Duration::from_millis(60),
                Duration::from_secs(60),
            )
            .with_router_lease(crate::router_lease::Config {
                box_id: Some("exchange-01".into()),
                ..Default::default()
            }),
        );
        let proof = Arc::new(Proof {
            registry: registry.clone(),
            verifier: Arc::new(crate::access::tests::verifier().await),
            limiter: crate::access::Limiter::default(),
            heartbeat_limiter: crate::access::Limiter::router_heartbeats(),
            idle_limiter: crate::access::Limiter::idle_asks(),
            idle_release_ttl: Duration::from_millis(crate::user_drain::DEFAULT_IDLE_RELEASE_TTL_MS),
        });
        let peer: SocketAddr = "127.0.0.1:5000".parse().unwrap();
        let now = now_ms();
        let body = json!({"box":"exchange-01","issuedAt":now,"users":[{
            "userId":"private-user-sentinel", "ownerEpoch":1,"sequence":1,"notAfter":now+45000
        }]})
        .to_string();
        let call = |headers, body: String| {
            router_heartbeat(
                State(proof.clone()),
                ConnectInfo(peer),
                headers,
                body.into(),
            )
        };
        assert_eq!(
            call(HeaderMap::new(), body.clone()).await.status(),
            StatusCode::FORBIDDEN
        );
        assert!(
            registry
                .router_leases
                .get("private-user-sentinel")
                .unwrap()
                .status()
                .would_fence
        );
        let mut headers = HeaderMap::new();
        headers.insert(
            "Cf-Access-Jwt-Assertion",
            HeaderValue::from_str(&crate::access::tests::token(json!({}), "test")).unwrap(),
        );
        for _ in 0..40 {
            assert!(proof.limiter.allow(peer.ip()));
        }
        assert!(!proof.limiter.allow(peer.ip()));
        let accepted = call(headers.clone(), body.clone()).await;
        assert_eq!(accepted.status(), StatusCode::OK);
        assert_eq!(accepted.headers()[header::CACHE_CONTROL], "no-store");
        let bytes = axum::body::to_bytes(accepted.into_body(), 4096)
            .await
            .unwrap();
        let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(value["accepted"], 1);
        assert_eq!(value["enforcing"], false);
        assert!(value.get("graceUntil").unwrap().is_null());
        assert_eq!(value.as_object().unwrap().len(), 6);
        assert_eq!(value["untracked"], 0);
        assert_eq!(value["bootId"], registry.router_leases.boot_id());
        assert!(value["checkedAt"].as_u64().unwrap() >= now);
        assert!(!String::from_utf8_lossy(&bytes).contains("private-user-sentinel"));
        let repeated = call(headers.clone(), body.clone()).await;
        let value: serde_json::Value = serde_json::from_slice(
            &axum::body::to_bytes(repeated.into_body(), 4096)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(value["accepted"], 0);
        assert_eq!(
            call(headers, body.replace("exchange-01", "exchange-02"))
                .await
                .status(),
            StatusCode::BAD_REQUEST
        );
        let state = registry
            .router_leases
            .get("private-user-sentinel")
            .unwrap()
            .status();
        assert!(!state.enforced);
        assert!(!state.would_fence);
        assert!(!state.fenced);
    }

    fn fixture_app(
        registry: Arc<crate::accounts::Registry>,
        box_lease: crate::box_lease::Mode,
    ) -> Arc<App> {
        Arc::new(App {
            registry,
            metrics: Arc::default(),
            verifier: Arc::new(Verifier::unsigned()),
            config: Config {
                port: 0,
                region: None,
                release: None,
                engine_threads: 1,
                max_connections: 16,
                max_public_per_ip: 2,
                idle_timeout: Duration::from_secs(30),
                resume_grace: Duration::from_secs(60),
                account_flush: Duration::from_millis(60),
                access: None,
                idle_release_ttl: Duration::from_millis(
                    crate::user_drain::DEFAULT_IDLE_RELEASE_TTL_MS,
                ),
                router_lease: Default::default(),
                box_lease,
            },
            started: Instant::now(),
            public_per_ip: Mutex::default(),
            closing: tokio::sync::watch::channel(false).0,
        })
    }

    /// Serves on a loopback listener, so admin and proof routes see an on-box peer.
    async fn on_loopback(router: Router) -> (SocketAddr, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(
                listener,
                router.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
            .unwrap();
        });
        (address, server)
    }

    async fn serve_fixture(
        registry: Arc<crate::accounts::Registry>,
    ) -> (Arc<App>, SocketAddr, tokio::task::JoinHandle<()>) {
        let app = fixture_app(registry.clone(), Default::default());
        let proof = Arc::new(Proof {
            registry: registry.clone(),
            verifier: Arc::new(crate::access::tests::verifier().await),
            limiter: crate::access::Limiter::default(),
            idle_release_ttl: app.config.idle_release_ttl,
            heartbeat_limiter: crate::access::Limiter::router_heartbeats(),
            idle_limiter: crate::access::Limiter::idle_asks(),
        });
        let (address, server) = on_loopback(routes(app.clone(), proof)).await;
        (app, address, server)
    }

    #[tokio::test]
    async fn user_stop_needs_access_ends_every_job_and_leaves_no_latch() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let registry = crate::accounts::tests::registry();
                let init = crate::envelope::InitPayload {
                    account_name: "acct".into(),
                    exchange_name: "bybit".into(),
                    key: "test".into(),
                    ..Default::default()
                };
                let account = |user: &str| {
                    let link = safe_cex_remote_signer::SignerLink::new(7, Arc::new(|_| true));
                    crate::accounts::testing::trading_account_signed_by(
                        &registry, user, &init, link,
                    )
                };
                let (target, other) = (account("u"), account("other"));
                // The engine loads first: a chase needs its market.
                tokio::time::sleep(Duration::from_millis(200)).await;
                let chase = json!({"symbol":"BTCUSDT","size":0.01,"side":"buy","maxAttempts":1000,
                    "reduceOnly":false,"delay":500,"origin":"web"})
                .to_string();
                for account in [&target, &other] {
                    crate::accounts::testing::algo_op(account, "chaser:start", &chase);
                }
                tokio::time::timeout(Duration::from_secs(5), async {
                    while !(target.running.any() && other.running.any()) {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                })
                .await
                .expect("both chases run");

                let (_app, address, server) = serve_fixture(registry.clone()).await;
                let client = reqwest::Client::new();
                let post = |token: Option<String>, body: serde_json::Value| {
                    let mut call = client
                        .post(format!("http://{address}/proof/user-stop"))
                        .body(body.to_string());
                    if let Some(token) = token {
                        call = call.header("Cf-Access-Jwt-Assertion", token);
                    }
                    call.send()
                };
                let token = || Some(crate::access::tests::token(json!({}), "test"));
                let refused = post(None, json!({"userId":"u"})).await.unwrap();
                assert_eq!(refused.status(), StatusCode::FORBIDDEN);
                for invalid in [
                    json!({}),
                    json!({"userId":""}),
                    json!({"userId":"u","all":true}),
                ] {
                    let refused = post(token(), invalid).await.unwrap();
                    assert_eq!(refused.status(), StatusCode::BAD_REQUEST);
                }
                let move_id = registry.start_user_drain("u", 60_000)["drainId"].clone();
                let busy = post(token(), json!({"userId":"u"})).await.unwrap();
                assert_eq!(busy.status(), StatusCode::CONFLICT);
                assert_eq!(registry.user_drains.status("u")["drainId"], move_id);
                assert!(registry.user_drains.cancel("u", move_id.as_str().unwrap()));
                assert!(target.running.any(), "nothing stopped so far");

                // The second one is a repeat: nothing runs any more.
                for _ in 0..2 {
                    let stopped = post(token(), json!({"userId":"u"})).await.unwrap();
                    assert_eq!(stopped.status(), StatusCode::OK);
                    assert_eq!(stopped.headers()[header::CACHE_CONTROL], "no-store");
                    let stopped: serde_json::Value = stopped.json().await.unwrap();
                    assert_eq!(stopped, json!({"stopped":true}));
                    assert!(!target.running.any());
                    tokio::time::timeout(Duration::from_secs(2), async {
                        while registry.user_drains.get("u").admit().is_err() {
                            tokio::time::sleep(Duration::from_millis(5)).await;
                        }
                    })
                    .await
                    .expect("no latch is left");
                }
                assert!(other.running.any(), "another user's chase goes on");
                server.abort();
            })
            .await;
    }

    #[tokio::test]
    async fn rebalance_start_over_http_advertises_its_contract_and_maps_refusals() {
        let registry = crate::accounts::tests::registry();
        let (_app, address, server) = serve_fixture(registry.clone()).await;
        let client = reqwest::Client::new();
        let post = |path: &str, body: serde_json::Value| {
            client
                .post(format!("http://{address}{path}"))
                .body(body.to_string())
                .send()
        };
        let socket = registry.user_drains.reserve_socket("u").unwrap();
        let inventory: serde_json::Value = post("/admin/users", json!({}))
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(inventory["rebalanceStartV1"], true);
        assert_eq!(inventory["rebalanceRefusalSpendsToken"], true);
        let boot = registry.router_leases.boot_id();
        assert_eq!(inventory["bootId"], boot);
        let token = inventory["users"][0]["rebalanceStartToken"]
            .as_str()
            .unwrap()
            .to_owned();
        drop(socket);
        let start = |attempt: serde_json::Value| {
            post(
                "/admin/user-drain/start",
                json!({"userId":"u","rebalanceAttempt":attempt}),
            )
        };
        let attempt =
            |boot: &str, id: &str| json!({"bootId":boot,"startToken":token,"attemptId":id});
        for invalid in [
            serde_json::Value::Null,
            json!({}),
            attempt("not a boot", "abcd"),
        ] {
            assert_eq!(
                start(invalid).await.unwrap().status(),
                StatusCode::BAD_REQUEST
            );
        }
        let status = post(
            "/admin/user-drain/status",
            json!({"userId":"u","rebalanceAttempt":attempt(boot, "abcd")}),
        );
        assert_eq!(status.await.unwrap().status(), StatusCode::BAD_REQUEST);
        let restarted = start(attempt("00000000-0000-4000-8000-000000000000", "abcd"))
            .await
            .unwrap();
        assert_eq!(restarted.status(), StatusCode::CONFLICT);
        let restarted: serde_json::Value = restarted.json().await.unwrap();
        assert_eq!(restarted["reason"], "source-restarted");
        assert!(registry.user_drains.status("u")["drainId"].is_null());
        let started = start(attempt(boot, "abcd")).await.unwrap();
        assert_eq!(started.status(), StatusCode::OK);
        let started: serde_json::Value = started.json().await.unwrap();
        let replayed: serde_json::Value = start(attempt(boot, "abcd"))
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(replayed["drainId"], started["drainId"]);
        let foreign = start(attempt(boot, "ef01")).await.unwrap();
        assert_eq!(foreign.status(), StatusCode::CONFLICT);
        let foreign: serde_json::Value = foreign.json().await.unwrap();
        assert_eq!(foreign["reason"], "already-draining");
        let latched: serde_json::Value = post("/admin/users", json!({}))
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(latched["users"][0]["rebalanceStartToken"].is_null());
        assert_eq!(latched["users"][0]["drain"]["drainId"], started["drainId"]);
        server.abort();
    }

    #[tokio::test]
    async fn idle_asks_and_connect_proofs_never_use_each_others_budget() {
        let token = crate::access::tests::token(json!({}), "test");
        let ask = json!({"userId":"u","requestId":"12345678-1234-4234-8234-123456789abc",
            "purpose":"return-home"});
        let recovery = json!({"userId":"r","requestId":"12345678-1234-4234-8234-123456789abd"});
        let paths = [
            ("/proof/user-idle-release", ask),
            ("/proof/user-idle-release", recovery),
        ];
        for used_up in [0, 1] {
            let registry = crate::accounts::tests::registry();
            let (_app, address, server) = serve_fixture(registry).await;
            let client = reqwest::Client::new();
            let call = |index: usize| {
                let (path, body) = &paths[index];
                client
                    .post(format!("http://{address}{path}"))
                    .header("Cf-Access-Jwt-Assertion", &token)
                    .body(body.to_string())
                    .send()
            };
            let mut limited = false;
            for _ in 0..2_000 {
                limited = call(used_up).await.unwrap().status() == StatusCode::TOO_MANY_REQUESTS;
                if limited {
                    break;
                }
            }
            assert!(limited);
            assert_eq!(call(1 - used_up).await.unwrap().status(), StatusCode::OK);
            server.abort();
        }
    }

    #[tokio::test]
    async fn the_shadow_adds_its_routes_and_changes_no_other_answer() {
        use crate::box_lease::Mode;
        let token = crate::access::tests::token(json!({}), "test");
        let ask = json!({"userId":"u","requestId":"not-a-uuid"});
        // (method, path, with the router's identity, body)
        let existing = [
            ("GET", "/health", false, json!({})),
            ("OPTIONS", "/health", false, json!({})),
            ("GET", "/capabilities", false, json!({})),
            ("GET", "/no-such-route", false, json!({})),
            ("POST", "/admin/router-lease/summary", false, json!({})),
            ("POST", "/admin/users", false, json!({})),
            ("POST", "/lease/router-heartbeat", false, json!({})),
            ("POST", "/lease/router-heartbeat", true, json!({})),
            ("POST", "/proof/user-idle-release", false, ask.clone()),
            ("POST", "/proof/user-idle-release", true, ask),
        ];
        let boot = crate::state::boot_id();
        let now = now_ms();
        let renewal = json!({"box":"01","lane":"cron","bootId":boot,"term":1,"sequence":1,
            "issuedAt":now,"notAfter":now + 60_000});
        let placement = json!({"box":"01","userId":"u","bootId":boot,"term":1,"ownerEpoch":1,
            "sequence":1,"issuedAt":now});
        let mut answers = Vec::new();
        for mode in [Mode::Off, Mode::Shadow] {
            let mut registry = crate::accounts::tests::registry();
            Arc::get_mut(&mut registry).unwrap().router_leases = Arc::new(
                crate::router_lease::Users::new(crate::router_lease::Config {
                    box_id: Some("01".into()),
                    ..Default::default()
                }),
            );
            let access = Arc::new(crate::access::tests::verifier().await);
            let (address, server) =
                on_loopback(router_with_access(fixture_app(registry, mode), access)).await;
            let client = reqwest::Client::new();
            let call =
                async |method: &str, path: &str, identity: bool, body: &serde_json::Value| {
                    let method = reqwest::Method::from_bytes(method.as_bytes()).unwrap();
                    let mut call = client.request(method, format!("http://{address}{path}"));
                    if identity {
                        call = call.header("Cf-Access-Jwt-Assertion", &token);
                    }
                    let response = call.body(body.to_string()).send().await.unwrap();
                    let status = response.status();
                    let mut headers: Vec<_> = response
                        .headers()
                        .iter()
                        .filter(|(name, _)| *name != "date" && *name != "content-length")
                        .map(|(name, value)| (name.to_string(), value.clone()))
                        .collect();
                    headers.sort_by(|a, b| a.0.cmp(&b.0));
                    let text = String::from_utf8(response.bytes().await.unwrap().to_vec()).unwrap();
                    let mut body: serde_json::Value =
                        serde_json::from_str(&text).unwrap_or(json!(text));
                    if let Some(fields) = body.as_object_mut() {
                        // The two that move with time.
                        fields.remove("uptime");
                        fields.remove("checkedAt");
                    }
                    (status, headers, body)
                };
            let mut seen = Vec::new();
            for (method, path, identity, body) in &existing {
                seen.push((*method, *path, call(method, path, *identity, body).await));
            }
            answers.push(seen);
            for (path, body) in [
                ("/lease/box-renewal", &renewal),
                ("/lease/user-placement", &placement),
            ] {
                let anonymous = call("POST", path, false, body).await;
                let named = call("POST", path, true, body).await;
                if mode == Mode::Off {
                    assert_eq!(anonymous.0, StatusCode::NOT_FOUND, "{path}");
                    assert_eq!(named.0, StatusCode::NOT_FOUND, "{path}");
                } else {
                    assert_eq!(anonymous.0, StatusCode::FORBIDDEN, "{path}");
                    assert_eq!(named.0, StatusCode::OK, "{path}");
                    assert_eq!(named.2["accepted"], true, "{path}");
                    assert_eq!(named.2["enforcing"], false, "{path}");
                }
            }
            let summary = call("POST", "/admin/box-lease/summary", false, &json!({})).await;
            if mode == Mode::Off {
                assert_eq!(summary.0, StatusCode::NOT_FOUND);
            } else {
                assert_eq!(summary.0, StatusCode::OK);
                assert_eq!(summary.2["cron"]["accepted"], 1);
                assert_eq!(summary.2["placements"], 1);
            }
            server.abort();
        }
        assert_eq!(answers[0], answers[1]);
    }

    /// The three bodies the router sends, from the file both sides are written against.
    fn router_request(name: &str) -> serde_json::Value {
        let all: serde_json::Value =
            serde_json::from_str(include_str!("../tests/data/idle-release-requests.json")).unwrap();
        let mut request = all[name].clone();
        if request["expectedBootId"] == "BOOT" {
            request["expectedBootId"] = json!(crate::state::boot_id());
        }
        assert!(request.is_object(), "{name}");
        request
    }

    #[tokio::test]
    async fn every_idle_release_body_of_the_router_is_answered() {
        let token = crate::access::tests::token(json!({}), "test");
        for name in ["idleUser", "returnHome", "recovery"] {
            let registry = crate::accounts::tests::registry();
            let (_app, address, server) = serve_fixture(registry.clone()).await;
            let call = async |body: &serde_json::Value| {
                let response = reqwest::Client::new()
                    .post(format!("http://{address}/proof/user-idle-release"))
                    .header("Cf-Access-Jwt-Assertion", &token)
                    .body(body.to_string())
                    .send()
                    .await
                    .unwrap();
                let status = response.status();
                let body = response.bytes().await.unwrap();
                (status, serde_json::from_slice(&body).unwrap_or(json!(null)))
            };
            let request = router_request(name);
            let mut other = request.clone();
            other["expectedBootId"] = json!("00000000-0000-4000-8000-000000000000");
            let (status, refusal): (_, serde_json::Value) = call(&other).await;
            assert_eq!(status, StatusCode::CONFLICT, "{name}");
            assert_eq!(refusal["reason"], "boot-changed");
            assert_eq!(refusal["released"], false);
            assert_eq!(refusal.as_object().unwrap().len(), 3);
            assert!(!registry.user_drains.get("u").latched(), "{name}");
            let mut unknown = request.clone();
            unknown["expectedBoot"] = json!("x");
            assert_eq!(call(&unknown).await.0, StatusCode::BAD_REQUEST, "{name}");
            assert!(!registry.user_drains.get("u").latched(), "{name}");
            // The refused ask spent nothing: the same request ID is still good.
            let (status, proof) = call(&request).await;
            assert_eq!(status, StatusCode::OK, "{name}");
            assert_eq!(proof["released"], true);
            assert_eq!(proof["bootId"], crate::state::boot_id());
            assert!(registry.user_drains.get("u").latched(), "{name}");
            server.abort();
        }
    }

    #[tokio::test]
    async fn only_a_granted_return_home_proof_lets_a_saved_twap_restore_running() {
        // (user, the answer, whether the TWAP saved before must come back paused)
        let cases = [
            ("idle", StatusCode::OK, false),
            ("returning", StatusCode::OK, false),
            ("recovery", StatusCode::OK, true),
            ("other-boot", StatusCode::CONFLICT, true),
            ("draining", StatusCode::CONFLICT, true),
            ("full", StatusCode::TOO_MANY_REQUESTS, true),
            ("back-again", StatusCode::OK, true),
        ];
        let mut registry = crate::accounts::tests::registry();
        Arc::get_mut(&mut registry).unwrap().router_leases = Arc::new(
            crate::router_lease::Users::new(crate::router_lease::Config {
                box_id: Some("01".into()),
                enforce: true,
                ..Default::default()
            }),
        );
        let (_app, address, server) = serve_fixture(registry.clone()).await;
        let leases = registry.router_leases.clone();
        let assert_owner = |epoch: u64, lasts: u64| {
            let issued_at = now_ms();
            let users = cases
                .iter()
                .map(|(user, ..)| crate::router_lease::Assertion {
                    user_id: (*user).into(),
                    owner_epoch: epoch,
                    sequence: 1,
                    not_after: issued_at + lasts,
                })
                .collect();
            let beat = crate::router_lease::Heartbeat {
                r#box: "01".into(),
                issued_at,
                users,
            };
            assert_eq!(leases.accept(&beat).unwrap().accepted, cases.len());
        };
        assert_owner(1, 3_000);
        for (user, ..) in cases {
            assert!(leases.get(user).unwrap().permit().allowed(), "{user}");
        }
        registry.start_user_drain("draining", crate::user_drain::DEFAULT_CAP_MS);
        for n in 0..crate::user_drain::MAX_IDLE_REQUESTS {
            let (request, ttl) = (format!("spent-{n}"), Duration::from_secs(20));
            let proof = registry.user_drains.idle_release("full", &request, ttl);
            let id = proof.unwrap()["drainId"].as_str().unwrap().to_owned();
            assert!(registry.user_drains.cancel("full", &id));
        }
        let token = crate::access::tests::token(json!({}), "test");
        for (user, answer, _) in cases {
            let mut request = router_request(match user {
                "recovery" => "recovery",
                "returning" | "other-boot" => "returnHome",
                _ => "idleUser",
            });
            request["userId"] = json!(user);
            if user == "other-boot" {
                request["expectedBootId"] = json!("00000000-0000-4000-8000-000000000000");
            }
            let response = reqwest::Client::new()
                .post(format!("http://{address}/proof/user-idle-release"))
                .header("Cf-Access-Jwt-Assertion", &token)
                .body(request.to_string())
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), answer, "{user}");
        }
        // This user's release was cancelled and an account started again before the lease ended.
        let id = registry.user_drains.status("back-again")["drainId"].clone();
        assert!(
            registry
                .user_drains
                .cancel("back-again", id.as_str().unwrap())
        );
        drop(leases.get("back-again").unwrap().permit());
        for (user, ..) in cases {
            assert!(!leases.fenced(user), "the lease must outlast the asks");
        }
        tokio::time::sleep(Duration::from_millis(3_100)).await;
        for (user, ..) in cases {
            assert!(leases.fenced(user), "{user}");
        }
        assert_owner(2, 45_000);
        for (user, _, paused) in cases {
            // What `Running` asks when it restores a saved job.
            let permit = leases.get(user).unwrap().permit();
            let guard = registry.interruptions.account(user, "account");
            let epoch = guard.epoch(permit.restore_generation());
            assert_eq!(guard.must_pause("twap", epoch), paused, "{user}");
        }
        server.abort();
    }

    #[tokio::test]
    async fn idle_release_uses_real_access_proofs_and_socket_admission_and_admin_cancel() {
        let registry = crate::accounts::tests::registry();
        let ttl = Duration::from_millis(crate::user_drain::DEFAULT_IDLE_RELEASE_TTL_MS);
        let (app, address, server) = serve_fixture(registry.clone()).await;
        let client = reqwest::Client::new();
        let url = format!("http://{address}/proof/user-idle-release");
        let request = json!({"userId":"u","requestId":"12345678-1234-4234-8234-123456789abc"});
        for token in [None, Some("forged")] {
            let mut call = client.post(&url).body(request.to_string());
            if let Some(token) = token {
                call = call.header("Cf-Access-Jwt-Assertion", token);
            }
            assert_eq!(call.send().await.unwrap().status(), StatusCode::FORBIDDEN);
            assert!(!registry.user_drains.get("u").latched());
        }
        let token = crate::access::tests::token(json!({}), "test");
        let call = |body: serde_json::Value| {
            client
                .post(&url)
                .header("Cf-Access-Jwt-Assertion", &token)
                .body(body.to_string())
                .send()
        };
        let response = call(request.clone()).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
        assert!(
            !response
                .headers()
                .contains_key("access-control-allow-origin")
        );
        let original: serde_json::Value =
            serde_json::from_slice(&response.bytes().await.unwrap()).unwrap();
        assert_eq!(original.as_object().unwrap().len(), 6);
        assert_eq!(original["released"], true);
        assert_eq!(original["bootId"], registry.router_leases.boot_id());
        assert_eq!(
            original["expiresAt"].as_u64().unwrap() - original["checkedAt"].as_u64().unwrap(),
            20_000
        );
        tokio::time::sleep(Duration::from_millis(3)).await;
        assert!(now_ms() > original["checkedAt"].as_u64().unwrap());
        let repeated: serde_json::Value =
            serde_json::from_slice(&call(request.clone()).await.unwrap().bytes().await.unwrap())
                .unwrap();
        assert_eq!(repeated, original);
        let different = json!({"userId":"u","requestId":"87654321-1234-4234-8234-123456789abc"});
        let refused = call(different).await.unwrap();
        assert_eq!(refused.status(), StatusCode::CONFLICT);
        let refused: serde_json::Value =
            serde_json::from_slice(&refused.bytes().await.unwrap()).unwrap();
        assert_eq!(refused["reason"], "already-draining");
        assert_eq!(refused.as_object().unwrap().len(), 3);
        assert_eq!(
            registry.user_drains.status("u")["drainId"],
            original["drainId"]
        );
        let proxy = crate::auth::unsigned_token("u", now_ms() / 1000 + 3600);
        let (mut socket, _) =
            tokio_tungstenite::connect_async(format!("ws://{address}/account?proxyToken={proxy}"))
                .await
                .unwrap();
        let close = tokio::time::timeout(Duration::from_secs(2), socket.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(
            matches!(close, tokio_tungstenite::tungstenite::Message::Close(Some(frame))
            if u16::from(frame.code) == 4100 && frame.reason == "draining: reconnect")
        );
        assert_eq!(registry.user_drains.status("u")["liveSockets"], 0);
        assert_eq!(
            app.metrics.snapshot().0,
            0,
            "a rejected upgrade must never construct a session"
        );
        let cancel_url = format!("http://{address}/admin/user-drain/cancel");
        let bad_cancel = client
            .post(&cancel_url)
            .body(json!({"userId":"u","drainId":"old"}).to_string())
            .send()
            .await
            .unwrap();
        assert_eq!(bad_cancel.status(), StatusCode::CONFLICT);
        let cancelled = client
            .post(&cancel_url)
            .body(json!({"userId":"u","drainId":original["drainId"]}).to_string())
            .send()
            .await
            .unwrap();
        assert_eq!(cancelled.status(), StatusCode::OK);
        assert!(!registry.user_drains.get("u").latched());
        let spent = call(request.clone()).await.unwrap();
        assert_eq!(spent.status(), StatusCode::CONFLICT);
        let spent: serde_json::Value =
            serde_json::from_slice(&spent.bytes().await.unwrap()).unwrap();
        assert_eq!(spent["reason"], "request-spent");
        assert_eq!(spent.as_object().unwrap().len(), 3);
        assert!(!registry.user_drains.get("u").latched());
        let (mut live, _) =
            tokio_tungstenite::connect_async(format!("ws://{address}/account?proxyToken={proxy}"))
                .await
                .unwrap();
        assert!(
            tokio::time::timeout(Duration::from_secs(2), live.next())
                .await
                .unwrap()
                .is_some()
        );
        let refused =
            call(json!({"userId":"u","requestId":"87654321-1234-4234-8234-123456789abc"}))
                .await
                .unwrap();
        assert_eq!(refused.status(), StatusCode::CONFLICT);
        let refused: serde_json::Value =
            serde_json::from_slice(&refused.bytes().await.unwrap()).unwrap();
        assert_eq!(refused["reason"], "live-socket");
        assert!(!registry.user_drains.get("u").latched());
        for n in 0..crate::user_drain::MAX_IDLE_REQUESTS {
            let request = format!("12345678-1234-4234-8234-{n:012x}");
            let proof = registry
                .user_drains
                .idle_release("capacity", &request, ttl)
                .unwrap();
            assert!(
                registry
                    .user_drains
                    .cancel("capacity", proof["drainId"].as_str().unwrap())
            );
        }
        let full =
            call(json!({"userId":"capacity","requestId":"87654321-1234-4234-8234-123456789abc"}))
                .await
                .unwrap();
        assert_eq!(full.status(), StatusCode::TOO_MANY_REQUESTS);
        assert!(!registry.user_drains.get("capacity").latched());
        let spent =
            call(json!({"userId":"capacity","requestId":"12345678-1234-4234-8234-000000000000"}))
                .await
                .unwrap();
        assert_eq!(
            spent.status(),
            StatusCode::CONFLICT,
            "a spent ID must still be classified at capacity"
        );
        let spent: serde_json::Value =
            serde_json::from_slice(&spent.bytes().await.unwrap()).unwrap();
        assert_eq!(spent["reason"], "request-spent");
        server.abort();
    }

    #[test]
    fn idle_release_requires_a_bounded_user_and_uuid_and_rejects_unknown_fields() {
        let valid = json!({"userId":"u","requestId":"12345678-1234-4234-8234-123456789abc"});
        assert!(idle_request(valid.to_string().as_bytes()).is_ok());
        for body in [
            json!({}),
            json!({"userId":"u"}),
            json!({"userId":"u","requestId":null}),
            json!({"userId":"u","requestId":"not-a-uuid"}),
            json!({"userId":"","requestId":valid["requestId"]}),
            json!({"userId":"u\n","requestId":valid["requestId"]}),
            json!({"userId":"x".repeat(513),"requestId":valid["requestId"]}),
            json!({"userId":"u","requestId":valid["requestId"],"force":true}),
        ] {
            assert!(idle_request(body.to_string().as_bytes()).is_err(), "{body}");
        }
    }

    #[tokio::test]
    async fn release_proof_requires_a_real_access_assertion_and_never_echoes_inventory() {
        let registry = crate::accounts::tests::registry();
        let proof = Arc::new(Proof {
            registry: registry.clone(),
            verifier: Arc::new(crate::access::tests::verifier().await),
            limiter: crate::access::Limiter::default(),
            heartbeat_limiter: crate::access::Limiter::router_heartbeats(),
            idle_limiter: crate::access::Limiter::idle_asks(),
            idle_release_ttl: Duration::from_millis(crate::user_drain::DEFAULT_IDLE_RELEASE_TTL_MS),
        });
        let peer: SocketAddr = "127.0.0.1:5000".parse().unwrap();
        let mut headers = HeaderMap::new();
        headers.insert("cf-connecting-ip", HeaderValue::from_static("1.2.3.4"));
        let call = |headers, user: &str, id: &str| {
            user_drain_proof(
                State(proof.clone()),
                ConnectInfo(peer),
                headers,
                axum::body::Bytes::from(json!({"userId":user,"drainId":id}).to_string()),
            )
        };
        assert_eq!(
            call(headers.clone(), "u", "unknown").await.status(),
            StatusCode::FORBIDDEN
        );
        headers.insert(
            "cf-access-jwt-assertion",
            HeaderValue::from_str(&crate::access::tests::token(json!({}), "test")).unwrap(),
        );
        let started = registry.start_user_drain("u", crate::user_drain::DEFAULT_CAP_MS);
        let id = started["drainId"].as_str().unwrap();
        let response = call(headers.clone(), "u", id).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
        assert!(
            !response
                .headers()
                .contains_key("access-control-allow-origin")
        );
        let body: serde_json::Value = serde_json::from_slice(
            &axum::body::to_bytes(response.into_body(), 4096)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(body["released"], true);
        assert_eq!(body.as_object().unwrap().len(), 4);
        assert!(!body.to_string().contains("userId"));
        assert!(!body.to_string().contains("accountName"));
        for (user, id) in [("u", "unknown"), ("u", ""), ("other", id)] {
            let response = call(headers.clone(), user, id).await;
            assert_eq!(response.status(), StatusCode::OK);
            let body: serde_json::Value = serde_json::from_slice(
                &axum::body::to_bytes(response.into_body(), 4096)
                    .await
                    .unwrap(),
            )
            .unwrap();
            assert_eq!(body["released"], false);
        }
        assert!(registry.user_drains.cancel("u", id));
        let response = call(headers, "u", id).await;
        let body: serde_json::Value = serde_json::from_slice(
            &axum::body::to_bytes(response.into_body(), 4096)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(
            body["released"], false,
            "a previously observed proof cannot survive cancellation"
        );
    }

    #[test]
    fn admin_routes_answer_only_an_unforwarded_loopback_peer() {
        let none = HeaderMap::new();
        let local: SocketAddr = "127.0.0.1:5000".parse().unwrap();
        let mapped: SocketAddr = "[::ffff:127.0.0.1]:5000".parse().unwrap();
        assert!(admin_peer(&none, local));
        assert!(admin_peer(&none, mapped));
        assert!(admin_peer(&none, "[::1]:5000".parse().unwrap()));
        // The box's Docker bridge: the port is published on the host's loopback only.
        assert!(admin_peer(&none, "172.18.0.1:5000".parse().unwrap()));
        for remote in ["100.64.1.2:5000", "172.64.1.2:443", "[2606:4700::1]:443"] {
            assert!(!admin_peer(&none, remote.parse().unwrap()), "{remote}");
        }
        // cloudflared dials from loopback; the edge's headers give it away.
        for header in FORWARDED_HEADERS {
            let mut forwarded = HeaderMap::new();
            forwarded.insert(header, HeaderValue::from_static("1.2.3.4"));
            assert!(!admin_peer(&forwarded, local), "{header}");
        }
    }

    #[tokio::test]
    async fn health_counts_running_chases_and_twaps_and_reports_draining() {
        tokio::task::LocalSet::new()
            .run_until(async {
                // Its settings read is set up wrong, which health shows and never turns red for.
                let reads = crate::risk_policy_read::PolicyReads::parse(Some("https://app.invalid/"), None);
                let registry = Arc::try_unwrap(crate::accounts::tests::registry()).ok().unwrap();
                let registry = Arc::new(registry.with_policy_reads(reads));
                let link = safe_cex_remote_signer::SignerLink::new(7, Arc::new(|_| true));
                let account =
                    crate::accounts::tests::held_account_counted(&registry, link, String::new(), None);
                tokio::time::sleep(Duration::from_millis(200)).await;
                let op = |op: &str, data: &str| {
                    let input = crate::algos::AlgoInput::Op {
                        op: op.into(),
                        data: data.into(),
                        origin: "test".into(),
                        twap_owner: account.twap_owner.snapshot(),
                        action: None,
                        signing: None,
                    };
                    account.algos.as_ref().unwrap().send(input).unwrap();
                };
                op(
                    "chaser:start",
                    r#"{"symbol":"BTCUSDT","size":0.01,"side":"buy","maxAttempts":1000,"reduceOnly":false,"delay":500,"origin":"web"}"#,
                );
                let market = r#"{"id":"BTCUSDT","symbol":"BTCUSDT","base":"BTC","quote":"USDT","active":true,"precision":{"amount":0.001,"price":0.1},"limits":{"amount":{"min":0.001,"max":1000},"leverage":{"min":1,"max":100}},"isPerpetual":true}"#;
                op(
                    "twap:start",
                    &format!(
                        r#"{{"accountName":"acct","activeMarket":{market},"size":0.1,"duration":600,"ordersCount":10,"side":"buy","chaserDelay":500,"reduceOnly":false,"randomnessPercentage":0,"useLimitOrders":false,"useChaserOrders":false,"origin":"web"}}"#
                    ),
                );
                tokio::time::sleep(Duration::from_millis(600)).await;
                let config = Config {
                    port: 0,
                    region: None,
                    release: None,
                    engine_threads: 1,
                    max_connections: 16,
                    max_public_per_ip: 2,
                    idle_timeout: Duration::from_secs(30),
                    resume_grace: Duration::from_secs(60),
                    account_flush: Duration::from_millis(60),
                    access: None,
        router_lease: Default::default(), box_lease: Default::default(),
                    idle_release_ttl: Duration::from_millis(crate::user_drain::DEFAULT_IDLE_RELEASE_TTL_MS),
                };
                let app = Arc::new(App {
                    registry: registry.clone(),
                    metrics: Arc::default(),
                    verifier: Arc::new(Verifier::new(crate::auth::PROXY_PUBLIC_KEY).unwrap()),
                    config,
                    started: Instant::now(),
                    public_per_ip: Mutex::default(),
                    closing: tokio::sync::watch::channel(false).0,
                });
                let read = async |app: &Arc<App>| {
                    let response = health(State(app.clone())).await;
                    let status = response.status().as_u16();
                    assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
                    let body = axum::body::to_bytes(response.into_body(), 1 << 16)
                        .await
                        .unwrap();
                    (
                        status,
                        serde_json::from_slice::<serde_json::Value>(&body).unwrap(),
                    )
                };
                let (status, body) = read(&app).await;
                assert_eq!(status, 200, "{body}");
                assert_eq!(body["ok"], true);
                assert_eq!(body["bootId"], registry.router_leases.boot_id());
                assert_eq!(body["draining"], false);
                assert_eq!(body["riskPolicyRead"], "misconfigured");
                assert_eq!(body["algos"], json!({"chases": 1, "twaps": 1}));
                // Process-lifetime typed receipt counts; the unknown rate is unknown/settled.
                assert!(body["typedOutcomes"]["settled"].is_u64(), "{body}");
                assert!(body["typedOutcomes"]["unknown"].is_u64(), "{body}");
                registry.start_drain();
                let (status, body) = read(&app).await;
                assert_eq!(status, 503, "a draining box takes no new users: {body}");
                assert_eq!(body["ok"], false);
                assert_eq!(body["draining"], true);
                assert_eq!(
                    body["algos"],
                    json!({"chases": 1, "twaps": 1}),
                    "the drain never stops them"
                );
            })
            .await;
    }

    #[test]
    fn an_idle_drop_names_its_socket_and_user() {
        assert_eq!(
            idle_dropped(7, Some("u1")),
            "idle socket dropped: socket 7 user u1"
        );
        assert_eq!(
            idle_dropped(8, None),
            "idle socket dropped: socket 8 user none"
        );
    }

    #[test]
    fn only_cloudflare_peers_may_name_the_client() {
        let mut headers = HeaderMap::new();
        headers.insert("cf-connecting-ip", HeaderValue::from_static("9.9.9.9"));
        let edge: SocketAddr = "172.64.1.2:443".parse().unwrap();
        let direct: SocketAddr = "5.6.7.8:443".parse().unwrap();
        assert_eq!(
            client_ip(&headers, edge),
            "9.9.9.9".parse::<IpAddr>().unwrap()
        );
        assert_eq!(
            client_ip(&headers, direct),
            direct.ip(),
            "a spoofed header is ignored"
        );
        let edge6: SocketAddr = "[2606:4700::1]:443".parse().unwrap();
        assert_eq!(
            client_ip(&headers, edge6),
            "9.9.9.9".parse::<IpAddr>().unwrap()
        );
    }
}

#[cfg(test)]
mod resident_movement_request_tests {
    use super::*;

    #[test]
    fn rebalance_start_parser_distinguishes_legacy_from_null_or_malformed_attempts() {
        assert!(
            user_request(br#"{"userId":"fixture","protectResidents":true}"#)
                .unwrap()
                .rebalance_attempt
                .is_none()
        );
        for invalid in [
            serde_json::Value::Null,
            json!([crate::state::boot_id(), "abcd", "abcd"]),
            json!({}),
            json!({"bootId":"bad boot","startToken":"abcd","attemptId":"abcd"}),
            json!({"bootId":"abcd","startToken":"","attemptId":"abcd"}),
        ] {
            let body = json!({"userId":"fixture","rebalanceAttempt":invalid}).to_string();
            assert_eq!(
                user_request(body.as_bytes()).err(),
                Some(StatusCode::BAD_REQUEST)
            );
        }
        let body = json!({"userId":"fixture","rebalanceAttempt":{
            "bootId":crate::state::boot_id(),"startToken":"abcd","attemptId":"abcd"
        }})
        .to_string();
        assert!(
            user_request(body.as_bytes())
                .unwrap()
                .rebalance_attempt
                .is_some()
        );
    }

    #[test]
    fn return_home_purpose_is_explicit_and_recovery_is_the_default() {
        let raw = br#"{"userId":"fixture","requestId":"aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa"}"#;
        assert!(matches!(
            idle_request(raw).unwrap().purpose,
            IdleReleasePurpose::Recovery
        ));
        for (purpose, valid) in [
            ("recovery", true),
            ("return-home", true),
            ("unknown", false),
        ] {
            let raw = format!(
                r#"{{"userId":"fixture","requestId":"aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa","purpose":"{purpose}"}}"#
            );
            assert_eq!(idle_request(raw.as_bytes()).is_ok(), valid);
        }
        assert!(
            !user_request(br#"{"userId":"fixture"}"#)
                .unwrap()
                .protect_residents
        );
        assert!(
            user_request(br#"{"userId":"fixture","protectResidents":true}"#)
                .unwrap()
                .protect_residents
        );
        assert!(user_request(br#"{"userId":"fixture","protectResidents":"true"}"#).is_err());
    }
}
