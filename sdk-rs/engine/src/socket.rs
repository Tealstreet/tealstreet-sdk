//! Replayable socket liveness and retry policy; wire protocols remain venue-owned.
#[cfg(test)]
use crate::ControlFrame;
use crate::backoff::Backoff;
use crate::engine::CoreCx;
use crate::{Cx, TimerId};

/// A host's close code for a socket it did not dial: no address may stream another account now.
pub const ADDRESSES_FULL: u16 = 4113;

#[derive(Clone, Copy, Debug)]
pub struct Config {
    pub connect_timeout_ms: f64,
    pub auth_timeout_ms: Option<f64>,
    pub idle_timeout_ms: f64,
    pub ping_interval_ms: Option<f64>,
    pub backoff_base_ms: f64,
    pub backoff_cap_ms: f64,
    pub stable_ms: f64,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            connect_timeout_ms: 10_000.0,
            auth_timeout_ms: None,
            idle_timeout_ms: 60_000.0,
            ping_interval_ms: None,
            backoff_base_ms: 1_000.0,
            backoff_cap_ms: 30_000.0,
            stable_ms: 30_000.0,
        }
    }
}

/// The longest a silence window grows to between reconnects: ten minutes.
const MAX_SILENCE_WINDOW_MS: f64 = 600_000.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Timeout {
    Connect,
    Auth,
    Idle,
    /// Open and answering pings, but no data on a feed that streams continuously.
    Silent,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tick {
    Unhandled,
    Handled,
    Ping,
    Reconnect,
    TimedOut(Timeout),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    Stopped,
    Connecting,
    Authenticating,
    Ready,
    Waiting,
}

pub struct Supervisor {
    config: Config,
    phase: Phase,
    #[cfg(feature = "managed-sockets")]
    snapshot_deadline: Option<f64>,
    #[cfg(feature = "socket-native-timing")]
    initial_payload_deadline: Option<f64>,
    #[cfg(feature = "socket-native-timing")]
    stable_anchor: crate::socket_lifecycle::StableAnchor,
    #[cfg(feature = "socket-native-timing")]
    stable_since: f64,
    since: f64,
    received: f64,
    idle_enabled: bool,
    /// The data-silence window while the feed carries a continuous stream; None when not watched.
    data_after_ms: Option<f64>,
    data_received: f64,
    /// Consecutive reconnects for silence without data since: each doubles the window.
    silent_streak: u32,
    next_ping: Option<f64>,
    watch: Option<TimerId>,
    watch_at: Option<f64>,
    retry: Option<TimerId>,
    failures: u32,
}

impl Default for Supervisor {
    fn default() -> Self {
        Self::new(Config::default())
    }
}

impl Supervisor {
    // Venue constants let validation fold away at construction.
    #[inline(always)]
    pub fn new(config: Config) -> Self {
        let positive = |n: f64| n.is_finite() && n > 0.0;
        assert!(positive(config.connect_timeout_ms));
        assert!(config.auth_timeout_ms.is_none_or(positive));
        assert!(positive(config.idle_timeout_ms));
        assert!(config.ping_interval_ms.is_none_or(positive));
        assert!(positive(config.backoff_base_ms));
        assert!(positive(config.backoff_cap_ms));
        assert!(config.backoff_cap_ms >= config.backoff_base_ms);
        assert!(config.stable_ms.is_finite() && config.stable_ms >= 0.0);
        Self {
            config,
            phase: Phase::Stopped,
            #[cfg(feature = "managed-sockets")]
            snapshot_deadline: None,
            #[cfg(feature = "socket-native-timing")]
            initial_payload_deadline: None,
            #[cfg(feature = "socket-native-timing")]
            stable_anchor: crate::socket_lifecycle::StableAnchor::Ready,
            #[cfg(feature = "socket-native-timing")]
            stable_since: 0.,
            since: 0.0,
            received: 0.0,
            idle_enabled: true,
            data_after_ms: None,
            data_received: 0.0,
            silent_streak: 0,
            next_ping: None,
            watch: None,
            watch_at: None,
            retry: None,
            failures: 0,
        }
    }

    /// Call before connecting (or acquiring a connection token).
    pub fn connecting<P>(&mut self, cx: &mut Cx<'_, P>) {
        self.connecting_core(&mut cx.core())
    }

    pub fn opened<P>(&mut self, cx: &mut Cx<'_, P>) {
        self.opened_core(&mut cx.core())
    }

    pub fn authenticated<P>(&mut self, cx: &mut Cx<'_, P>) {
        self.authenticated_core(&mut cx.core())
    }

    /// Call only for traffic belonging to the current connection.
    pub fn received(&mut self, now: f64) {
        if matches!(self.phase, Phase::Authenticating | Phase::Ready) {
            self.received = now;
            let since = self.since;
            #[cfg(feature = "socket-native-timing")]
            let since = match self.stable_anchor {
                crate::socket_lifecycle::StableAnchor::Ready => since,
                crate::socket_lifecycle::StableAnchor::Open => self.stable_since,
            };
            if self.phase == Phase::Ready && now - since >= self.config.stable_ms {
                self.failures = 0;
            }
        }
    }

    #[cfg(feature = "managed-sockets")]
    /// A data frame (not a pong or control) on the current connection.
    pub(crate) fn data(&mut self, now: f64) {
        if matches!(self.phase, Phase::Authenticating | Phase::Ready) {
            self.data_received = now;
            self.silent_streak = 0;
        }
    }

    /// The silence window now: the declared one, doubled per consecutive silent
    /// reconnect, so a feed that stays quiet is not redialled every minute.
    fn data_window(&self) -> Option<f64> {
        self.data_after_ms.map(|ms| {
            (ms * f64::from(1u32 << self.silent_streak.min(4))).min(MAX_SILENCE_WINDOW_MS)
        })
    }

    /// A reconnect for silence the timer did not raise (a repair that escalated).
    pub(crate) fn note_silent_reconnect(&mut self) {
        self.silent_streak = self.silent_streak.saturating_add(1);
    }

    /// How long since the current connection received anything; None when not open.
    #[cfg(feature = "managed-sockets")]
    pub(crate) fn received_age(&self, now: f64) -> Option<f64> {
        matches!(self.phase, Phase::Authenticating | Phase::Ready).then_some(now - self.received)
    }

    #[cfg(feature = "managed-sockets")]
    /// How long a watched, ready feed has gone without data; None when not watched.
    pub(crate) fn data_silent_for(&self, now: f64) -> Option<f64> {
        (self.phase == Phase::Ready && self.data_after_ms.is_some())
            .then_some(now - self.data_received)
    }

    #[cfg(feature = "managed-sockets")]
    pub(crate) fn idle_enabled(&self) -> bool {
        self.idle_enabled
    }

    /// Activate receive supervision only after the declared liveness proof.
    /// Existing callers start enabled. Repeated activation does not refresh
    /// the receive timestamp; traffic admission remains a separate operation.
    pub fn set_idle_enabled<P>(&mut self, cx: &mut Cx<'_, P>, enabled: bool) {
        self.set_idle_enabled_core(&mut cx.core(), enabled)
    }

    /// The same absolute expiry predicate used by timer delivery. Managed
    /// ingress checks it before admitting an open, ACK or liveness frame, so
    /// delayed timer delivery cannot revive an expired connection. This query
    /// does not consume the timer or change phase.
    pub fn expired(&self, now: f64) -> Option<Timeout> {
        #[cfg(feature = "socket-native-timing")]
        if matches!(self.phase, Phase::Authenticating | Phase::Ready)
            && self.initial_payload_deadline.is_some_and(|at| now >= at)
        {
            return Some(Timeout::Auth);
        }
        #[cfg(feature = "managed-sockets")]
        if matches!(self.phase, Phase::Connecting | Phase::Authenticating)
            && self.snapshot_deadline.is_some_and(|at| {
                now >= at
                    && !(self.phase == Phase::Connecting
                        && self.since + self.config.connect_timeout_ms <= at)
            })
        {
            return Some(Timeout::Auth);
        }
        match self.phase {
            Phase::Connecting if now >= self.since + self.config.connect_timeout_ms => {
                Some(Timeout::Connect)
            }
            Phase::Authenticating
                if self
                    .config
                    .auth_timeout_ms
                    .is_some_and(|ms| now >= self.since + ms) =>
            {
                Some(Timeout::Auth)
            }
            Phase::Authenticating | Phase::Ready
                if self.idle_enabled && now >= self.received + self.config.idle_timeout_ms =>
            {
                Some(Timeout::Idle)
            }
            Phase::Ready
                if self
                    .data_window()
                    .is_some_and(|ms| now >= self.data_received + ms) =>
            {
                Some(Timeout::Silent)
            }
            _ => None,
        }
    }

    #[cfg(feature = "socket-native-timing")]
    pub(crate) fn set_stable_anchor(&mut self, anchor: crate::socket_lifecycle::StableAnchor) {
        assert!(self.phase == Phase::Stopped);
        self.stable_anchor = anchor;
    }

    #[cfg(feature = "socket-native-timing")]
    pub(crate) fn arm_initial_payload(&mut self, now: f64, timeout: f64) {
        assert!(
            self.phase == Phase::Connecting && (now + timeout).is_finite() && now + timeout > now
        );
        self.initial_payload_deadline = Some(now + timeout);
    }

    #[cfg(feature = "socket-native-timing")]
    pub(crate) fn initial_payload_pending(&self) -> bool {
        self.initial_payload_deadline.is_some()
            && matches!(self.phase, Phase::Authenticating | Phase::Ready)
    }

    #[cfg(feature = "socket-native-timing")]
    pub(crate) fn complete_initial_payload(&mut self) {
        self.initial_payload_deadline = None;
    }

    pub fn set_ping_interval<P>(&mut self, cx: &mut Cx<'_, P>, interval_ms: Option<f64>) {
        self.set_ping_interval_core(&mut cx.core(), interval_ms)
    }

    /// Negotiate a protocol's welcome/auth bound without extending its start time.
    pub fn set_auth_timeout<P>(&mut self, cx: &mut Cx<'_, P>, timeout_ms: Option<f64>) {
        self.set_auth_timeout_core(&mut cx.core(), timeout_ms)
    }

    /// Retire supervision and schedule exactly one retry. The venue closes its socket.
    pub fn retry<P>(&mut self, cx: &mut Cx<'_, P>) {
        self.retry_core(&mut cx.core())
    }

    /// The minimum may enforce an upstream rate-limit/token-acquisition pause.
    pub fn retry_after<P>(&mut self, cx: &mut Cx<'_, P>, minimum_ms: f64) {
        self.retry_after_core(&mut cx.core(), minimum_ms)
    }

    /// Reconnect at once without counting a failure: the venue refused this
    /// route, not the transport. The caller bounds how often it skips backoff.
    pub fn retry_now<P>(&mut self, cx: &mut Cx<'_, P>) {
        self.retry_now_core(&mut cx.core())
    }

    pub fn cancel<P>(&mut self, cx: &mut Cx<'_, P>) {
        self.cancel_core(&mut cx.core())
    }

    pub fn owns_timer(&self, timer: TimerId) -> bool {
        self.watch == Some(timer) || self.retry == Some(timer)
    }

    pub fn is_waiting(&self) -> bool {
        self.phase == Phase::Waiting
    }

    pub fn on_timer<P>(&mut self, cx: &mut Cx<'_, P>, timer: TimerId) -> Tick {
        self.on_timer_core(&mut cx.core(), timer)
    }

    fn rearm(&mut self, cx: &mut CoreCx<'_>) {
        if let Some(timer) = self.watch.take() {
            cx.clear_timer(timer);
        }
        self.arm(cx);
    }

    fn arm(&mut self, cx: &mut CoreCx<'_>) {
        if let Some(at) = self.next_watch_at(cx.now) {
            self.watch = Some(cx.set_timer(at - cx.now));
            self.watch_at = Some(at);
        } else {
            self.watch_at = None;
        }
    }
    fn next_watch_at(&self, now: f64) -> Option<f64> {
        self.next_watch_at_from(now, self.since)
    }
    fn next_watch_at_from(&self, now: f64, since: f64) -> Option<f64> {
        let idle = self
            .idle_enabled
            .then_some(self.received + self.config.idle_timeout_ms);
        let deadline = match self.phase {
            Phase::Connecting => Some(since + self.config.connect_timeout_ms),
            Phase::Authenticating => {
                let auth = self.config.auth_timeout_ms.map(|ms| since + ms);
                match (auth, idle) {
                    (Some(a), Some(i)) => Some(a.min(i)),
                    (auth, idle) => auth.or(idle),
                }
            }
            Phase::Ready => {
                let silent = self.data_window().map(|ms| self.data_received + ms);
                match (idle, silent) {
                    (Some(i), Some(d)) => Some(i.min(d)),
                    (idle, silent) => idle.or(silent),
                }
            }
            Phase::Stopped | Phase::Waiting => return None,
        };
        #[cfg(feature = "managed-sockets")]
        let deadline = match (deadline, self.snapshot_deadline) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        #[cfg(feature = "socket-native-timing")]
        let deadline = match (deadline, self.initial_payload_deadline) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        let deadline = match (deadline, self.next_ping) {
            (Some(at), Some(ping)) => Some(at.min(ping)),
            (deadline, ping) => deadline.or(ping),
        };
        deadline.map(|deadline| now + (deadline - now).clamp(0.0, 5_000.0))
    }
}

impl Supervisor {
    #[inline(never)]
    pub(crate) fn connecting_core(&mut self, cx: &mut CoreCx<'_>) {
        self.cancel_core(cx);
        #[cfg(feature = "managed-sockets")]
        {
            self.snapshot_deadline = None;
        }
        self.phase = Phase::Connecting;
        self.since = cx.now;
        #[cfg(feature = "socket-native-timing")]
        {
            self.stable_since = cx.now;
        }
        self.received = cx.now;
        self.data_received = cx.now;
        self.arm(cx);
    }
    #[inline(never)]
    pub(crate) fn opened_core(&mut self, cx: &mut CoreCx<'_>) {
        if self.phase != Phase::Connecting {
            return;
        }
        self.phase = if self.config.auth_timeout_ms.is_some() {
            Phase::Authenticating
        } else {
            Phase::Ready
        };
        self.since = cx.now;
        #[cfg(feature = "socket-native-timing")]
        {
            self.stable_since = cx.now;
        }
        self.received = cx.now;
        self.data_received = cx.now;
        self.next_ping = self.config.ping_interval_ms.map(|ms| cx.now + ms);
        self.rearm(cx);
    }
    #[inline(never)]
    pub(crate) fn authenticated_core(&mut self, cx: &mut CoreCx<'_>) {
        if self.phase == Phase::Authenticating {
            #[cfg(feature = "managed-sockets")]
            {
                self.snapshot_deadline = None;
            }
            self.phase = Phase::Ready;
            self.since = cx.now;
            self.received = cx.now;
            self.data_received = cx.now;
            self.rearm(cx);
        }
    }
    #[cfg(feature = "managed-sockets")]
    pub(crate) fn authentication_progress_core(&mut self, cx: &mut CoreCx<'_>) {
        let Some(timeout) = self.config.auth_timeout_ms else {
            return;
        };
        let deadline = cx.now + timeout;
        if self.phase != Phase::Authenticating
            || !cx.now.is_finite()
            || !deadline.is_finite()
            || deadline <= cx.now
            || self.expired(cx.now).is_some()
        {
            return;
        }
        let Some(at) = self.next_watch_at_from(cx.now, cx.now) else {
            return;
        };
        // Allocate before replacing the old origin/watch; exhaustion keeps the
        // old bound intact and uses the existing fatal engine boundary.
        let timer = cx.set_timer(at - cx.now);
        if let Some(old) = self.watch.replace(timer) {
            cx.clear_timer(old);
        }
        self.since = cx.now;
        self.watch_at = Some(at);
    }
    #[cfg(feature = "managed-sockets")]
    pub(crate) fn set_data_watch_core(&mut self, cx: &mut CoreCx<'_>, after_ms: Option<f64>) {
        if self.data_after_ms == after_ms {
            return;
        }
        assert!(after_ms.is_none_or(|ms| ms.is_finite() && ms > 0.0));
        self.data_after_ms = after_ms;
        self.data_received = cx.now;
        if matches!(self.phase, Phase::Authenticating | Phase::Ready) {
            self.rearm(cx);
        }
    }
    pub(crate) fn set_idle_enabled_core(&mut self, cx: &mut CoreCx<'_>, enabled: bool) {
        if self.idle_enabled == enabled {
            return;
        }
        self.idle_enabled = enabled;
        if enabled {
            self.received = cx.now;
        }
        if enabled
            && self
                .watch_at
                .zip(self.next_watch_at(cx.now))
                .is_some_and(|(old, new)| old <= new)
        {
            return;
        }
        self.rearm(cx);
    }
    #[cfg(feature = "managed-sockets")]
    pub(crate) fn retain_snapshot_deadline_core(&mut self, cx: &mut CoreCx<'_>, at: f64) {
        assert!(self.phase == Phase::Connecting && at.is_finite() && at > cx.now);
        self.snapshot_deadline = Some(at);
        if self
            .watch_at
            .zip(self.next_watch_at(cx.now))
            .is_none_or(|(old, new)| new < old)
        {
            self.rearm(cx);
        }
    }
    pub(crate) fn set_ping_interval_core(&mut self, cx: &mut CoreCx<'_>, interval_ms: Option<f64>) {
        assert!(interval_ms.is_none_or(|ms| ms.is_finite() && ms > 0.0));
        self.config.ping_interval_ms = interval_ms;
        if matches!(self.phase, Phase::Authenticating | Phase::Ready) {
            self.next_ping = interval_ms.map(|ms| cx.now + ms);
            self.rearm(cx);
        }
    }
    pub(crate) fn set_auth_timeout_core(&mut self, cx: &mut CoreCx<'_>, timeout_ms: Option<f64>) {
        assert!(timeout_ms.is_none_or(|ms| ms.is_finite() && ms > 0.0));
        assert!(self.phase != Phase::Authenticating || timeout_ms.is_some());
        self.config.auth_timeout_ms = timeout_ms;
        if self.phase == Phase::Authenticating {
            self.rearm(cx);
        }
    }
    pub(crate) fn retry_core(&mut self, cx: &mut CoreCx<'_>) {
        self.retry_after_core(cx, 0.0);
    }
    #[inline(never)]
    pub(crate) fn retry_after_core(&mut self, cx: &mut CoreCx<'_>, minimum_ms: f64) {
        if self.retry.is_some() {
            return;
        }
        self.cancel_core(cx);
        let nominal = Backoff::new(self.config.backoff_base_ms, 31, self.config.backoff_cap_ms)
            .delay(self.failures);
        self.failures = self.failures.saturating_add(1);
        let delay = cx.jittered(nominal).max(minimum_ms.max(0.0));
        self.phase = Phase::Waiting;
        let timer = cx.set_timer(delay);
        self.retry = Some(timer);
        if minimum_ms <= 0.0 {
            cx.note_socket_backoff(timer);
        }
    }
    pub(crate) fn retry_now_core(&mut self, cx: &mut CoreCx<'_>) {
        if self.retry.is_some() {
            return;
        }
        self.cancel_core(cx);
        self.phase = Phase::Waiting;
        self.retry = Some(cx.set_timer(0.0));
    }
    #[inline(never)]
    pub(crate) fn cancel_core(&mut self, cx: &mut CoreCx<'_>) {
        if let Some(timer) = self.watch.take() {
            cx.clear_timer(timer);
        }
        if let Some(timer) = self.retry.take() {
            cx.clear_timer(timer);
        }
        self.watch_at = None;
        #[cfg(feature = "socket-native-timing")]
        {
            self.initial_payload_deadline = None;
        }
        #[cfg(feature = "managed-sockets")]
        {
            self.snapshot_deadline = None;
        }
        self.phase = Phase::Stopped;
        self.next_ping = None;
    }
    #[inline(never)]
    pub(crate) fn on_timer_core(&mut self, cx: &mut CoreCx<'_>, timer: TimerId) -> Tick {
        if self.retry == Some(timer) {
            self.retry = None;
            self.phase = Phase::Stopped;
            return Tick::Reconnect;
        }
        if self.watch != Some(timer) {
            return Tick::Unhandled;
        }
        self.watch = None;
        self.watch_at = None;
        if let Some(timeout) = self.expired(cx.now) {
            // Retire first; late activity cannot rescue an expired connection.
            self.phase = Phase::Stopped;
            self.next_ping = None;
            if timeout == Timeout::Silent {
                self.note_silent_reconnect();
            }
            return Tick::TimedOut(timeout);
        }
        let ping = self.next_ping.is_some_and(|at| cx.now >= at);
        if ping {
            self.next_ping = self.config.ping_interval_ms.map(|ms| cx.now + ms);
        }
        self.arm(cx);
        if ping { Tick::Ping } else { Tick::Handled }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::book::Book;
    use crate::{Action, Command, Engine, Event, Response, SocketId, Venue};

    struct Probe {
        supervisor: Supervisor,
        socket: Option<SocketId>,
        ticks: Vec<Tick>,
    }

    impl Probe {
        fn connect(&mut self, cx: &mut Cx<'_, ()>) {
            self.supervisor.connecting(cx);
            self.socket = Some(cx.connect("wss://socket.test"));
        }

        fn fail(&mut self, cx: &mut Cx<'_, ()>) {
            if let Some(socket) = self.socket.take() {
                cx.close(socket);
            }
            self.supervisor.retry(cx);
        }
    }

    impl Venue for Probe {
        type Pending = ();
        fn start(&mut self, cx: &mut Cx<'_, ()>) {
            self.connect(cx);
        }
        fn on_open(&mut self, cx: &mut Cx<'_, ()>, socket: SocketId) {
            if self.socket == Some(socket) {
                self.supervisor.opened(cx);
            }
        }
        fn on_message(&mut self, cx: &mut Cx<'_, ()>, socket: SocketId, text: &str) {
            if self.socket != Some(socket) {
                return;
            }
            match text {
                "auth" => self.supervisor.authenticated(cx),
                "fail" => self.fail(cx),
                "stop" => self.supervisor.cancel(cx),
                "short-ping" => self.supervisor.set_ping_interval(cx, Some(100.0)),
                "short-auth" => self.supervisor.set_auth_timeout(cx, Some(1_000.0)),
                "idle-disable" => self.supervisor.set_idle_enabled(cx, false),
                "idle-enable" => self.supervisor.set_idle_enabled(cx, true),
                "rate-limit" => {
                    if let Some(socket) = self.socket.take() {
                        cx.close(socket);
                    }
                    self.supervisor.retry_after(cx, 60_000.0);
                }
                _ => self.supervisor.received(cx.now),
            }
        }
        fn on_close(&mut self, cx: &mut Cx<'_, ()>, socket: SocketId, _code: u16) {
            if self.socket == Some(socket) {
                self.fail(cx);
            }
        }
        fn on_timer(&mut self, cx: &mut Cx<'_, ()>, timer: TimerId) {
            let tick = self.supervisor.on_timer(cx, timer);
            self.ticks.push(tick);
            match tick {
                Tick::TimedOut(_) => self.fail(cx),
                Tick::Reconnect => self.connect(cx),
                Tick::Ping => {
                    if let Some(socket) = self.socket {
                        cx.send(socket, ControlFrame::heartbeat("native-ping"));
                    }
                }
                _ => {}
            }
        }
        fn on_response(&mut self, _cx: &mut Cx<'_, ()>, _pending: (), _response: Response<'_>) {}
        fn on_request_failed(&mut self, _cx: &mut Cx<'_, ()>, _pending: (), _error: &str) {}
        fn on_command(&mut self, _cx: &mut Cx<'_, ()>, _command: Command) {}
        fn book(&self, _symbol: &str) -> Option<&Book> {
            None
        }
        fn books(&self) -> Box<dyn Iterator<Item = (&str, &Book)> + '_> {
            Box::new(std::iter::empty())
        }
    }

    struct Harness {
        engine: Engine<Probe>,
        now: f64,
        timers: crate::IdMap<TimerId, f64>,
        closed: Vec<SocketId>,
        pings: Vec<SocketId>,
    }

    impl Harness {
        fn new(config: Config, now: f64) -> Self {
            Self::with_seed(config, now, 17)
        }
        fn with_seed(config: Config, now: f64, seed: u64) -> Self {
            let mut h = Self {
                engine: Engine::new(
                    Probe {
                        supervisor: Supervisor::new(config),
                        socket: None,
                        ticks: Vec::new(),
                    },
                    Some(crate::test_support::seeded_entropy(seed)),
                )
                .unwrap(),
                now,
                timers: Default::default(),
                closed: Vec::new(),
                pings: Vec::new(),
            };
            h.engine.start(now);
            h.collect();
            h
        }
        fn collect(&mut self) {
            for action in self.engine.drain_actions() {
                match action {
                    Action::SetTimer { timer, at_ms } => {
                        self.timers.insert(timer, at_ms);
                    }
                    Action::ClearTimer { timer } => {
                        self.timers.remove(&timer);
                    }
                    Action::WsClose { socket } => self.closed.push(socket),
                    Action::WsSend { socket, text } => {
                        assert_eq!(text, "native-ping");
                        self.pings.push(socket);
                    }
                    _ => {}
                }
            }
        }
        fn event(&mut self, event: Event<'_>) {
            self.engine.handle(self.now, event);
            self.collect();
        }
        fn socket(&self) -> SocketId {
            self.engine.venue().socket.unwrap()
        }
        fn open(&mut self) {
            self.event(Event::WsOpened {
                socket: self.socket(),
            });
        }
        fn message(&mut self, text: &str) {
            self.event(Event::WsMessage {
                socket: self.socket(),
                text,
            });
        }
        fn advance(&mut self, until: f64) {
            let mut limit = 1_000;
            while let Some((&timer, &at_ms)) = self
                .timers
                .iter()
                .filter(|(_, at)| **at <= until)
                .min_by(|a, b| a.1.total_cmp(b.1))
            {
                limit -= 1;
                assert!(limit > 0, "timer failed to make progress");
                self.now = at_ms;
                self.timers.remove(&timer);
                self.event(Event::TimerFired { timer });
            }
            self.now = until;
        }
        fn retry_delay(&self) -> f64 {
            let timer = self.engine.venue().supervisor.retry.unwrap();
            self.timers[&timer] - self.now
        }
    }

    #[test]
    fn never_opened_socket_expires_closes_and_retries_once() {
        let mut h = Harness::new(Config::default(), 0.0);
        let old = h.socket();
        h.advance(10_000.0);
        assert_eq!(h.closed, [old]);
        assert!(
            h.engine
                .venue()
                .ticks
                .contains(&Tick::TimedOut(Timeout::Connect))
        );
        let delay = h.retry_delay();
        assert!((750.0..=1_000.0).contains(&delay));
        h.event(Event::WsClosed {
            socket: old,
            code: 1006,
        });
        assert_eq!(h.retry_delay(), delay);
        assert_eq!(h.closed, [old]);
        h.advance(h.now + delay);
        assert_ne!(h.socket(), old);
    }

    #[test]
    fn pongs_never_extend_auth_deadline() {
        let mut h = Harness::new(
            Config {
                auth_timeout_ms: Some(10_000.0),
                ping_interval_ms: Some(1_000.0),
                ..Config::default()
            },
            0.0,
        );
        h.open();
        let old = h.socket();
        for now in 1..10 {
            h.advance(f64::from(now) * 1_000.0);
            h.message("pong");
        }
        h.advance(10_000.0);
        assert_eq!(h.closed, [old]);
        assert!(
            h.engine
                .venue()
                .ticks
                .contains(&Tick::TimedOut(Timeout::Auth))
        );
        assert_eq!(h.pings.len(), 9);
    }

    #[test]
    fn successful_auth_cancels_auth_timer_but_not_receive_watchdog() {
        let mut h = Harness::new(
            Config {
                auth_timeout_ms: Some(10_000.0),
                idle_timeout_ms: 20_000.0,
                ..Config::default()
            },
            0.0,
        );
        h.open();
        let old_timer = h.engine.venue().supervisor.watch.unwrap();
        h.advance(4_000.0);
        h.message("auth");
        h.event(Event::TimerFired { timer: old_timer });
        h.advance(23_999.0);
        assert!(h.closed.is_empty());
        h.advance(24_000.0);
        assert_eq!(h.closed.len(), 1);
        assert!(
            h.engine
                .venue()
                .ticks
                .contains(&Tick::TimedOut(Timeout::Idle))
        );
    }

    #[test]
    fn repeated_opens_and_auth_rejections_increase_delay_up_to_cap() {
        let mut h = Harness::new(
            Config {
                auth_timeout_ms: Some(1_000.0),
                ..Config::default()
            },
            0.0,
        );
        for attempt in 0..40 {
            h.open();
            h.message("fail");
            let nominal = (1_000.0 * 2f64.powi(attempt.min(31))).min(30_000.0);
            let delay = h.retry_delay();
            assert!((nominal * 0.75..=nominal).contains(&delay));
            h.advance(h.now + delay);
        }
        assert_eq!(h.engine.venue().supervisor.failures, 40);
    }

    #[test]
    fn stable_ready_traffic_resets_backoff_while_old_socket_traffic_does_not() {
        let mut h = Harness::new(Config::default(), 0.0);
        let old = h.socket();
        h.message("fail");
        h.advance(h.now + h.retry_delay());
        h.open();
        h.advance(h.now + 30_000.0);
        h.event(Event::WsMessage {
            socket: old,
            text: "pong",
        });
        assert_eq!(h.engine.venue().supervisor.failures, 1);
        h.message("valid");
        assert_eq!(h.engine.venue().supervisor.failures, 0);
        h.message("fail");
        assert!((750.0..=1_000.0).contains(&h.retry_delay()));
    }

    #[test]
    fn jitter_is_replayable_independently_of_clock() {
        let fail = |now| {
            let mut h = Harness::new(Config::default(), now);
            h.message("fail");
            h.retry_delay()
        };
        assert_eq!(fail(100.0), fail(100.0));
        assert_eq!(fail(100.0), fail(101.0));
        let mut other = Harness::with_seed(Config::default(), 100.0, 18);
        other.message("fail");
        assert_ne!(fail(100.0), other.retry_delay());
    }

    #[test]
    fn cancel_retires_all_timers_and_prevents_automatic_recovery() {
        let mut h = Harness::new(Config::default(), 0.0);
        h.open();
        let old = h.engine.venue().supervisor.watch.unwrap();
        h.message("stop");
        assert!(h.timers.is_empty());
        h.event(Event::TimerFired { timer: old });
        h.advance(1_000_000.0);
        assert!(h.closed.is_empty());
        assert!(h.pings.is_empty());
    }

    #[test]
    fn negotiated_ping_interval_replaces_old_timer_without_changing_auth_start() {
        let mut h = Harness::new(
            Config {
                auth_timeout_ms: Some(10_000.0),
                ..Config::default()
            },
            0.0,
        );
        h.open();
        h.advance(500.0);
        h.message("short-ping");
        h.advance(600.0);
        assert_eq!(h.pings.len(), 1);
        h.message("short-auth");
        h.advance(1_000.0);
        assert!(
            h.engine
                .venue()
                .ticks
                .contains(&Tick::TimedOut(Timeout::Auth))
        );
    }

    #[test]
    fn rate_limit_floor_survives_small_jittered_delay() {
        let mut h = Harness::new(Config::default(), 0.0);
        h.message("rate-limit");
        assert_eq!(h.retry_delay(), 60_000.0);
        h.advance(59_999.0);
        assert!(h.engine.venue().socket.is_none());
        h.advance(60_000.0);
        assert!(h.engine.venue().socket.is_some());
    }

    #[test]
    fn fractional_retry_timestamps_expire_without_zero_delay_timer_loops() {
        for start in [813.297_568_491_074_2, 10_731.000_000_000_002, 0.1] {
            let mut connecting = Harness::new(Config::default(), start);
            connecting.advance(start + 10_000.0);
            assert_eq!(connecting.closed.len(), 1);

            let mut auth = Harness::new(
                Config {
                    auth_timeout_ms: Some(10_000.0),
                    ..Config::default()
                },
                start,
            );
            auth.open();
            auth.advance(start + 10_000.0);
            assert_eq!(auth.closed.len(), 1);

            let mut idle = Harness::new(Config::default(), start);
            idle.open();
            idle.advance(start + 60_000.0);
            assert_eq!(idle.closed.len(), 1);
        }
    }

    #[test]
    fn ingress_expiry_query_is_absolute_and_does_not_consume_watchdog() {
        let mut h = Harness::new(
            Config {
                auth_timeout_ms: Some(10_000.0),
                ..Config::default()
            },
            0.25,
        );
        let supervisor = &h.engine.venue().supervisor;
        assert_eq!(supervisor.expired(10_000.249), None);
        assert_eq!(supervisor.expired(10_000.25), Some(Timeout::Connect));
        let timer = supervisor.watch;
        assert_eq!(supervisor.expired(20_000.0), Some(Timeout::Connect));
        assert_eq!(supervisor.watch, timer);
        h.open();
        assert_eq!(h.engine.venue().supervisor.expired(10_000.249), None);
        assert_eq!(
            h.engine.venue().supervisor.expired(10_000.25),
            Some(Timeout::Auth)
        );
        // Merely querying leaves the ordinary timer path intact.
        h.advance(10_000.25);
        assert_eq!(h.closed.len(), 1);
        assert!(
            h.engine
                .venue()
                .ticks
                .contains(&Tick::TimedOut(Timeout::Auth))
        );
    }

    #[test]
    fn idle_activation_starts_at_proof_and_repeated_activation_does_not_extend_it() {
        let mut h = Harness::new(
            Config {
                idle_timeout_ms: 45_000.0,
                ..Config::default()
            },
            0.0,
        );
        h.message("idle-disable");
        h.open();
        h.advance(500_000.0);
        assert!(h.closed.is_empty());
        assert!(h.timers.is_empty());
        assert_eq!(h.engine.venue().supervisor.expired(h.now), None);
        h.message("idle-enable");
        h.advance(530_000.0);
        h.message("idle-enable");
        assert_eq!(h.engine.venue().supervisor.expired(544_999.0), None);
        assert_eq!(
            h.engine.venue().supervisor.expired(545_000.0),
            Some(Timeout::Idle)
        );
        h.advance(545_000.0);
        assert_eq!(h.closed.len(), 1);
    }

    #[test]
    fn disabled_idle_preserves_connect_auth_bounds_and_ping_cadence() {
        let config = Config {
            connect_timeout_ms: 1_000.0,
            auth_timeout_ms: Some(2_000.0),
            idle_timeout_ms: 100.0,
            ping_interval_ms: Some(500.0),
            ..Config::default()
        };
        let mut unopened = Harness::new(config, 0.0);
        unopened.message("idle-disable");
        unopened.advance(1_000.0);
        assert!(
            unopened
                .engine
                .venue()
                .ticks
                .contains(&Tick::TimedOut(Timeout::Connect))
        );
        let mut auth = Harness::new(config, 0.0);
        auth.message("idle-disable");
        auth.open();
        auth.advance(1_999.0);
        assert_eq!(auth.pings.len(), 3);
        assert!(auth.closed.is_empty());
        auth.advance(2_000.0);
        assert!(
            auth.engine
                .venue()
                .ticks
                .contains(&Tick::TimedOut(Timeout::Auth))
        );
    }

    #[test]
    fn traffic_refresh_after_activation_and_disabled_idle_without_ping_are_independent() {
        let mut h = Harness::new(Config::default(), 0.0);
        h.open();
        h.advance(1_000.0);
        h.message("idle-disable");
        assert!(h.timers.is_empty());
        h.advance(100_000.0);
        h.message("idle-enable");
        h.advance(120_000.0);
        h.message("valid");
        assert_eq!(h.engine.venue().supervisor.expired(160_000.0), None);
        h.advance(180_000.0);
        assert_eq!(h.closed.len(), 1);
    }
}
