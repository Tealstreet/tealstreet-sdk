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
use std::time::Duration;
use tealstreet_events::v1::{
    self, AccountBody, AccountEventV1, AccountKind, AccountRef, BoxFrame, EventClass, EventMeta,
    HubFrame, Source as EventSource, Stream, T1, V1,
};
use tokio::time::Instant;
use tokio_tungstenite::tungstenite::Message;

mod interest;
mod positions;
#[cfg(test)]
mod tests;

use interest::{Applied, Gaps, Leases};
use positions::Projection;

/// How often leases are checked and watched stores read for a change. A send
/// due at its cadence wakes the link at that moment instead (`Leases::next_due`).
pub const TICK: Duration = Duration::from_secs(1);
/// The link never polls more often than this, whatever falls due.
pub const MIN_WAKE: Duration = Duration::from_millis(50);
/// One socket write; a slower one closes the link.
pub const SEND_TIMEOUT: Duration = Duration::from_secs(10);
/// One account's store read; a slower one sends nothing this tick.
pub const READ_TIMEOUT: Duration = Duration::from_secs(1);
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
pub const FIRST_BACKOFF: Duration = Duration::from_secs(1);
pub const MAX_BACKOFF: Duration = Duration::from_secs(60);
/// Hub frames one poll applies before it services a due ping and its step,
/// so sustained hub traffic cannot starve either.
pub const MAX_READS_PER_POLL: usize = 32;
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
        // The bearer is the host-notify one: it goes only to the host it was issued for (§7).
        if url.host_str() != host_notify.url.host_str() {
            return Err(
                "TEALSTREET_EVENT_LINK_URL must name TEALSTREET_HOST_NOTIFY_URL's host".into(),
            );
        }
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
    /// Still the same lease epoch, unfenced, the same account and the same
    /// epoch: checked right before sending, after every awaited read.
    pub current: Box<dyn Fn() -> bool + Send + Sync>,
}

/// Reads an owner's accounts on this box: every one, or only the digests given
/// when no lease covers them all. The registry in production.
pub(crate) type Source = Arc<
    dyn Fn(String, Option<Vec<String>>) -> Pin<Box<dyn Future<Output = Vec<Observation>> + Send>>
        + Send
        + Sync,
>;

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
    // Leases outlive a link (§8): they lapse on their own, and the hub re-sends on `hello`.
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

/// How a wait ended: its step finished, a ping fell due, or a lease was added
/// (only waits that allow interruption return the last two).
enum Waited<T> {
    Done(T),
    PingDue,
    Leased,
}

/// One link to the hub. The session task alone owns the socket and both reads
/// and writes it from one poll loop: every hub frame is applied as soon as it
/// is read, and a frame is decided synchronously right before `start_send`,
/// which commits it to the socket's own write buffer. Nothing read waits in a
/// queue, and nothing decided waits behind a frame read later.
struct Session<S> {
    socket: S,
    /// The hub counts as heard until then: 45 s after the last frame was read.
    heard_until: Instant,
    silence: Pin<Box<tokio::time::Sleep>>,
    /// Keepalive pings, sent while idle, while reading stores and between writes.
    ping: tokio::time::Interval,
    /// A lease was added: read at once rather than at the next poll.
    poll_now: bool,
}

