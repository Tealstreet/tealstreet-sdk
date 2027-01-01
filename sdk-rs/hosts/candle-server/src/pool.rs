//! Bounded pool of public, REST-only native engines, after the TS
//! `exchange-pool.ts`: one resident per venue, LRU past the cap, an idle sweep,
//! and in-flight requests holding a resident against eviction.
//!
//! Engines run public-only with the public feed disabled, so no feed socket is
//! opened (Bitrue opens one for candle reads and closes it when idle); startup
//! still loads markets, which many venues need to resolve a candle instrument.

use safe_cex_engine::model::Market;
use safe_cex_engine::wire::{section, sections};
use safe_cex_engine::{
    Command, Engine, Notice, Venue,
    log::{Level, code},
};
use safe_cex_native::{Host, HostEvent, NetworkTransport};
use serde_json::Value;
use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    rc::Rc,
    time::Duration,
};
use tokio::sync::{Notify, mpsc, oneshot, watch};

const STARTUP_WAIT: Duration = Duration::from_secs(30);
const FLUSH_EVERY: Duration = Duration::from_millis(50);
const MARKETS_RELOAD_MIN_INTERVAL_MS: f64 = 60_000.;
/// A rate-limited venue that names no wait is left alone this long.
const RATE_LIMIT_WAIT_MS: f64 = 10_000.;
pub const SWEEP_INTERVAL: Duration = Duration::from_secs(60);
/// Candle command deadline; the engine's own reads time out well inside it.
const COMMAND_TIMEOUT: Duration = Duration::from_secs(120);

pub fn now_ms() -> f64 {
    safe_cex_native::now_ms()
}

/// The owner spells integers as floats (`5000.0`); JSON from JS never does,
/// and the command decoder's integer fields refuse them.
fn js_integer(value: &Value) -> Value {
    match value.as_f64() {
        Some(number) if number.fract() == 0. && number.abs() <= 9_007_199_254_740_991. => {
            Value::from(number as i64)
        }
        _ => value.clone(),
    }
}

/// What the engine reports back, shared with its host's callbacks.
#[derive(Default)]
struct Shared {
    markets: RefCell<Rc<Vec<Market>>>,
    markets_loaded: Cell<bool>,
    error_seq: Cell<u64>,
    startup_read_failed: Cell<bool>,
    startup_over: Cell<bool>,
    startup_signal: Notify,
    last_error: RefCell<Option<String>>,
    /// Until when the venue's rate limit holds every request back, on `now_ms`, and why.
    rate_limited_until: Cell<f64>,
    rate_limit_reason: RefCell<Option<String>>,
    pending: RefCell<HashMap<u32, oneshot::Sender<Result<String, String>>>>,
    frames: RefCell<Option<watch::Sender<u64>>>,
}

impl Shared {
    fn on_frame(&self, frame: &[u8], store: &safe_cex_engine::Store) {
        if sections(frame).any(|(kind, _)| kind == section::MARKETS) {
            *self.markets.borrow_mut() = Rc::new(store.markets().to_vec());
        }
        self.markets_loaded.set(store.loaded().markets);
        if let Some(frames) = &*self.frames.borrow() {
            frames.send_modify(|count| *count += 1);
        }
    }

    fn on_notice(&self, notice: Notice) {
        match notice {
            Notice::CommandDone { command, result } => self.settle(command, Ok(result)),
            Notice::CommandFailed { command, error } => {
                if error.kind == Some(safe_cex_engine::ErrorKind::RateLimited) {
                    let wait = error.retry_after_ms.unwrap_or(RATE_LIMIT_WAIT_MS);
                    let until = self.rate_limited_until.get().max(now_ms() + wait);
                    self.rate_limited_until.set(until);
                    *self.rate_limit_reason.borrow_mut() = Some(error.message.clone());
                }
                self.settle(command, Err(error.message));
            }
            Notice::Event(event) => self.on_event(event),
            Notice::StartupFailed { error, .. } => {
                self.error_seq.set(self.error_seq.get() + 1);
                eprintln!("[candle-server] exchange startup failed: {}", error.message);
                *self.last_error.borrow_mut() = Some(error.message);
                self.startup_signal.notify_one();
            }
            _ => {}
        }
    }

