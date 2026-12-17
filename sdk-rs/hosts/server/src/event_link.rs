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

/// Where frames go: the socket's write half, or a test's fake writer.
trait Sink: futures_util::Sink<Message> + Unpin {}
impl<S: futures_util::Sink<Message> + Unpin> Sink for S {}

/// What the reader task saw: a hub text frame, any other frame (a ping or a
/// pong, which still proves the hub is there), or the end of the link.
enum Inbound {
    /// With when it was read off the socket, which a lease runs from.
    Text(String, Instant),
    /// Any other frame (a ping or a pong), with when it was read.
    Heard(Instant),
    Ended(&'static str),
}

/// Hub frames, read by their own task so a withdrawal or a T1 downgrade takes
/// effect while the box is reading stores or writing (`Inbox::drain`).
struct Inbox {
    frames: tokio::sync::mpsc::Receiver<Inbound>,
    silence: Pin<Box<tokio::time::Sleep>>,
    /// Keepalive pings, also sent while a poll reads stores and between writes.
    ping: tokio::time::Interval,
    /// The hub counts as heard until then (45 s after the last frame was read).
    heard_until: Instant,
    /// A lease was added: read at once rather than at the next poll.
    poll_now: bool,
}

impl Inbox {
    fn apply(
        &mut self,
        inbound: Inbound,
        leases: &mut Leases,
        gaps: &Mutex<Gaps>,
    ) -> Result<(), &'static str> {
        // Silence counts from when the frame was read, not when it was applied:
        // a frame queued in time keeps the link, a frame read after the hub was
        // already silent ends it, and late processing adds nothing.
        if let Inbound::Text(_, received) | Inbound::Heard(received) = &inbound {
            if *received > self.heard_until {
                return Err("hub silent");
            }
            self.heard_until = *received + Duration::from_millis(v1::LINK_SILENT_MS);
            self.silence.as_mut().reset(self.heard_until);
        }
        match inbound {
            Inbound::Text(text, received) => {
                self.poll_now |= receive(&text, received, leases, gaps);
            }
            Inbound::Heard(_) => {}
            Inbound::Ended(why) => return Err(why),
        }
        Ok(())
    }

    /// Waits on part of a write while applying hub frames, and ends with the
    /// session when the hub has been silent too long. Queued hub frames are
    /// applied before silence is judged, so they never let it expire.
    async fn guarded(
        &mut self,
        step: impl Future<Output = Result<(), ()>>,
        leases: &mut Leases,
        gaps: &Mutex<Gaps>,
    ) -> Result<(), &'static str> {
        tokio::pin!(step);
        loop {
            tokio::select! {
                biased;
                done = &mut step => return done.map_err(|()| "send failed"),
                inbound = self.frames.recv() => {
                    self.apply(inbound.unwrap_or(Inbound::Ended("read ended")), leases, gaps)?;
                }
                () = self.silence.as_mut() => return Err("hub silent"),
            }
        }
    }

    /// One write (a frame or a ping), in three steps.
    ///
    /// 1. Wait until the sink has flushed everything before it and is ready,
    ///    applying hub frames meanwhile. `poll_ready` alone is not enough: a
    ///    split sink reports ready for its own empty slot while the socket is
    ///    still busy.
    /// 2. Apply every hub frame read so far, then `build` decides under the
    ///    current leases, so a withdrawal, T1 downgrade, `slow` or longer
    ///    cadence that arrived first is never sent past. It may decline.
    /// 3. Hand the frame over and wait for the sink to commit it (a split
    ///    sink's slot drains into the socket) WITHOUT applying hub frames, then
    ///    flush while applying them again. Nothing decided is applied over.
    ///
    /// All steps share one `SEND_TIMEOUT`, and silence ends the session in any.
    async fn write(
        &mut self,
        sink: &mut impl Sink,
        leases: &mut Leases,
        gaps: &Mutex<Gaps>,
        build: impl FnOnce(&Leases) -> Option<Message>,
    ) -> Result<bool, &'static str> {
        let deadline = tokio::time::Instant::now() + SEND_TIMEOUT;
        let flushed = tokio::time::timeout_at(
            deadline,
            std::future::poll_fn(|cx| sink.poll_flush_unpin(cx)),
        );
        self.guarded(
            async { flushed.await.map_err(drop)?.map_err(drop) },
            leases,
            gaps,
        )
        .await?;
        let ready = tokio::time::timeout_at(
            deadline,
            std::future::poll_fn(|cx| sink.poll_ready_unpin(cx)),
        );
        self.guarded(
            async { ready.await.map_err(drop)?.map_err(drop) },
            leases,
            gaps,
        )
        .await?;
        self.drain(leases, gaps)?;
        leases.expire(Instant::now());
        let Some(message) = build(leases) else {
            return Ok(false);
        };
        sink.start_send_unpin(message).map_err(|_| "send failed")?;
        let committed = std::future::poll_fn(|cx| sink.poll_ready_unpin(cx));
        tokio::select! {
            biased;
            committed = tokio::time::timeout_at(deadline, committed) => {
                committed.map_err(|_| "send failed")?.map_err(|_| "send failed")?;
            }
            () = self.silence.as_mut() => return Err("hub silent"),
        }
        let flush = tokio::time::timeout_at(
            deadline,
            std::future::poll_fn(|cx| sink.poll_flush_unpin(cx)),
        );
        self.guarded(
            async { flush.await.map_err(drop)?.map_err(drop) },
            leases,
            gaps,
        )
        .await?;
        Ok(true)
    }

    /// Sends a keepalive ping if one is due, so a long batch of writes never
    /// holds pings back.
    async fn ping_if_due(
        &mut self,
        sink: &mut impl Sink,
        leases: &mut Leases,
        gaps: &Mutex<Gaps>,
    ) -> Result<(), &'static str> {
        if futures_util::FutureExt::now_or_never(self.ping.tick()).is_some() {
            self.write(sink, leases, gaps, |_| {
                Some(Message::Ping(Default::default()))
            })
            .await?;
        }
        Ok(())
    }

    /// At session end: applies every hub frame already read, so a withdrawal
    /// or a downgrade received before the link failed is not lost with it. The
    /// reader takes a queue slot before it reads, so none is held outside it.
    fn salvage(&mut self, leases: &mut Leases, gaps: &Mutex<Gaps>) {
        while let Ok(inbound) = self.frames.try_recv() {
            if let Inbound::Text(text, received) = inbound {
                receive(&text, received, leases, gaps);
            }
        }
    }

    /// Applies every hub frame already read, without waiting.
    fn drain(&mut self, leases: &mut Leases, gaps: &Mutex<Gaps>) -> Result<(), &'static str> {
        while let Ok(inbound) = self.frames.try_recv() {
            self.apply(inbound, leases, gaps)?;
        }
        Ok(())
    }
}