impl<S, E> Session<S>
where
    S: futures_util::Sink<Message> + futures_util::Stream<Item = Result<Message, E>> + Unpin,
{
    fn new(socket: S) -> Self {
        let heard_until = Instant::now() + Duration::from_millis(v1::LINK_SILENT_MS);
        let mut ping = tokio::time::interval(Duration::from_millis(v1::LINK_PING_MS));
        ping.reset();
        Self {
            socket,
            heard_until,
            silence: Box::pin(tokio::time::sleep_until(heard_until)),
            ping,
            poll_now: true,
        }
    }

    /// Applies one frame read at `received`. Silence is inclusive: a frame read
    /// at or after the deadline ends the link rather than reviving it.
    fn read(
        &mut self,
        message: Message,
        received: Instant,
        leases: &mut Leases,
        gaps: &Mutex<Gaps>,
    ) -> Result<(), &'static str> {
        if received >= self.heard_until {
            return Err("hub silent");
        }
        self.heard_until = received + Duration::from_millis(v1::LINK_SILENT_MS);
        self.silence.as_mut().reset(self.heard_until);
        match message {
            Message::Text(text) => self.poll_now |= receive(text.as_str(), received, leases, gaps),
            Message::Close(_) => return Err("closed by hub"),
            _ => {}
        }
        Ok(())
    }

    /// Waits for `step` while reading and applying hub frames: each poll first
    /// applies up to `MAX_READS_PER_POLL` readable frames, then judges silence
    /// inclusively, before `step` may finish. With `on_lease`, a new lease
    /// ends the wait; with `on_ping`, a due ping does (ahead of `step`), so the
    /// caller can act on it.
    async fn wait<T>(
        &mut self,
        leases: &mut Leases,
        gaps: &Mutex<Gaps>,
        (on_lease, on_ping): (bool, bool),
        mut step: impl FnMut(&mut S, &mut std::task::Context<'_>) -> std::task::Poll<Result<T, ()>>,
    ) -> Result<Waited<T>, &'static str> {
        use std::task::Poll;
        std::future::poll_fn(|cx| {
            for read in 0.. {
                if read == MAX_READS_PER_POLL {
                    // More may be waiting: come back for them after the rest.
                    cx.waker().wake_by_ref();
                    break;
                }
                match self.socket.poll_next_unpin(cx) {
                    Poll::Ready(Some(Ok(message))) => {
                        if let Err(why) = self.read(message, Instant::now(), leases, gaps) {
                            return Poll::Ready(Err(why));
                        }
                    }
                    Poll::Ready(Some(Err(_)) | None) => return Poll::Ready(Err("read ended")),
                    Poll::Pending => break,
                }
            }
            if Instant::now() >= self.heard_until {
                return Poll::Ready(Err("hub silent"));
            }
            if on_lease && self.poll_now {
                return Poll::Ready(Ok(Waited::Leased));
            }
            if on_ping && self.ping.poll_tick(cx).is_ready() {
                return Poll::Ready(Ok(Waited::PingDue));
            }
            if let Poll::Ready(done) = step(&mut self.socket, cx) {
                return Poll::Ready(done.map(Waited::Done).map_err(|()| "send failed"));
            }
            if self.silence.as_mut().poll(cx).is_ready() {
                return Poll::Ready(Err("hub silent"));
            }
            Poll::Pending
        })
        .await
    }

    /// One write (a frame or a ping): wait, reading meanwhile, until the socket
    /// has flushed and is ready; then, with no await in between, check silence,
    /// let `build` decide under the current leases (it may decline), and hand
    /// the frame to `start_send`; then flush, reading meanwhile. The whole
    /// write has `SEND_TIMEOUT`.
    async fn write(
        &mut self,
        leases: &mut Leases,
        gaps: &Mutex<Gaps>,
        build: impl FnOnce(&Leases) -> Option<Message>,
    ) -> Result<bool, &'static str> {
        use std::task::Poll;
        let deadline = Instant::now() + SEND_TIMEOUT;
        let ready = self.wait(leases, gaps, (false, false), |socket, cx| {
            match socket.poll_flush_unpin(cx) {
                Poll::Ready(Ok(())) => socket.poll_ready_unpin(cx).map_err(drop),
                Poll::Ready(Err(_)) => Poll::Ready(Err(())),
                Poll::Pending => Poll::Pending,
            }
        });
        tokio::time::timeout_at(deadline, ready)
            .await
            .map_err(|_| "send failed")??;
        let now = Instant::now();
        if now >= self.heard_until {
            return Err("hub silent");
        }
        leases.expire(now);
        let Some(message) = build(leases) else {
            return Ok(false);
        };
        self.socket
            .start_send_unpin(message)
            .map_err(|_| "send failed")?;
        let flush = self.wait(leases, gaps, (false, false), |socket, cx| {
            socket.poll_flush_unpin(cx).map_err(drop)
        });
        tokio::time::timeout_at(deadline, flush)
            .await
            .map_err(|_| "send failed")??;
        Ok(true)
    }

    async fn ping(&mut self, leases: &mut Leases, gaps: &Mutex<Gaps>) -> Result<(), &'static str> {
        self.write(leases, gaps, |_| Some(Message::Ping(Default::default())))
            .await
            .map(drop)
    }

    /// Sends a keepalive ping if one is due, so a long batch never holds it back.
    async fn ping_if_due(
        &mut self,
        leases: &mut Leases,
        gaps: &Mutex<Gaps>,
    ) -> Result<(), &'static str> {
        if futures_util::FutureExt::now_or_never(self.ping.tick()).is_some() {
            self.ping(leases, gaps).await?;
        }
        Ok(())
    }

    async fn drive(
        &mut self,
        source: &Source,
        leases: &mut Leases,
        gaps: &Mutex<Gaps>,
        tick: Duration,
    ) -> &'static str {
        let mut next_poll = Instant::now();
        let mut served = next_poll.checked_sub(MIN_WAKE).unwrap_or(next_poll);
        loop {
            if std::mem::take(&mut self.poll_now) {
                next_poll = Instant::now();
            }
            // A deadline already past at the last poll (an account that missed
            // its read) waits for the next change poll, never a 50 ms spin.
            let wake = leases
                .next_due(served)
                .map_or(next_poll, |due| due.min(next_poll))
                .max(served + MIN_WAKE);
            let mut sleep = Box::pin(tokio::time::sleep_until(wake));
            let waited = self
                .wait(leases, gaps, (true, true), |_, cx| {
                    sleep.as_mut().poll(cx).map(Ok)
                })
                .await;
            let result = match waited {
                Err(why) => return why,
                Ok(Waited::Leased) => Ok(()),
                Ok(Waited::PingDue) => self.ping(leases, gaps).await,
                Ok(Waited::Done(())) => {
                    served = Instant::now();
                    next_poll = served + tick;
                    self.serve(source, leases, gaps).await
                }
            };
            if let Err(why) = result {
                return why;
            }
        }
    }

    /// One poll: read each watched owner's accounts (all at once, so one slow
    /// store delays no other) while reading the hub and pinging, then send what
    /// is due, then any gap. Each frame is decided at its own write.
    async fn serve(
        &mut self,
        source: &Source,
        leases: &mut Leases,
        gaps: &Mutex<Gaps>,
    ) -> Result<(), &'static str> {
        leases.expire(Instant::now());
        let reads = leases.owners().into_iter().map(|owner| {
            let read = source(owner.clone(), leases.selection(&owner));
            async move { (owner, read.await) }
        });
        let mut reads = Box::pin(futures_util::future::join_all(reads));
        let read = loop {
            let waited = self
                .wait(leases, gaps, (false, true), |_, cx| {
                    reads.as_mut().poll(cx).map(Ok)
                })
                .await?;
            match waited {
                Waited::Done(read) => break read,
                Waited::PingDue => self.ping(leases, gaps).await?,
                // A new lease waits for the next poll, which `drive` starts at once.
                Waited::Leased => {}
            }
        };
        for (owner, observations) in read {
            leases.expire(Instant::now());
            let observations: Vec<_> = observations.into_iter().filter(|o| (o.current)()).collect();
            for (index, _) in leases.due(&owner, &observations, Instant::now()) {
                self.ping_if_due(leases, gaps).await?;
                let observation = &observations[index];
                let mut decided = None;
                let build = |leases: &Leases| {
                    let &(_, t1) = leases
                        .due(&owner, std::slice::from_ref(observation), Instant::now())
                        .first()?;
                    if !(observation.current)() {
                        return None;
                    }
                    let frame = BoxFrame::State {
                        envelope: Box::new(state_event(&owner, observation, t1)),
                    };
                    if let Err(why) = frame.validate() {
                        Log::warn(&format!(
                            "event link: positions frame not sent ({why:?}): {frame:?}"
                        ));
                        return None;
                    }
                    decided = Some((t1, leases.watch(&owner, &observation.account.digest)));
                    Some(Message::text(serde_json::to_string(&frame).ok()?))
                };
                if self.write(leases, gaps, build).await? {
                    let (t1, watch) = decided.expect("a written frame was decided");
                    // Cadence and change count from this, unless this account's
                    // watch was withdrawn or replaced while it was in flight.
                    leases.record(&owner, observation, t1, Instant::now(), &watch);
                }
            }
        }
        let pending = gaps.lock().unwrap().unsent();
        for gap in pending {
            let frame = BoxFrame::Gap(gap);
            if let Err(why) = frame.validate() {
                Log::warn(&format!("event link: gap not sent ({why:?}): {frame:?}"));
                continue;
            }
            self.ping_if_due(leases, gaps).await?;
            let message = Message::text(serde_json::to_string(&frame).map_err(|_| "send failed")?);
            self.write(leases, gaps, |_| Some(message)).await?;
        }
        Ok(())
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
    let Ok(hello) = serde_json::to_string(&hello) else {
        return "hello failed";
    };
    let sent = tokio::time::timeout(SEND_TIMEOUT, socket.send(Message::text(hello))).await;
    if !matches!(sent, Ok(Ok(()))) {
        return "hello failed";
    }
    leases.reconnected();
    gaps.lock().unwrap().reconnected();
    Session::new(socket).drive(source, leases, gaps, tick).await
}