    fn on_event(&self, event: safe_cex_engine::LogEvent) {
        // A failed or empty catalogue read keeps retrying inside the engine at
        // Warn, so no error ends the startup wait; requests must not sit it out.
        if matches!(event.code, code::REQUEST_FAILED | code::SNAPSHOT_DISCARDED)
            && !self.startup_over.get()
        {
            eprintln!(
                "[candle-server] exchange startup read failed code={} message={}",
                event.code, event.message
            );
            self.startup_read_failed.set(true);
            self.startup_signal.notify_one();
        }
        // An error-level event is the venue's failure signal, like the TS
        // emitter 'error' channel the pool latches.
        if event.level == Level::Error {
            self.error_seq.set(self.error_seq.get() + 1);
            eprintln!(
                "[candle-server] exchange reported an error code={} message={}",
                event.code, event.message
            );
            *self.last_error.borrow_mut() = Some(event.message);
            self.startup_signal.notify_one();
        } else if event.code == code::STARTUP_DEGRADED {
            // Carries the cause (such as an empty catalogue) once retries add up.
            eprintln!("[candle-server] {}", event.message);
        }
    }

    /// Until the catalogue is in or a read of it has failed; the engine retries on.
    async fn startup_settled(&self, frames: &mut watch::Receiver<u64>) {
        let errors = self.error_seq.get();
        while !self.markets_loaded.get()
            && !self.startup_read_failed.get()
            && self.error_seq.get() == errors
        {
            tokio::select! {
                changed = frames.changed() => if changed.is_err() { return },
                () = self.startup_signal.notified() => {}
            }
        }
    }

    fn rate_limited_for(&self, now: f64) -> Option<f64> {
        let left = self.rate_limited_until.get() - now;
        (left > 0.).then_some(left)
    }

    fn settle(&self, command: u32, result: Result<String, String>) {
        if let Some(reply) = self.pending.borrow_mut().remove(&command) {
            let _ = reply.send(result);
        }
    }
}

pub struct Resident {
    pub name: String,
    shared: Rc<Shared>,
    commands: mpsc::UnboundedSender<Command>,
    task: tokio::task::JoinHandle<()>,
    frames: watch::Receiver<u64>,
    next_command: Cell<u32>,
    in_flight: Cell<u32>,
    last_used: Cell<f64>,
    last_markets_load: Cell<f64>,
    settled: watch::Receiver<bool>,
}

impl Resident {
    pub fn markets(&self) -> Rc<Vec<Market>> {
        self.shared.markets.borrow().clone()
    }

    pub fn markets_loaded(&self) -> bool {
        self.shared.markets_loaded.get()
    }

    pub fn error_seq(&self) -> u64 {
        self.shared.error_seq.get()
    }

    pub fn last_error(&self) -> Option<String> {
        self.shared.last_error.borrow().clone()
    }

    pub fn last_rate_limit(&self) -> Option<String> {
        self.shared.rate_limit_reason.borrow().clone()
    }

    /// How long the venue's rate limit still holds requests back, if it does.
    pub fn rate_limited_for(&self, now: f64) -> Option<f64> {
        self.shared.rate_limited_for(now)
    }

    pub fn knows_symbol(&self, symbol: &str) -> bool {
        self.markets().iter().any(|market| market.symbol == symbol)
    }

    async fn command(&self, mut json: serde_json::Map<String, Value>) -> Result<String, String> {
        let id = self.next_command.get();
        self.next_command.set(id.wrapping_add(1).max(1));
        json.insert("command".into(), id.into());
        let command = safe_cex_engine::command::decode_command(&Value::Object(json).to_string())
            .map_err(|error| error.to_string())?;
        let (reply, result) = oneshot::channel();
        self.shared.pending.borrow_mut().insert(id, reply);
        if self.commands.send(command).is_err() {
            self.shared.pending.borrow_mut().remove(&id);
            return Err("Exchange engine stopped".into());
        }
        match tokio::time::timeout(COMMAND_TIMEOUT, result).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => Err("Exchange engine stopped".into()),
            Err(_) => {
                self.shared.pending.borrow_mut().remove(&id);
                Err("Exchange command timed out".into())
            }
        }
    }

    /// `fetchOHLCV({symbol, interval, from, to, limit})` with the cache's options.
    pub async fn fetch_candles(&self, symbol: &str, options: &Value) -> Result<Value, String> {
        let mut json = serde_json::Map::new();
        json.insert("op".into(), "fetchCandles".into());
        json.insert("symbol".into(), symbol.into());
        for field in ["interval", "limit", "from", "to"] {
            if let Some(value) = options.get(field).filter(|value| !value.is_null()) {
                json.insert(field.into(), js_integer(value));
            }
        }
        let result = self.command(json).await?;
        serde_json::from_str(&result).map_err(|error| error.to_string())
    }

    /// Re-read markets at most once a minute; resolves to whether they are loaded.
    pub async fn reload_markets(&self) -> bool {
        if now_ms() - self.last_markets_load.get() < MARKETS_RELOAD_MIN_INTERVAL_MS {
            return self.markets_loaded();
        }
        self.last_markets_load.set(now_ms());
        let mut frames = self.frames.clone();
        frames.mark_unchanged();
        let mut json = serde_json::Map::new();
        json.insert("op".into(), "refreshMarkets".into());
        match self.command(json).await {
            Ok(_) => {
                // The refreshed catalogue reaches us with the next flush frame.
                let _ = tokio::time::timeout(FLUSH_EVERY * 4, frames.changed()).await;
            }
            Err(error) => {
                eprintln!(
                    "[candle-server] {} market reload failed: {error}",
                    self.name
                );
                self.shared.markets_loaded.set(false);
            }
        }
        self.markets_loaded()
    }
}

