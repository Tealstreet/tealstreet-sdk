//! The box's end of the realtime events link (REALTIME_EVENTS_v1 §7, §8): one
//! WebSocket to the news-gateway hub at `wss://<host-notify host>/internal/events`,
//! with the host-notify bearer and `X-Tealstreet-Box`. It says `hello`, keeps
//! the hub's interest leases, sends each watched owner's `positions` state at
//! the lease's cadence and at once on a change, and drains the transition
//! outbox (`events`, `epoch` and `gap` frames) until the hub acks each id. It
//! also repeats which accounts' stops the box places (`writers.rs`), never acked.
//! Frames are the events crate's `BoxFrame`/`HubFrame`; T1 amounts go only
//! under a lease asking for them. No key, order id, label or free text has a
//! field to travel in.
use crate::accounts::{Account, Registry};
use crate::state::Log;
use futures_util::{SinkExt, StreamExt};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use tealstreet_events::v1::{
    self, AccountBody, AccountEventV1, AccountKind, AccountRef, BoxFrame, EventClass, EventMeta,
    HubFrame, Source as EventSource, Stream, T1, V1,
};
use tokio::time::Instant;
use tokio_tungstenite::tungstenite::Message;

mod interest;
mod outbox;
mod positions;
pub(crate) mod replay;
pub(crate) mod risk_settings;
#[cfg(test)]
mod tests;
mod writers;

use interest::{Applied, Leases};
pub use outbox::Outbox;
use positions::Projection;
pub(crate) use writers::{CoverTeller, Page};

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
/// How long a state frame waits for hub input to stop arriving before it is
/// skipped (the next poll decides afresh); the link itself stays up.
pub const CATCH_UP_LIMIT: Duration = Duration::from_secs(1);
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
    /// This box's label, as `X-Tealstreet-Box` carries it.
    pub fn box_id(&self) -> &str {
        &self.box_id
    }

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
    /// Runs the hand-over to the socket under the resident's own router grant,
    /// only if that grant is still current and the signing generation and
    /// disposal are unchanged; false (not run) otherwise.
    pub commit: Commit,
}

/// See `Observation::commit`.
pub(crate) type Commit = Box<dyn Fn(&mut dyn FnMut()) -> bool + Send + Sync>;

/// Reads an owner's accounts on this box: every one, or only the digests given
/// when no lease covers them all. The registry in production.
pub(crate) type Source = Arc<
    dyn Fn(String, Option<Vec<String>>) -> Pin<Box<dyn Future<Output = Vec<Observation>> + Send>>
        + Send
        + Sync,
>;

/// The running link. Dropping it stops the link.
pub struct EventLink {
    outbox: Arc<Outbox>,
    task: tokio::task::JoinHandle<()>,
    /// Hands the hub's `replay` windows to residents (§10.4).
    replays: Option<tokio::task::JoinHandle<()>>,
    /// Reads saved risk settings for residents (TEAL-1054).
    risk_settings: Option<tokio::task::JoinHandle<()>>,
}

impl Drop for EventLink {
    fn drop(&mut self) {
        self.task.abort();
        for task in self.replays.iter().chain(&self.risk_settings) {
            task.abort();
        }
    }
}

impl EventLink {
    /// Drains `outbox`, the registry's (`Registry::with_events`).
    pub fn start(config: Config, registry: Arc<Registry>, outbox: Arc<Outbox>) -> Self {
        let source = registry_source(registry.clone(), outbox.clone());
        let reading = match risk_settings::Reader::new(&config) {
            Ok(reader) => Some(tokio::spawn(risk_settings::run(
                registry.clone(),
                outbox.clone(),
                reader,
            ))),
            Err(why) => {
                Log::warn(&format!("saved risk settings cannot be read: {why}"));
                None
            }
        };
        let mut link = Self::start_with(config, source, outbox.clone(), TICK);
        link.risk_settings = reading;
        link.replays = Some(tokio::spawn(replay::route(registry, outbox)));
        link
    }

    pub(crate) fn start_with(
        config: Config,
        source: Source,
        outbox: Arc<Outbox>,
        tick: Duration,
    ) -> Self {
        let task = tokio::spawn(run(config, source, outbox.clone(), tick));
        Self {
            outbox,
            task,
            replays: None,
            risk_settings: None,
        }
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
        self.outbox
            .report_gap(owner, account, epoch, from, to, reason)
    }
}