/// Applies one hub frame. True when a lease was added, so the link reads at once.
fn receive(text: &str, received: Instant, leases: &mut Leases, gaps: &Mutex<Gaps>) -> bool {
    let Ok(frame) = serde_json::from_str::<HubFrame>(text) else {
        Log::warn("event link: unreadable hub frame dropped");
        return false;
    };
    if frame.validate().is_err() {
        Log::warn(&format!("event link: invalid hub frame dropped: {frame:?}"));
        return false;
    }
    match frame {
        HubFrame::Interest(interest) => match leases.apply(&interest, received) {
            Applied::Leased => return true,
            Applied::Withdrawn => {}
            Applied::Ignored => {
                Log::info(&format!("event link: interest not served: {interest:?}"));
            }
        },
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
    false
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
/// account. A new account object (a restart, a move, a rebuild) or any change
/// of its resident signer (an upgrade, a return, a re-claim, even several
/// between two reads) is a new resident: it is keyed by the signing generation.
struct Epochs {
    prefix: String,
    next: AtomicU64,
    /// By account digest: the resident, its signing generation, its counter.
    seen: Mutex<HashMap<String, Resident>>,
}

type Resident = (Weak<Account>, u64, u64);

impl Epochs {
    fn new(box_id: &str) -> Self {
        Self {
            prefix: format!("{box_id}:{}", crate::state::boot_id()),
            next: AtomicU64::new(1),
            seen: Mutex::new(HashMap::new()),
        }
    }

    fn of(&self, digest: &str, account: &Arc<Account>) -> String {
        let generation = account.signing_generation();
        let mut seen = self.seen.lock().unwrap();
        seen.retain(|_, (resident, ..)| resident.strong_count() > 0);
        let n = match seen.get(digest) {
            Some((resident, seen_generation, n))
                if std::ptr::eq(resident.as_ptr(), Arc::as_ptr(account))
                    && *seen_generation == generation =>
            {
                *n
            }
            _ => {
                let n = self.next.fetch_add(1, Ordering::Relaxed);
                seen.insert(digest.to_owned(), (Arc::downgrade(account), generation, n));
                n
            }
        };
        format!("{}:{n}", self.prefix)
    }
}

fn registry_source(registry: Arc<Registry>, box_id: String) -> Source {
    let epochs = Arc::new(Epochs::new(&box_id));
    Arc::new(move |owner: String, selection: Option<Vec<String>>| {
        let registry = registry.clone();
        let epochs = epochs.clone();
        Box::pin(async move { observe(registry, epochs, owner, selection).await })
    })
}

/// The owner's lease epoch and generation, if this box holds a lease with an
/// epoch that is neither fenced nor expired (an unenforced lease past its
/// expiry still reads unfenced, so `would_fence` is checked too). A renewal
/// keeps both; a fence or a new lease changes them.
fn lease_custody(registry: &Registry, owner: &str) -> Option<(u64, u64)> {
    let status = registry.router_leases.lookup(owner)?.status();
    (!status.fenced && !status.would_fence)
        .then_some(status.owner_epoch)
        .flatten()
        .map(|epoch| (epoch, status.generation))
}

/// A DELEGATED resident still running: §22 keeps COSIGNED and LOCAL accounts
/// off the v1 account plane.
///
/// It must also still hold the router grant it was registered under
/// (`Running::lease_current`), whether leases are enforced or only shadowed: a
/// resident that outlived a fence or an owner-epoch change keeps a retired
/// generation, so a newer grant never makes it current.
fn delegated_resident(account: &Account) -> bool {
    account.signing_generation().is_multiple_of(2)
        && account.delegated().is_some()
        && account.handle.disposal_cause().is_none()
        && account.running.lease_current()
}

/// Every DELEGATED resident `owner` has on this box, under the owner's router
/// lease. No lease, a fenced one or one with no epoch yet
/// answers nothing: a per-account stream names its lease's `ownerEpoch` (§6.4).
/// Each observation carries the check `serve` runs again just before sending.
async fn observe(
    registry: Arc<Registry>,
    epochs: Arc<Epochs>,
    owner: String,
    selection: Option<Vec<String>>,
) -> Vec<Observation> {
    let Some(custody) = lease_custody(&registry, &owner) else {
        return Vec::new();
    };
    let reads = registry
        .event_link_accounts(&owner)
        .into_iter()
        .filter(|account| delegated_resident(account))
        .map(|account| (account.notify_scope(), account))
        .filter(|(scope, _)| {
            selection
                .as_ref()
                .is_none_or(|digests| digests.contains(&scope.account_digest))
        })
        .map(|(scope, account)| {
            let epoch = epochs.of(&scope.account_digest, &account);
            let current = {
                let (registry, epochs, owner) = (registry.clone(), epochs.clone(), owner.clone());
                let (account, digest, epoch) =
                    (account.clone(), scope.account_digest.clone(), epoch.clone());
                move || {
                    lease_custody(&registry, &owner) == Some(custody)
                        && delegated_resident(&account)
                        && registry
                            .event_link_accounts(&owner)
                            .iter()
                            .any(|held| Arc::ptr_eq(held, &account))
                        && epochs.of(&digest, &account) == epoch
                }
            };
            async move {
                // Stamped in the engine turn that reads the rows (§8 `observedAt`).
                let read = account
                    .handle
                    .read(|store| (crate::accounts::now_ms(), positions::read(store)));
                let (observed_at, positions) = tokio::time::timeout(READ_TIMEOUT, read)
                    .await
                    .ok()
                    .flatten()?;
                Some(Observation {
                    account: AccountRef {
                        digest: scope.account_digest,
                        venue: scope.venue,
                    },
                    epoch,
                    owner_epoch: custody.0,
                    observed_at,
                    positions,
                    current: Box::new(current),
                })
            }
        });
    futures_util::future::join_all(reads)
        .await
        .into_iter()
        .flatten()
        .collect()
}