impl Drop for Resident {
    fn drop(&mut self) {
        self.task.abort();
    }
}

struct Launch {
    shared: Rc<Shared>,
}

impl safe_cex_venues::Visit for Launch {
    type Output = (mpsc::UnboundedSender<Command>, tokio::task::JoinHandle<()>);

    fn visit<V: Venue + 'static>(self, engine: Engine<V>) -> Self::Output {
        let (commands, inbox) = mpsc::unbounded_channel();
        let host = Host::new(engine, NetworkTransport::new());
        // Historical REST only: optional polling (tickers, reconciliation) stays paused.
        let _ = host
            .event_sender()
            .send(HostEvent::PollScaleChanged(f64::INFINITY));
        let frames = self.shared.clone();
        let notices = self.shared;
        let task = tokio::task::spawn_local(async move {
            host.run_with_store(
                inbox,
                FLUSH_EVERY,
                move |frame, store| frames.on_frame(frame, store),
                move |notice| notices.on_notice(notice),
            )
            .await;
        });
        (commands, task)
    }
}

/// A request's hold on a resident; eviction skips it until dropped.
pub struct Held(Rc<Resident>);

impl std::ops::Deref for Held {
    type Target = Resident;
    fn deref(&self) -> &Resident {
        &self.0
    }
}

impl Held {
    /// The resident itself, for callbacks that run inside this hold.
    pub fn engine(&self) -> Rc<Resident> {
        self.0.clone()
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        self.0.in_flight.set(self.0.in_flight.get() - 1);
        self.0.last_used.set(now_ms());
    }
}

/// Cold starts each load a venue catalogue; bounding them keeps a caller
/// cycling exchanges from turning the pool into a venue-request amplifier.
const MAX_CONCURRENT_STARTS: usize = 3;

/// The public engine behind `venue`. A chart names its account's venue, so the
/// markets an account can add to that venue must be loaded here too.
fn engine_options(venue: &str) -> serde_json::Result<safe_cex_venues::EngineOptions> {
    serde_json::from_value(serde_json::json!({
        "publicDataOnly": true,
        "publicFeed": {"mode": "disabled"},
        "logLevel": "warn",
        "enableSpotMarkets": venue == "hyperliquid",
        "enableInverseMarkets": venue == "bybit",
    }))
}

pub struct Pool {
    residents: RefCell<HashMap<String, Rc<Resident>>>,
    starting: Rc<Cell<usize>>,
    pub max_resident: usize,
    pub idle_ttl_ms: f64,
}

impl Pool {
    pub fn new(max_resident: usize, idle_ttl_ms: f64) -> Self {
        Self {
            residents: RefCell::new(HashMap::new()),
            starting: Rc::new(Cell::new(0)),
            max_resident,
            idle_ttl_ms,
        }
    }

    pub fn size(&self) -> usize {
        self.residents.borrow().len()
    }

    /// The venue's resident, created (and its markets awaited) on first use.
    /// Concurrent requests for one venue share its single start: the resident
    /// is registered before its markets load, and later holds await it.
    pub async fn hold(&self, venue: &str) -> Result<Held, String> {
        let existing = self.residents.borrow().get(venue).cloned();
        let resident = match existing {
            Some(resident) => resident,
            None => self.create(venue)?,
        };
        resident.in_flight.set(resident.in_flight.get() + 1);
        resident.last_used.set(now_ms());
        let held = Held(resident);
        let mut settled = held.settled.clone();
        let _ = tokio::time::timeout(STARTUP_WAIT, settled.wait_for(|done| *done)).await;
        Ok(held)
    }