async fn session(
    socket: Socket,
    config: &Config,
    source: &Source,
    leases: &mut Leases,
    gaps: &Mutex<Gaps>,
    tick: Duration,
) -> &'static str {
    let (mut sink, mut stream) = socket.split();
    let hello = BoxFrame::Hello {
        box_id: config.box_id.clone(),
        boot: crate::state::boot_id().to_owned(),
        protocol: v1::LINK_PROTOCOL,
    };
    if send(&mut sink, &hello).await.is_err() {
        return "hello failed";
    }
    leases.reconnected();
    gaps.lock().unwrap().reconnected();
    let (frames, received) = tokio::sync::mpsc::channel(64);
    let reader = tokio::spawn(async move {
        let end = loop {
            // A slot first: a frame taken off the socket is always queued at once.
            let Ok(slot) = frames.reserve().await else {
                return;
            };
            let inbound = match stream.next().await {
                Some(Ok(Message::Text(text))) => {
                    Inbound::Text(text.as_str().to_owned(), Instant::now())
                }
                Some(Ok(Message::Close(_))) => break "closed by hub",
                Some(Ok(_)) => Inbound::Heard(Instant::now()),
                Some(Err(_)) | None => break "read ended",
            };
            slot.send(inbound);
        };
        if let Ok(slot) = frames.reserve().await {
            slot.send(Inbound::Ended(end));
        }
    });
    let reader = Reader(Some(reader));
    let mut inbox = Inbox {
        frames: received,
        silence: Box::pin(tokio::time::sleep(Duration::from_millis(
            v1::LINK_SILENT_MS,
        ))),
        poll_now: true,
        heard_until: Instant::now() + Duration::from_millis(v1::LINK_SILENT_MS),
        ping: {
            let mut ping = tokio::time::interval(Duration::from_millis(v1::LINK_PING_MS));
            ping.reset();
            ping
        },
    };
    let end = drive(&mut sink, &mut inbox, source, leases, gaps, tick).await;
    // Stopped and joined before the last drain, so nothing it queues escapes it.
    reader.stop().await;
    inbox.salvage(leases, gaps);
    end
}

