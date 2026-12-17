//! The box's end of the realtime events link (REALTIME_EVENTS_v1 §7, §8): one
//! WebSocket to the news-gateway hub at `wss://<host-notify host>/internal/events`,
//! with the host-notify bearer and `X-Tealstreet-Box`. It says `hello`, keeps
//! the hub's interest leases, and sends each watched owner's `positions` state
//! at the lease's cadence and at once on a change. Frames are the events
//! crate's `BoxFrame`/`HubFrame`; T1 amounts go only under a lease asking for
//! them. No key, order id, label or free text has a field to travel in.
use crate::accounts::{Account, Registry};
use crate::state::Log;
use futures_util::{SinkExt, StreamExt};
use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};
use tealstreet_events::v1::{
    self, AccountBody, AccountEventV1, AccountKind, AccountRef, BoxFrame, EventClass, EventMeta,
    HubFrame, Source as EventSource, Stream, T1, V1,
};
use tokio_tungstenite::tungstenite::Message;

mod interest;
mod positions;
#[cfg(test)]
mod tests;

use interest::{Applied, Gaps, Leases};
use positions::Projection;

/// How often leases are checked and watched stores read for a change.
pub const TICK: Duration = Duration::from_secs(1);
/// One account's store read; a slower one sends nothing this tick.
pub const READ_TIMEOUT: Duration = Duration::from_secs(1);
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
pub const FIRST_BACKOFF: Duration = Duration::from_secs(1);
pub const MAX_BACKOFF: Duration = Duration::from_secs(60);
/// A hub frame larger than this closes the link.
pub const MAX_HUB_FRAME: usize = 64 * 1024;

/// Startup-only environment: on wherever host notifications are, at the same
/// host. `TEALSTREET_EVENT_LINK_URL` overrides the URL, or `off` turns it off.
#[derive(Clone)]
pub struct Config {
    url: reqwest::Url,
    token: String,
    box_id: String,
}

impl std::fmt::Debug for Config {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Config")
            .field("url", &self.url.as_str())
            .field("token", &"<redacted>")
            .field("box_id", &self.box_id)
            .finish()
    }
}

impl Config {
    pub fn from_env(
        host_notify: Option<&crate::host_notify::Config>,
    ) -> Result<Option<Self>, String> {
        let url = std::env::var("TEALSTREET_EVENT_LINK_URL")
            .ok()
            .filter(|value| !value.is_empty());
        Self::parse(url.as_deref(), host_notify)
    }

    pub fn parse(
        url: Option<&str>,
        host_notify: Option<&crate::host_notify::Config>,
    ) -> Result<Option<Self>, String> {
        if url == Some("off") {
            return Ok(None);
        }
        let Some(host_notify) = host_notify else {
            return match url {
                None => Ok(None),
                Some(_) => Err(
                    "TEALSTREET_EVENT_LINK_URL needs TEALSTREET_HOST_NOTIFY_URL and its token"
                        .into(),
                ),
            };
        };
        let invalid = || {
            "TEALSTREET_EVENT_LINK_URL must be a wss URL (ws only for loopback) or off".to_owned()
        };
        let url = match url {
            Some(url) => reqwest::Url::parse(url).map_err(|_| invalid())?,
            None => {
                let mut url = host_notify.url.clone();
                let scheme = if url.scheme() == "https" { "wss" } else { "ws" };
                url.set_scheme(scheme).map_err(|()| invalid())?;
                url.set_path(v1::LINK_PATH);
                url.set_query(None);
                url
            }
        };
        let loopback = matches!(url.host_str(), Some("127.0.0.1" | "localhost" | "[::1]"));
        if !(url.scheme() == "wss" || url.scheme() == "ws" && loopback)
            || !url.username().is_empty()
            || url.password().is_some()
            || url.fragment().is_some()
        {
            return Err(invalid());
        }
        Ok(Some(Self {
            url,
            token: host_notify.token.clone(),
            box_id: host_notify.box_id.clone(),
        }))
    }
}

/// One account's `positions`, read in one engine turn.
pub(crate) struct Observation {
    pub account: AccountRef,
    pub epoch: String,
    /// The owner's router lease epoch; a box without a lease observes nothing.
    pub owner_epoch: u64,
    pub observed_at: u64,
    pub positions: Projection,
}