    fn create(&self, venue: &str) -> Result<Rc<Resident>, String> {
        if self.starting.get() >= MAX_CONCURRENT_STARTS {
            return Err(format!(
                "{MAX_CONCURRENT_STARTS} exchange engines are already starting"
            ));
        }
        let options = engine_options(venue).map_err(|error| error.to_string())?;
        let shared = Rc::new(Shared::default());
        let (frame_tx, frames) = watch::channel(0_u64);
        *shared.frames.borrow_mut() = Some(frame_tx);
        let (commands, task) = safe_cex_venues::build(
            venue,
            options,
            Some(safe_cex_native::production_entropy()),
            Launch {
                shared: shared.clone(),
            },
        )
        .map_err(|error| error.message)?;
        let (settle, settled) = watch::channel(false);
        self.starting.set(self.starting.get() + 1);
        let starting = self.starting.clone();
        let watcher = shared.clone();
        let mut ready = frames.clone();
        let name = venue.to_owned();
        tokio::task::spawn_local(async move {
            let _ = tokio::time::timeout(STARTUP_WAIT, watcher.startup_settled(&mut ready)).await;
            watcher.startup_over.set(true);
            if !watcher.markets_loaded.get() {
                eprintln!(
                    "[candle-server] markets not loaded, engine still retrying; symbol precheck off until they load exchange={name}"
                );
            }
            starting.set(starting.get() - 1);
            let _ = settle.send(true);
        });
        let now = now_ms();
        let resident = Rc::new(Resident {
            name: venue.to_owned(),
            shared,
            commands,
            task,
            frames,
            next_command: Cell::new(1),
            in_flight: Cell::new(0),
            last_used: Cell::new(now),
            last_markets_load: Cell::new(now),
            settled,
        });
        self.residents
            .borrow_mut()
            .insert(venue.to_owned(), resident.clone());
        self.enforce_cap(&resident);
        Ok(resident)
    }

    fn enforce_cap(&self, exempt: &Rc<Resident>) {
        let mut residents = self.residents.borrow_mut();
        while residents.len() > self.max_resident {
            // Every resident busy: overshoot the cap rather than block or dispose one.
            let Some(victim) = residents
                .values()
                .filter(|resident| !Rc::ptr_eq(resident, exempt) && resident.in_flight.get() == 0)
                .min_by(|a, b| a.last_used.get().total_cmp(&b.last_used.get()))
                .map(|resident| resident.name.clone())
            else {
                return;
            };
            residents.remove(&victim);
        }
    }