async fn drive(
    sink: &mut impl Sink,
    inbox: &mut Inbox,
    source: &Source,
    leases: &mut Leases,
    gaps: &Mutex<Gaps>,
    tick: Duration,
) -> &'static str {
    let mut next_poll = Instant::now();
    let mut served = next_poll.checked_sub(MIN_WAKE).unwrap_or(next_poll);
    loop {
        if std::mem::take(&mut inbox.poll_now) {
            next_poll = Instant::now();
        }
        // A deadline already past at the last poll (an account that missed its
        // read) waits for the next change poll, never a 50 ms spin.
        let wake = leases
            .next_due(served)
            .map_or(next_poll, |due| due.min(next_poll))
            .max(served + MIN_WAKE);
        tokio::select! {
            biased;
            inbound = inbox.frames.recv() => {
                let inbound = inbound.unwrap_or(Inbound::Ended("read ended"));
                if let Err(why) = inbox.apply(inbound, leases, gaps) {
                    return why;
                }
            }
            _ = inbox.ping.tick() => {
                let ping = |_: &Leases| Some(Message::Ping(Default::default()));
                if let Err(why) = inbox.write(sink, leases, gaps, ping).await {
                    return why;
                }
            }
            () = tokio::time::sleep_until(wake) => {
                served = Instant::now();
                next_poll = served + tick;
                if let Err(why) = serve(sink, inbox, source, leases, gaps).await {
                    return why;
                }
            }
            () = inbox.silence.as_mut() => return "hub silent",
        }
    }
}

/// The reader task: aborted if dropped, stopped and joined at session end.
struct Reader(Option<tokio::task::JoinHandle<()>>);

impl Reader {
    async fn stop(mut self) {
        if let Some(task) = self.0.take() {
            task.abort();
            let _ = task.await;
        }
    }
}

impl Drop for Reader {
    fn drop(&mut self) {
        if let Some(task) = &self.0 {
            task.abort();
        }
    }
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

/// One poll: read each watched owner's accounts (all at once, so one slow
/// store delays no other) while still applying hub frames, then send what is
/// due, then any gap. Each frame is checked against the leases and the
/// observation's custody right before it is written, after every await.
async fn serve(
    sink: &mut impl Sink,
    inbox: &mut Inbox,
    source: &Source,
    leases: &mut Leases,
    gaps: &Mutex<Gaps>,
) -> Result<(), &'static str> {
    leases.expire(Instant::now());
    let reads = leases.owners().into_iter().map(|owner| {
        let read = source(owner.clone(), leases.selection(&owner));
        async move { (owner, read.await) }
    });
    let reads = futures_util::future::join_all(reads);
    tokio::pin!(reads);
    let read = loop {
        tokio::select! {
            biased;
            inbound = inbox.frames.recv() => {
                inbox.apply(inbound.unwrap_or(Inbound::Ended("read ended")), leases, gaps)?;
            }
            read = &mut reads => break read,
            _ = inbox.ping.tick() => {
                inbox.write(sink, leases, gaps, |_| Some(Message::Ping(Default::default()))).await?;
            }
            () = inbox.silence.as_mut() => return Err("hub silent"),
        }
    };
    for (owner, observations) in read {
        inbox.drain(leases, gaps)?;
        leases.expire(Instant::now());
        let observations: Vec<_> = observations.into_iter().filter(|o| (o.current)()).collect();
        for (index, _) in leases.due(&owner, &observations, Instant::now()) {
            inbox.ping_if_due(sink, leases, gaps).await?;
            let observation = &observations[index];
            let (mut sent_t1, mut decided_under) = (false, 0);
            // Decided when the socket can take it: see `Inbox::write`.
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
                (sent_t1, decided_under) = (t1, leases.revision());
                Some(Message::text(serde_json::to_string(&frame).ok()?))
            };
            if inbox.write(sink, leases, gaps, build).await? {
                // What was written, when: cadence and change count from this,
                // unless the watch changed while the frame was in flight.
                leases.record(&owner, observation, sent_t1, Instant::now(), decided_under);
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
        inbox.ping_if_due(sink, leases, gaps).await?;
        let message = Message::text(serde_json::to_string(&frame).map_err(|_| "send failed")?);
        inbox.write(sink, leases, gaps, |_| Some(message)).await?;
    }
    Ok(())
}

async fn send(sink: &mut impl Sink, frame: &BoxFrame) -> Result<(), ()> {
    let text = serde_json::to_string(frame).map_err(|_| ())?;
    bounded(sink.send(Message::text(text))).await
}

/// A socket write that has `SEND_TIMEOUT` to finish.
async fn bounded<E>(write: impl Future<Output = Result<(), E>>) -> Result<(), ()> {
    match tokio::time::timeout(SEND_TIMEOUT, write).await {
        Ok(Ok(())) => Ok(()),
        _ => Err(()),
    }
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