/// Reads an owner's accounts on this box. The registry in production.
pub(crate) type Source =
    Arc<dyn Fn(String) -> Pin<Box<dyn Future<Output = Vec<Observation>> + Send>> + Send + Sync>;

/// The running link. Dropping it stops the link.
pub struct EventLink {
    gaps: Arc<Mutex<Gaps>>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for EventLink {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl EventLink {
    pub fn start(config: Config, registry: Arc<Registry>) -> Self {
        let source = registry_source(registry, config.box_id.clone());
        Self::start_with(config, source, TICK)
    }

    pub(crate) fn start_with(config: Config, source: Source, tick: Duration) -> Self {
        let gaps = Arc::new(Mutex::new(Gaps::default()));
        let task = tokio::spawn(run(config, source, gaps.clone(), tick));
        Self { gaps, task }
    }

    /// Names transitions `from..=to` of an epoch the outbox evicted (§7). It
    /// is kept, widened in place, until the hub acks it. False when full.
    pub fn report_gap(
        &self,
        owner: &str,
        account: AccountRef,
        epoch: &str,
        from: u64,
        to: u64,
        reason: &str,
    ) -> bool {
        self.gaps
            .lock()
            .unwrap()
            .report(owner, account, epoch, from, to, reason)
    }
}

async fn run(config: Config, source: Source, gaps: Arc<Mutex<Gaps>>, tick: Duration) {
    let _ = rustls::crypto::ring::default_provider().install_default();
    // Leases outlive a link: they expire on their own, and the hub re-sends on `hello`.
    let mut leases = Leases::default();
    let mut backoff = FIRST_BACKOFF;
    loop {
        match connect(&config).await {
            Ok(socket) => {
                Log::info("event link connected");
                let started = Instant::now();
                let end = session(socket, &config, &source, &mut leases, &gaps, tick).await;
                Log::info(&format!("event link closed: {end}"));
                if started.elapsed() >= MAX_BACKOFF {
                    backoff = FIRST_BACKOFF;
                }
            }
            Err(why) => Log::warn(&format!("event link connect failed: {why}")),
        }
        tokio::time::sleep(jitter(backoff)).await;
        backoff = (backoff * 2).min(MAX_BACKOFF);
    }
}

type Socket =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

async fn connect(config: &Config) -> Result<Socket, String> {
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    use tokio_tungstenite::tungstenite::http::HeaderValue;
    let mut request = config
        .url
        .as_str()
        .into_client_request()
        .map_err(|_| "invalid link URL".to_owned())?;
    let mut authorization = HeaderValue::from_str(&format!("Bearer {}", config.token))
        .map_err(|_| "host-notify token is not a header value".to_owned())?;
    authorization.set_sensitive(true);
    request.headers_mut().insert("authorization", authorization);
    request.headers_mut().insert(
        "x-tealstreet-box",
        HeaderValue::from_str(&config.box_id).map_err(|_| "box id is not a header value")?,
    );
    let limits = tokio_tungstenite::tungstenite::protocol::WebSocketConfig::default()
        .max_message_size(Some(MAX_HUB_FRAME))
        .max_frame_size(Some(MAX_HUB_FRAME));
    let connecting = tokio_tungstenite::connect_async_with_config(request, Some(limits), true);
    match tokio::time::timeout(CONNECT_TIMEOUT, connecting).await {
        Ok(Ok((socket, _))) => Ok(socket),
        Ok(Err(error)) => Err(error.to_string()),
        Err(_) => Err("timed out".into()),
    }
}

async fn session(
    mut socket: Socket,
    config: &Config,
    source: &Source,
    leases: &mut Leases,
    gaps: &Mutex<Gaps>,
    tick: Duration,
) -> &'static str {
    let hello = BoxFrame::Hello {
        box_id: config.box_id.clone(),
        boot: crate::state::boot_id().to_owned(),
        protocol: v1::LINK_PROTOCOL,
    };
    if send(&mut socket, &hello).await.is_err() {
        return "hello failed";
    }
    leases.reconnected();
    gaps.lock().unwrap().reconnected();
    let mut heard = Instant::now();
    let mut ping = tokio::time::interval(Duration::from_millis(v1::LINK_PING_MS));
    ping.reset();
    let mut ticker = tokio::time::interval(tick);
    loop {
        tokio::select! {
            message = socket.next() => {
                let Some(Ok(message)) = message else {
                    return "read ended";
                };
                heard = Instant::now();
                match message {
                    Message::Text(text) => receive(text.as_str(), leases, gaps),
                    Message::Close(_) => return "closed by hub",
                    _ => {}
                }
            }
            _ = ping.tick() => {
                if heard.elapsed() >= Duration::from_millis(v1::LINK_SILENT_MS) {
                    return "hub silent";
                }
                if socket.send(Message::Ping(Default::default())).await.is_err() {
                    return "ping failed";
                }
            }
            _ = ticker.tick() => {
                if serve(&mut socket, source, leases, gaps).await.is_err() {
                    return "send failed";
                }
            }
        }
    }
}

fn receive(text: &str, leases: &mut Leases, gaps: &Mutex<Gaps>) {
    let Ok(frame) = serde_json::from_str::<HubFrame>(text) else {
        Log::warn("event link: unreadable hub frame dropped");
        return;
    };
    if frame.validate().is_err() {
        Log::warn(&format!("event link: invalid hub frame dropped: {frame:?}"));
        return;
    }
    match frame {
        HubFrame::Interest(interest) => {
            if let Applied::Ignored = leases.apply(&interest, Instant::now()) {
                Log::info(&format!("event link: interest not served: {interest:?}"));
            }
        }
        HubFrame::Slow { state_floor_ms } => leases.slow(state_floor_ms),
        HubFrame::Ack { ids, refused } => {
            if !refused.is_empty() {
                Log::warn(&format!(
                    "event link: hub refused {} frame(s)",
                    refused.len()
                ));
            }
            gaps.lock()
                .unwrap()
                .ack(ids.iter().chain(refused.iter().map(|r| &r.id)));
        }
        HubFrame::Unknown => {}
    }
}

/// One tick: expire leases, read each watched owner's accounts (all owners at
/// once, so one slow store delays no other), send what is due, then any gap.
async fn serve(
    socket: &mut Socket,
    source: &Source,
    leases: &mut Leases,
    gaps: &Mutex<Gaps>,
) -> Result<(), ()> {
    leases.expire(Instant::now());
    let owners = leases.owners();
    let reads = owners.into_iter().map(|owner| {
        let read = source(owner.clone());
        async move { (owner, read.await) }
    });
    for (owner, observations) in futures_util::future::join_all(reads).await {
        for (index, t1) in leases.due(&owner, &observations, Instant::now()) {
            let frame = BoxFrame::State {
                envelope: Box::new(state_event(&owner, &observations[index], t1)),
            };
            if let Err(why) = frame.validate() {
                Log::warn(&format!(
                    "event link: positions frame not sent ({why:?}): {frame:?}"
                ));
                continue;
            }
            send(socket, &frame).await?;
        }
    }
    let pending = gaps.lock().unwrap().unsent();
    for gap in pending {
        send(socket, &BoxFrame::Gap(gap)).await?;
    }
    Ok(())
}

async fn send(socket: &mut Socket, frame: &BoxFrame) -> Result<(), ()> {
    let text = serde_json::to_string(frame).map_err(|_| ())?;
    socket.send(Message::text(text)).await.map_err(|_| ())
}

/// A `positions` state frame. State is never stored, so its id only has to be
/// unique: the epoch, the observation time and a per-boot frame counter.
fn state_event(owner: &str, observation: &Observation, t1: bool) -> AccountEventV1 {
    static FRAMES: AtomicU64 = AtomicU64::new(0);
    let key = format!(
        "{}:{}:{}",
        observation.epoch,
        observation.observed_at,
        FRAMES.fetch_add(1, Ordering::Relaxed)
    );
    AccountEventV1 {
        owner: owner.to_owned(),
        meta: EventMeta {
            v: V1,
            id: v1::event_id(
                owner,
                &observation.account.digest,
                AccountKind::Positions,
                &key,
            ),
            class: EventClass::State,
            account: Some(observation.account.clone()),
            stream: Some(Stream {
                epoch: Some(observation.epoch.clone()),
                owner_epoch: Some(observation.owner_epoch),
                seq: None,
                as_of_seq: None,
            }),
            occurred_at: None,
            observed_at: observation.observed_at,
            source: EventSource::System,
            correlation: None,
            causation: None,
            replayed: false,
            client_present: None,
            collapse_key: None,
        },
        body: AccountBody::Positions {
            t0: observation.positions.t0.clone(),
            t1: if t1 {
                T1::Present(observation.positions.t1.clone())
            } else {
                T1::Absent
            },
        },
        push: None,
    }
}

fn jitter(backoff: Duration) -> Duration {
    let mut byte = [0u8; 1];
    let _ = getrandom::getrandom(&mut byte);
    backoff / 2 + backoff / 2 * u32::from(byte[0]) / 255
}

/// Epochs (§6.4): `box:boot:n`, `n` raised whenever a resident starts on an
/// account. A new account object (a restart, a move, a rebuild) or a change of
/// signing mode (an in-place upgrade or return) is a new resident.
struct Epochs {
    prefix: String,
    next: AtomicU64,
    /// By account digest: the resident, whether it was DELEGATED, its counter.
    seen: Mutex<HashMap<String, Resident>>,
}

type Resident = (Weak<Account>, bool, u64);

impl Epochs {
    fn new(box_id: &str) -> Self {
        Self {
            prefix: format!("{box_id}:{}", crate::state::boot_id()),
            next: AtomicU64::new(1),
            seen: Mutex::new(HashMap::new()),
        }
    }