async fn run(config: Config, source: Source, outbox: Arc<Outbox>, tick: Duration) {
    let _ = rustls::crypto::ring::default_provider().install_default();
    // Leases outlive a link (§8): they lapse on their own, and the hub re-sends on `hello`.
    let mut leases = Leases::default();
    let mut backoff = FIRST_BACKOFF;
    loop {
        match connect(&config).await {
            Ok(socket) => {
                Log::info("event link connected");
                let started = Instant::now();
                let end = session(socket, &config, &source, &mut leases, &outbox, tick).await;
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

/// How a write ended.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Written {
    Sent,
    /// Declined: no longer due, no longer allowed, or refused under the guard.
    Skipped,
    /// Hub input kept arriving past `CATCH_UP_LIMIT`: nothing was decided.
    Busy,
}

/// How a wait ended: its step finished, a ping fell due, or the idle wake must
/// be re-armed (a new watch, or a changed `slow`); only waits that allow
/// interruption return the last two.
enum Waited<T> {
    Done(T),
    PingDue,
    Rearm,
}

/// What one hub frame changed for the driver.
#[derive(Default)]
struct Change {
    /// A new watch: read stores at once.
    poll_now: bool,
    /// A new watch or a changed `slow`: the armed idle wake is stale.
    rearm: bool,
}

/// A frame to write. It is decided under the current leases only once the
/// socket can take it, rechecked after it is built, and handed to the socket
/// under its own authority (`Session::write`).
trait Outgoing {
    /// Decided from the leases: it must wait for all readable hub input
    /// first. Pings and gaps do not, so a hub that never stops sending
    /// starves neither.
    fn decides(&self) -> bool {
        false
    }
    fn prepare(&mut self, leases: &Leases) -> Option<Message>;
    /// Still allowed after preparing: the last lease check before the commit.
    fn still(&mut self, _leases: &Leases) -> bool {
        true
    }
    /// Sent only under interest leases (a state frame): it must carry a
    /// `covered_until`, and fails closed without one.
    fn leased(&self) -> bool {
        false
    }
    /// When the leases this frame was decided under stop covering it; the
    /// hand-over refuses at or after it.
    fn covered_until(&self) -> Option<Instant> {
        None
    }
    /// Runs `send` under this frame's authority; false (and not run) when it
    /// no longer holds.
    fn commit(&self, send: &mut dyn FnMut()) -> bool {
        send();
        true
    }
}

/// A ping or a gap: no lease or custody of its own.
struct Plain(Option<Message>);

impl Outgoing for Plain {
    fn prepare(&mut self, _leases: &Leases) -> Option<Message> {
        self.0.take()
    }
}

/// One account's `positions` frame.
struct StateFrame<'a> {
    owner: &'a str,
    observation: &'a Observation,
    /// The T1 tier and watch it was decided under.
    decided: Option<(bool, interest::Watch)>,
    /// Until when its leases (a T1 lease, if it carries amounts) cover it.
    until: Option<Instant>,
}

impl StateFrame<'_> {
    fn due(&self, leases: &Leases) -> Option<bool> {
        let observation = std::slice::from_ref(self.observation);
        leases
            .due(self.owner, observation, Instant::now())
            .first()
            .map(|&(_, t1)| t1)
    }
}

impl Outgoing for StateFrame<'_> {
    fn decides(&self) -> bool {
        true
    }

    fn prepare(&mut self, leases: &Leases) -> Option<Message> {
        let t1 = self.due(leases)?;
        if !(self.observation.current)() {
            return None;
        }
        let frame = BoxFrame::State {
            envelope: Box::new(state_event(self.owner, self.observation, t1)),
        };
        if let Err(why) = frame.validate() {
            Log::warn(&format!(
                "event link: positions frame not sent ({why:?}): {frame:?}"
            ));
            return None;
        }
        let watch = leases.watch(self.owner, &self.observation.account.digest);
        self.decided = Some((t1, watch));
        Some(Message::text(serde_json::to_string(&frame).ok()?))
    }

    fn still(&mut self, leases: &Leases) -> bool {
        let digest = &self.observation.account.digest;
        let watch = leases.watch(self.owner, digest);
        let Some((t1, decided)) = &self.decided else {
            return false;
        };
        self.until = leases.covered_until(self.owner, digest, *t1);
        // The full custody check once more, registry membership included, as
        // the last step before the guard (which cannot take the registry lock).
        self.due(leases) == Some(*t1) && *decided == watch && (self.observation.current)()
    }

    fn leased(&self) -> bool {
        true
    }

    fn covered_until(&self) -> Option<Instant> {
        self.until
    }

    fn commit(&self, send: &mut dyn FnMut()) -> bool {
        (self.observation.commit)(send)
    }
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
    /// A new watch: read stores at once rather than at the next poll.
    poll_now: bool,
    /// The armed idle wake is stale (a new watch or a changed `slow`).
    rearm: bool,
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
            rearm: false,
        }
    }

    /// Applies one frame read at `received`. Silence is inclusive: a frame read
    /// at or after the deadline ends the link rather than reviving it.
    fn read(
        &mut self,
        message: Message,
        received: Instant,
        leases: &mut Leases,
        outbox: &Outbox,
    ) -> Result<(), &'static str> {
        if received >= self.heard_until {
            return Err("hub silent");
        }
        self.heard_until = received + Duration::from_millis(v1::LINK_SILENT_MS);
        self.silence.as_mut().reset(self.heard_until);
        match message {
            Message::Text(text) => {
                let change = receive(text.as_str(), received, leases, outbox);
                self.poll_now |= change.poll_now;
                self.rearm |= change.rearm;
            }
            Message::Close(_) => return Err("closed by hub"),
            _ => {}
        }
        Ok(())
    }

    /// Waits for `step` while reading and applying hub frames. Each poll
    /// applies up to `MAX_READS_PER_POLL` readable frames; then silence (and
    /// `deadline`) are judged inclusively; then a due ping may interrupt
    /// (`on_ping`) even under sustained input; then, with `catch_up` (a wait
    /// before a decision), `step` may finish only once all readable input has
    /// been applied, so nothing is decided ahead of a control frame still
    /// waiting to be read; then a stale idle wake may interrupt (`on_rearm`),
    /// after the timers. Store polls and pings never wait for input to stop.
    async fn wait<T>(
        &mut self,
        leases: &mut Leases,
        outbox: &Outbox,
        (on_rearm, on_ping, catch_up): (bool, bool, bool),
        deadline: Option<Instant>,
        mut step: impl FnMut(&mut S, &mut std::task::Context<'_>) -> std::task::Poll<Result<T, ()>>,
    ) -> Result<Waited<T>, &'static str> {
        use std::task::Poll;
        let started = Instant::now();
        std::future::poll_fn(|cx| {
            // Judged before the socket is polled at all: reading can make the
            // adapter flush, which must not happen past silence or a deadline.
            let now = Instant::now();
            if now >= self.heard_until {
                return Poll::Ready(Err("hub silent"));
            }
            if deadline.is_some_and(|deadline| now >= deadline) {
                return Poll::Ready(Err("send failed"));
            }
            let mut caught_up = false;
            for _ in 0..MAX_READS_PER_POLL {
                match self.socket.poll_next_unpin(cx) {
                    Poll::Ready(Some(Ok(message))) => {
                        if let Err(why) = self.read(message, Instant::now(), leases, outbox) {
                            return Poll::Ready(Err(why));
                        }
                    }
                    Poll::Ready(Some(Err(_)) | None) => return Poll::Ready(Err("read ended")),
                    Poll::Pending => {
                        caught_up = true;
                        break;
                    }
                }
            }
            let now = Instant::now();
            if now >= self.heard_until {
                return Poll::Ready(Err("hub silent"));
            }
            if deadline.is_some_and(|deadline| now >= deadline) {
                return Poll::Ready(Err("send failed"));
            }
            if on_ping && self.ping.poll_tick(cx).is_ready() {
                return Poll::Ready(Ok(Waited::PingDue));
            }
            if catch_up && !caught_up {
                // More input is waiting: read it before anything is decided,
                // up to `CATCH_UP_LIMIT`, then skip this decision.
                if now >= started + CATCH_UP_LIMIT {
                    return Poll::Ready(Err("input busy"));
                }
                cx.waker().wake_by_ref();
                return Poll::Pending;
            }
            if let Poll::Ready(done) = step(&mut self.socket, cx) {
                return Poll::Ready(done.map(Waited::Done).map_err(|()| "send failed"));
            }
            if !caught_up {
                // Come back for the rest of the input.
                cx.waker().wake_by_ref();
            }
            if on_rearm && self.rearm {
                return Poll::Ready(Ok(Waited::Rearm));
            }
            if self.silence.as_mut().poll(cx).is_ready() {
                return Poll::Ready(Err("hub silent"));
            }
            Poll::Pending
        })
        .await
    }

    /// One write (a frame or a ping), with `SEND_TIMEOUT` overall:
    ///
    /// 1. Wait, reading meanwhile, until the socket has flushed and is ready
    ///    and all readable input is applied.
    /// 2. With no await from here to the hand-over: check silence and the
    ///    deadline, let `out` decide and build under the current leases (it may
    ///    decline), check them again, then hand the frame to `start_send` under
    ///    its own authority (`Outgoing::commit`: for a state frame, the
    ///    resident's router grant and signing generation, held while it
    ///    commits). `start_send` commits to the socket's own write buffer.
    /// 3. Flush, reading meanwhile; it must finish before the deadline.
    async fn write(
        &mut self,
        leases: &mut Leases,
        outbox: &Outbox,
        out: &mut impl Outgoing,
    ) -> Result<Written, &'static str> {
        use std::task::Poll;
        let deadline = Instant::now() + SEND_TIMEOUT;
        let ready = self.wait(
            leases,
            outbox,
            (false, false, out.decides()),
            Some(deadline),
            |socket, cx| match socket.poll_flush_unpin(cx) {
                Poll::Ready(Ok(())) => socket.poll_ready_unpin(cx).map_err(drop),
                Poll::Ready(Err(_)) => Poll::Ready(Err(())),
                Poll::Pending => Poll::Pending,
            },
        );
        match tokio::time::timeout_at(deadline, ready).await {
            Ok(Ok(_)) => {}
            // Input never stopped arriving: skip this frame, keep the link.
            Ok(Err("input busy")) => return Ok(Written::Busy),
            Ok(Err(why)) => return Err(why),
            Err(_) => return Err("send failed"),
        }
        self.admissible(deadline)?;
        leases.expire(Instant::now());
        let Some(message) = out.prepare(leases) else {
            return Ok(Written::Skipped);
        };
        self.admissible(deadline)?;
        leases.expire(Instant::now());
        if !out.still(leases) {
            return Ok(Written::Skipped);
        }
        let (socket, heard_until, until) = (
            &mut self.socket,
            self.heard_until,
            out.leased().then(|| out.covered_until()),
        );
        let (mut message, mut sent) = (Some(message), Ok(false));
        let authorized = out.commit(&mut || {
            // Silence, the deadline and the frame's lease coverage once more,
            // after any wait on the guard.
            if !hand_over_allowed(Instant::now(), heard_until, deadline, until) {
                return;
            }
            if let Some(message) = message.take() {
                sent = socket
                    .start_send_unpin(message)
                    .map(|()| true)
                    .map_err(drop);
            }
        });
        if !authorized {
            return Ok(Written::Skipped);
        }
        if !sent.map_err(|()| "send failed")? {
            self.admissible(deadline)?;
            return Ok(Written::Skipped);
        }
        let flush = self.wait(
            leases,
            outbox,
            (false, false, false),
            Some(deadline),
            |socket, cx| socket.poll_flush_unpin(cx).map_err(drop),
        );
        tokio::time::timeout_at(deadline, flush)
            .await
            .map_err(|_| "send failed")??;
        // The flush is never polled at or past the deadline (`wait` judges it
        // before any socket poll), so a completion seen here is in time.
        Ok(Written::Sent)
    }

    /// Silence and the write's deadline, both inclusive.
    fn admissible(&self, deadline: Instant) -> Result<(), &'static str> {
        let now = Instant::now();
        if now >= self.heard_until {
            return Err("hub silent");
        }
        if now >= deadline {
            return Err("send failed");
        }
        Ok(())
    }

    async fn ping(&mut self, leases: &mut Leases, outbox: &Outbox) -> Result<(), &'static str> {
        let mut ping = Plain(Some(Message::Ping(Default::default())));
        self.write(leases, outbox, &mut ping).await.map(drop)
    }

    /// Sends a keepalive ping if one is due, so a long batch never holds it back.
    async fn ping_if_due(
        &mut self,
        leases: &mut Leases,
        outbox: &Outbox,
    ) -> Result<(), &'static str> {
        if futures_util::FutureExt::now_or_never(self.ping.tick()).is_some() {
            self.ping(leases, outbox).await?;
        }
        Ok(())
    }

    async fn drive(
        &mut self,
        source: &Source,
        leases: &mut Leases,
        outbox: &Outbox,
        tick: Duration,
    ) -> &'static str {
        let mut next_poll = Instant::now();
        let mut served = next_poll.checked_sub(MIN_WAKE).unwrap_or(next_poll);
        // Deadlines the last poll already weighed; none after a terms change.
        let mut weighed = Some(served);
        loop {
            if std::mem::take(&mut self.rearm) {
                weighed = None;
            }
            if std::mem::take(&mut self.poll_now) {
                next_poll = Instant::now();
            }
            // A deadline already past at the last poll (an account that missed
            // its read) waits for the next change poll, never a 50 ms spin; one
            // a terms change brought forward (a lower `slow`) counts at once.
            let wake = leases
                .next_due(weighed)
                .map_or(next_poll, |due| due.min(next_poll))
                .max(served + MIN_WAKE);
            let mut sleep = Box::pin(tokio::time::sleep_until(wake));
            // Transitions go as soon as they are queued, not at the next poll.
            let mut queued = Box::pin(outbox.wake.notified());
            let waited = self
                .wait(leases, outbox, (true, true, false), None, |_, cx| {
                    if queued.as_mut().poll(cx).is_ready() {
                        return std::task::Poll::Ready(Ok(false));
                    }
                    sleep.as_mut().poll(cx).map(|()| Ok(true))
                })
                .await;
            let result = match waited {
                Err(why) => return why,
                Ok(Waited::Rearm) => Ok(()),
                Ok(Waited::PingDue) => self.ping(leases, outbox).await,
                Ok(Waited::Done(false)) => self.send_outbox(leases, outbox).await,
                Ok(Waited::Done(true)) => {
                    served = Instant::now();
                    weighed = Some(served);
                    next_poll = served + tick;
                    self.serve(source, leases, outbox).await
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
        outbox: &Outbox,
    ) -> Result<(), &'static str> {
        leases.expire(Instant::now());
        let reads = leases.owners().into_iter().map(|owner| {
            let read = source(owner.clone(), leases.selection(&owner));
            async move { (owner, read.await) }
        });
        let mut reads = Box::pin(futures_util::future::join_all(reads));
        let read = loop {
            let waited = self
                .wait(leases, outbox, (false, true, false), None, |_, cx| {
                    reads.as_mut().poll(cx).map(Ok)
                })
                .await?;
            match waited {
                Waited::Done(read) => break read,
                Waited::PingDue => self.ping(leases, outbox).await?,
                // A new watch waits for the next poll, which `drive` starts at once.
                Waited::Rearm => {}
            }
        };
        // Once hub input has kept arriving past one frame's catch-up limit, the
        // rest of this batch's state frames are skipped without waiting again:
        // the next poll decides afresh, and gaps and pings still go.
        let mut busy = false;
        for (owner, observations) in read {
            if busy {
                break;
            }
            leases.expire(Instant::now());
            let observations: Vec<_> = observations.into_iter().filter(|o| (o.current)()).collect();
            for (index, _) in leases.due(&owner, &observations, Instant::now()) {
                self.ping_if_due(leases, outbox).await?;
                let mut frame = StateFrame {
                    owner: &owner,
                    observation: &observations[index],
                    decided: None,
                    until: None,
                };
                let written = self.write(leases, outbox, &mut frame).await?;
                if written == Written::Busy {
                    busy = true;
                    break;
                }
                if written == Written::Sent {
                    let (t1, watch) = frame.decided.expect("a written frame was decided");
                    // Cadence and change count from this, unless this account's
                    // watch was withdrawn or replaced while it was in flight.
                    leases.record(&owner, frame.observation, t1, Instant::now(), &watch);
                }
            }
        }
        self.send_outbox(leases, outbox).await
    }

    /// Everything the outbox has not sent on this link, in its order. A frame
    /// is retired only by the hub's ack, so one lost with the link goes again.
    async fn send_outbox(
        &mut self,
        leases: &mut Leases,
        outbox: &Outbox,
    ) -> Result<(), &'static str> {
        let writers = outbox.writers_due(Instant::now());
        for frame in outbox.unsent().into_iter().chain(writers) {
            if let Err(why) = frame.validate() {
                Log::warn(&format!("event link: frame not sent ({why:?}): {frame:?}"));
                continue;
            }
            self.ping_if_due(leases, outbox).await?;
            let message = Message::text(serde_json::to_string(&frame).map_err(|_| "send failed")?);
            self.write(leases, outbox, &mut Plain(Some(message)))
                .await?;
        }
        Ok(())
    }
}