    pub fn sweep_idle(&self) {
        let now = now_ms();
        self.residents.borrow_mut().retain(|_, resident| {
            resident.in_flight.get() > 0 || now - resident.last_used.get() < self.idle_ttl_ms
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(level: Level, code: &'static str) -> Notice {
        Notice::Event(safe_cex_engine::LogEvent {
            level,
            code,
            message: "read failed".into(),
            fields: Vec::new(),
        })
    }

    /// Whether a waiter already parked in its select is woken by `notice`.
    async fn wakes_the_wait(notice: Notice) -> bool {
        let shared = Rc::new(Shared::default());
        let (_sender, mut frames) = watch::channel(0_u64);
        let waiter = shared.clone();
        let wait = tokio::task::spawn_local(async move {
            waiter.startup_settled(&mut frames).await;
        });
        tokio::task::yield_now().await;
        assert!(!wait.is_finished(), "the wait must be parked first");
        shared.on_notice(notice);
        tokio::time::timeout(Duration::from_secs(5), wait)
            .await
            .is_ok()
    }

    #[tokio::test]
    async fn a_failed_catalogue_read_wakes_the_parked_startup_wait() {
        tokio::task::LocalSet::new()
            .run_until(async {
                assert!(wakes_the_wait(event(Level::Warn, code::REQUEST_FAILED)).await);
                assert!(wakes_the_wait(event(Level::Warn, code::SNAPSHOT_DISCARDED)).await);
            })
            .await;
    }

    #[test]
    fn an_error_level_read_failure_still_latches_the_error() {
        let shared = Shared::default();
        shared.on_notice(event(Level::Error, code::REQUEST_FAILED));
        assert_eq!(shared.error_seq.get(), 1);
        assert_eq!(shared.last_error.borrow().as_deref(), Some("read failed"));
        assert!(shared.startup_read_failed.get());
    }

    fn failed(kind: safe_cex_engine::ErrorKind, retry_after_ms: Option<f64>) -> Notice {
        let mut error =
            safe_cex_engine::VenueError::new("Bybit klines: Too many visits").kind(kind);
        error.retry_after_ms = retry_after_ms;
        Notice::CommandFailed { command: 7, error }
    }

    #[test]
    fn a_rate_limited_command_holds_the_venue_for_its_retry_after() {
        let shared = Shared::default();
        shared.on_notice(failed(
            safe_cex_engine::ErrorKind::RateLimited,
            Some(15_000.),
        ));
        let now = now_ms();
        let held = shared.rate_limited_for(now).expect("held");
        assert!((14_000. ..=15_000.).contains(&held), "{held}");
        assert_eq!(shared.rate_limited_for(now + 15_001.), None);
        assert_eq!(
            shared.rate_limit_reason.borrow().as_deref(),
            Some("Bybit klines: Too many visits")
        );
    }

    #[test]
    fn a_rate_limit_naming_no_wait_holds_ten_seconds_and_other_failures_hold_nothing() {
        let shared = Shared::default();
        shared.on_notice(failed(safe_cex_engine::ErrorKind::Network, None));
        assert_eq!(shared.rate_limited_for(now_ms()), None);
        shared.on_notice(failed(safe_cex_engine::ErrorKind::RateLimited, None));
        let held = shared.rate_limited_for(now_ms()).expect("held");
        assert!((9_000. ..=10_000.).contains(&held), "{held}");
    }

    #[test]
    fn a_read_failure_after_startup_is_not_a_startup_failure() {
        let shared = Shared::default();
        shared.startup_over.set(true);
        shared.on_notice(event(Level::Warn, code::REQUEST_FAILED));
        assert!(!shared.startup_read_failed.get());
        assert_eq!(shared.error_seq.get(), 0);
    }

    /// Starts the engine and returns what it says to a candle read of `symbol`,
    /// with every request it sends.
    struct Read(&'static str);

    impl safe_cex_venues::Visit for Read {
        type Output = (Vec<String>, Vec<String>);

        fn visit<V: Venue + 'static>(self, mut engine: Engine<V>) -> Self::Output {
            let now = 1_798_000_000_000.;
            engine.start(now);
            engine.handle(
                now,
                safe_cex_engine::Event::Command(Command::FetchCandles {
                    command: 1,
                    symbol: self.0.into(),
                    interval: safe_cex_engine::model::Interval::H1,
                    limit: Some(10),
                    from_ms: None,
                    to_ms: None,
                }),
            );
            let (mut requests, mut refusals) = (Vec::new(), Vec::new());
            for action in safe_cex_engine::test_support::prepared_now(&mut engine) {
                match action {
                    safe_cex_engine::Action::Http(request) => requests.push(format!(
                        "{} {}",
                        request.url,
                        request.body.as_deref().unwrap_or_default()
                    )),
                    safe_cex_engine::Action::Notice(Notice::CommandFailed { error, .. }) => {
                        refusals.push(error.message)
                    }
                    _ => {}
                }
            }
            (requests, refusals)
        }
    }

    fn read(venue: &str, symbol: &'static str) -> (Vec<String>, Vec<String>) {
        safe_cex_venues::build(
            venue,
            engine_options(venue).unwrap(),
            Some(safe_cex_native::production_entropy()),
            Read(symbol),
        )
        .unwrap()
    }

    /// Accounts can add these markets to a perp venue, and their charts ask for them by that venue.
    #[test]
    fn engines_serve_the_markets_an_account_can_switch_on() {
        let (requests, refusals) = read("hyperliquid", "HYPE/USDC");
        assert!(
            requests.iter().any(|r| r.contains("spotMetaAndAssetCtxs")),
            "{requests:?}"
        );
        assert!(refusals.is_empty(), "{refusals:?}");

        let (requests, refusals) = read("bybit", "BTCUSD");
        assert!(
            requests.iter().any(|r| r.contains("category=inverse")),
            "{requests:?}"
        );
        assert!(refusals.is_empty(), "{refusals:?}");
    }

    #[test]
    fn cold_starts_beyond_the_cap_are_refused_before_any_engine_is_built() {
        let pool = Pool::new(8, 600_000.);
        pool.starting.set(MAX_CONCURRENT_STARTS);
        let refused = pool.create("bybit").err().unwrap();
        assert!(refused.contains("already starting"), "{refused}");
        assert_eq!(pool.size(), 0);
    }
}