    fn of(&self, digest: &str, account: &Arc<Account>) -> String {
        let delegated = account.delegated().is_some();
        let mut seen = self.seen.lock().unwrap();
        seen.retain(|_, (resident, ..)| resident.strong_count() > 0);
        let n = match seen.get(digest) {
            Some((resident, mode, n))
                if std::ptr::eq(resident.as_ptr(), Arc::as_ptr(account)) && *mode == delegated =>
            {
                *n
            }
            _ => {
                let n = self.next.fetch_add(1, Ordering::Relaxed);
                seen.insert(digest.to_owned(), (Arc::downgrade(account), delegated, n));
                n
            }
        };
        format!("{}:{n}", self.prefix)
    }
}

fn registry_source(registry: Arc<Registry>, box_id: String) -> Source {
    let epochs = Arc::new(Epochs::new(&box_id));
    Arc::new(move |owner: String| {
        let registry = registry.clone();
        let epochs = epochs.clone();
        Box::pin(async move { observe(&registry, &epochs, &owner).await })
    })
}

/// Every private account `owner` has on this box, both signing modes, under
/// the owner's router lease. No lease, a fenced one or one with no epoch yet
/// answers nothing: a per-account stream names its lease's `ownerEpoch` (§6.4).
async fn observe(registry: &Registry, epochs: &Epochs, owner: &str) -> Vec<Observation> {
    let Some(status) = registry.router_leases.lookup(owner).map(|l| l.status()) else {
        return Vec::new();
    };
    let (false, Some(owner_epoch)) = (status.fenced, status.owner_epoch) else {
        return Vec::new();
    };
    let reads = registry
        .event_link_accounts(owner)
        .into_iter()
        .map(|account| {
            let scope = account.notify_scope();
            let epoch = epochs.of(&scope.account_digest, &account);
            async move {
                let observed_at = crate::accounts::now_ms();
                let read = account.handle.read(positions::read);
                let positions = tokio::time::timeout(READ_TIMEOUT, read)
                    .await
                    .ok()
                    .flatten()?;
                Some(Observation {
                    account: AccountRef {
                        digest: scope.account_digest,
                        venue: scope.venue,
                    },
                    epoch,
                    owner_epoch,
                    observed_at,
                    positions,
                })
            }
        });
    futures_util::future::join_all(reads)
        .await
        .into_iter()
        .flatten()
        .collect()
}