async fn session(
    mut socket: Socket,
    config: &Config,
    source: &Source,
    leases: &mut Leases,
    outbox: &Outbox,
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
    outbox.reconnected();
    Session::new(socket)
        .drive(source, leases, outbox, tick)
        .await
}

/// The last check at the hand-over, inside the guard: not silent, before the
/// write's deadline, and, for a leased frame (`coverage` is `Some`), still
/// covered by the leases it was decided under. A leased frame with no known
/// coverage (`Some(None)`) is refused: the check fails closed.
fn hand_over_allowed(
    now: Instant,
    heard_until: Instant,
    deadline: Instant,
    coverage: Option<Option<Instant>>,
) -> bool {
    now < heard_until
        && now < deadline
        && coverage.is_none_or(|until| until.is_some_and(|until| now < until))
}

/// Applies one hub frame. A new watch reads stores at once; it and a changed
/// `slow` re-arm the idle wake. A renewal changes neither, so a hub renewing
/// continuously never holds polls or pings back.
fn receive(text: &str, received: Instant, leases: &mut Leases, outbox: &Outbox) -> Change {
    let Ok(frame) = serde_json::from_str::<HubFrame>(text) else {
        Log::warn("event link: unreadable hub frame dropped");
        return Change::default();
    };
    if frame.validate().is_err() {
        Log::warn(&format!("event link: invalid hub frame dropped: {frame:?}"));
        return Change::default();
    }
    match frame {
        // A `kinds` lease asks for transitions' T1 (§6.5); they go either way.
        HubFrame::Interest(interest) if outbox.apply_interest(&interest, received) => {}
        HubFrame::Interest(interest) => match leases.apply(&interest, received) {
            Applied::Added => {
                return Change {
                    poll_now: true,
                    rearm: true,
                };
            }
            Applied::Renewed | Applied::Withdrawn => {}
            Applied::Ignored => {
                Log::info(&format!("event link: interest not served: {interest:?}"));
            }
        },
        HubFrame::Slow { state_floor_ms } => {
            leases.slow(state_floor_ms);
            return Change {
                poll_now: false,
                rearm: true,
            };
        }
        HubFrame::Ack { ids, refused } => outbox.ack(&ids, &refused),
        HubFrame::Pages { pages } => outbox.hear_pages(pages, received),
        HubFrame::Replay(replay) => outbox.replays.request(replay),
        HubFrame::RiskSettings { owners, all } => outbox.risk_settings.note(owners, all),
        HubFrame::Unknown => {}
    }
    Change::default()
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

fn registry_source(registry: Arc<Registry>, outbox: Arc<Outbox>) -> Source {
    Arc::new(move |owner: String, selection: Option<Vec<String>>| {
        let registry = registry.clone();
        let outbox = outbox.clone();
        Box::pin(async move { observe(registry, outbox, owner, selection).await })
    })
}

/// A resident's epoch (§6.4): `box:boot:n`, `n` raised whenever a resident
/// starts on an account. A new account object (a restart, a move, a rebuild)
/// or any change of its resident signer (an upgrade, a return, a re-claim) is a
/// new resident: it is keyed by the signing generation. The current resident's
/// epoch, ended or not; with `start`, a running DELEGATED resident with none
/// starts one listing `start`'s jobs.
pub(crate) fn resident_epoch(
    outbox: &Outbox,
    leases: &crate::router_lease::Users,
    account: &Arc<Account>,
    start: Option<Vec<tealstreet_events::v1::EpochJob>>,
) -> Option<String> {
    let scope = account.notify_scope();
    let identity: Arc<dyn std::any::Any + Send + Sync> = account.clone();
    let current = outbox.lookup(
        &account.user,
        &scope.account_digest,
        &identity,
        account.signing_generation(),
    );
    // A stop's own transitions (a retention shutdown) keep the epoch it ends.
    let Some(jobs) = start.filter(|_| current.is_none()) else {
        return current;
    };
    if !delegated_resident(account) {
        return None;
    }
    outbox.resident(
        &account.user,
        AccountRef {
            digest: scope.account_digest,
            venue: scope.venue,
        },
        &identity,
        account.signing_generation(),
        lease_custody(leases, &account.user).map(|(epoch, _)| epoch),
        || jobs,
    )
}

/// The owner's lease epoch and generation, if this box holds a lease with an
/// epoch that is neither fenced nor expired (an unenforced lease past its
/// expiry still reads unfenced, so `would_fence` is checked too). A renewal
/// keeps both; a fence or a new lease changes them.
fn lease_custody(leases: &crate::router_lease::Users, owner: &str) -> Option<(u64, u64)> {
    let status = leases.lookup(owner)?.status();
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
pub(crate) fn delegated_resident(account: &Account) -> bool {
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
    outbox: Arc<Outbox>,
    owner: String,
    selection: Option<Vec<String>>,
) -> Vec<Observation> {
    let Some(custody) = lease_custody(&registry.router_leases, &owner) else {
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
        .filter_map(|(scope, account)| {
            let epoch =
                resident_epoch(&outbox, &registry.router_leases, &account, Some(Vec::new()))?;
            let current = {
                let (registry, outbox, owner) = (registry.clone(), outbox.clone(), owner.clone());
                let (account, epoch) = (account.clone(), epoch.clone());
                move || {
                    lease_custody(&registry.router_leases, &owner) == Some(custody)
                        && delegated_resident(&account)
                        && registry
                            .event_link_accounts(&owner)
                            .iter()
                            .any(|held| Arc::ptr_eq(held, &account))
                        && resident_epoch(&outbox, &registry.router_leases, &account, None)
                            .is_some_and(|current| current == epoch)
                }
            };
            // The last check, made under the resident's router grant while the
            // frame is handed over: no fence, owner-epoch change or lapse can
            // slip in between check and commit.
            //
            // Accepted Phase 1 limitation (lead, 2026-12-18): a signer return
            // (`AccountSigner::return_to_browser`), a native disposal, or a
            // registry release, removal or replacement does not take the
            // router-grant lock (and the registry lock cannot be taken under
            // it), so one landing in the few instructions between the last
            // custody check (`StateFrame::still`) and `start_send` can let one
            // more `positions` frame out under the ending epoch. It is bounded
            // to that one read-only frame, true when it was read, sent to the
            // same owner's hub under an epoch current microseconds earlier:
            // nothing reaches another party and nothing trades. The hub's own
            // custody admission (§7) and Phase 3's epoch frames are
            // authoritative. Closing it would mean holding signer locks under
            // the router lock, inverting the order return and admission take.
            let commit = {
                let account = account.clone();
                let signing = account.signing_generation();
                move |send: &mut dyn FnMut()| {
                    account
                        .running
                        .while_lease_current(|| {
                            let unchanged = account.signing_generation() == signing
                                && account.handle.disposal_cause().is_none();
                            if unchanged {
                                send();
                            }
                            unchanged
                        })
                        .unwrap_or(false)
                }
            };
            Some(async move {
                let started = Instant::now();
                // Stamped in the engine turn that reads the rows (§8 `observedAt`).
                let read = account
                    .handle
                    .read(|store| (crate::accounts::now_ms(), positions::read(store)));
                let (observed_at, positions) = tokio::time::timeout(READ_TIMEOUT, read)
                    .await
                    .ok()
                    .flatten()?;
                // A read answered past its limit (its poll ran late, say after a
                // ping) is dropped, not used.
                if started.elapsed() >= READ_TIMEOUT {
                    return None;
                }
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
                    commit: Box::new(commit),
                })
            })
        });
    futures_util::future::join_all(reads)
        .await
        .into_iter()
        .flatten()
        .collect()
}
