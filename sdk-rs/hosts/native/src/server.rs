//! Account-scoped binary frame streams. Account engines are provisioned by the
//! embedding application; clients can neither create accounts nor set credentials.
use crate::{Host, Transport};
use futures_util::{SinkExt, StreamExt};
#[cfg(test)]
use safe_cex_engine::ControlFrame;
use safe_cex_engine::command::HostInput;
use safe_cex_engine::model::Interval;
use safe_cex_engine::ticker_interest::TickerInterest;
use safe_cex_engine::{Command, Event, Level, Notice, SubscriptionTopic, Value, Venue, VenueError};
use serde::Serialize;
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::io;
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::{JoinHandle, JoinSet};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::handshake::server::{ErrorResponse, Request, Response};
use tokio_tungstenite::tungstenite::http::StatusCode;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;

/// How often one notice code of one account reaches stderr while clients are attached.
const MIRROR_EVERY: Duration = Duration::from_secs(60);
const START_FAILED_CODE: &str = "hosted.start_failed";
pub const RESIDENT_ORDER_VIEW_CHANGED: &str = "The order list changed before Auto SL could send.";

/// Notices the journal gets at any level, unthrottled: each subscription repair's outcome,
/// and the per-account subscription counts a box sums against a venue's per-IP cap.
fn always_journaled(code: Option<&str>) -> bool {
    matches!(
        code,
        Some(
            safe_cex_engine::log::code::SUBSCRIPTION_REPAIRED
                | safe_cex_engine::log::code::SUBSCRIPTION_COUNT
        )
    )
}

/// Only these bounded per-account/per-failure events need their fields in Loki.
/// Reuse the browser notice encoder: JSON escapes native messages and field values.
fn bitget_journal_line(
    label: &str,
    level: &str,
    code: Option<&str>,
    message: &str,
    encode: &impl Fn(&str) -> Arc<str>,
) -> Option<String> {
    let code =
        code.filter(|code| matches!(*code, "bitget.account.mode" | "bitget.close.diagnostic"))?;
    Some(format!(
        "safe-cex {level} {code} [{label}]: {}",
        encode(message)
    ))
}

/// `safe-cex warn hosted.start_failed [user account venue]: kind=… venue_code=… signing_mode=… message="…"`:
/// fields an alert can match on. The message is the venue's refusal, cut to 200 characters.
fn start_failure_line(label: &str, signing_mode: Option<&str>, error: &VenueError) -> String {
    let message: String = safe_cex_engine::diagnostic::scrub(&error.message)
        .chars()
        .take(200)
        .collect();
    format!(
        "safe-cex warn {START_FAILED_CODE} [{label}]: kind={} venue_code={} signing_mode={} message={message:?}",
        error.kind.map_or("unknown", |kind| kind.as_str()),
        error.venue_code.as_deref().unwrap_or("none"),
        signing_mode.unwrap_or("unknown"),
    )
}

/// Limits apply independently to every account except `max_connections`.
#[derive(Clone, Debug)]
pub struct ServerConfig {
    pub flush_every: Duration,
    pub client_queue_capacity: usize,
    pub max_clients_per_account: usize,
    pub max_connections: usize,
    pub max_subscriptions_per_client: usize,
    pub max_subscriptions_per_account: usize,
    pub max_pending_per_client: usize,
    pub max_pending_per_account: usize,
    pub max_message_bytes: usize,
    pub max_frame_bytes: usize,
    pub io_timeout: Duration,
    /// Names the account in log lines this actor writes (a user tag, account and
    /// venue, never credentials); None for listener and test accounts.
    pub log_label: Option<String>,
    /// Captured verified subject, used only by the host's diagnostic sink.
    pub report_user: Option<crate::report::ReportUser>,
    /// Who signs this account (`hosted_cosign`, or `public` with no key), named on
    /// its start-failure line; None outside the Hosted server.
    pub signing_mode: Option<&'static str>,
    /// Where this account reads its exchange's public data. Its engine must be built for it
    /// (`PublicFeedPolicy::Shared`).
    pub shared_feed: Option<Arc<crate::shared_feed::Board>>,
    /// The account keeps its own public connection, asks the board for the same and only compares.
    /// Its engine is then built as without a board.
    pub shared_feed_shadow: bool,
    /// Where this engine brings its public data for others: it is that board's source.
    pub feeds: Option<Arc<crate::shared_feed::Board>>,
    /// Optional deployment-owned observation of actual upstream socket topics.
    pub interest_observer: Option<safe_cex_engine::socket_lifecycle::InterestObserver>,
    /// In-process facts from trusted local setup, never deserialized from account JSON.
    #[cfg(feature = "venues")]
    pub trusted_signer_state: Option<safe_cex_venues::TrustedSignerState>,
    /// Original identity facts bound to the exact trusted provider and venue.
    #[cfg(feature = "venues")]
    pub trusted_signer_identities: Option<crate::TrustedSignerIdentities>,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            flush_every: Duration::from_millis(60),
            client_queue_capacity: 32,
            max_clients_per_account: 128,
            max_connections: 256,
            max_subscriptions_per_client: 256,
            max_subscriptions_per_account: 4096,
            max_pending_per_client: 128,
            max_pending_per_account: 4096,
            max_message_bytes: 64 * 1024,
            max_frame_bytes: 16 * 1024 * 1024,
            io_timeout: Duration::from_secs(5),
            log_label: None,
            report_user: None,
            signing_mode: None,
            shared_feed: None,
            shared_feed_shadow: false,
            feeds: None,
            interest_observer: None,
            #[cfg(feature = "venues")]
            trusted_signer_state: None,
            #[cfg(feature = "venues")]
            trusted_signer_identities: None,
        }
    }
}

impl ServerConfig {
    fn validate_for<V: Venue>(&self) -> io::Result<()> {
        self.validate()?;
        if V::max_account_subscriptions()
            .is_some_and(|capacity| self.max_subscriptions_per_account > capacity)
        {
            return Err(invalid("account subscription limit exceeds venue capacity"));
        }
        Ok(())
    }

    fn validate(&self) -> io::Result<()> {
        if self.flush_every.is_zero()
            || self.io_timeout.is_zero()
            || self.client_queue_capacity == 0
            || self.max_clients_per_account == 0
            || self.max_connections == 0
            || self.max_subscriptions_per_client == 0
            || self.max_subscriptions_per_account == 0
            || self.max_pending_per_client == 0
            || self.max_pending_per_account == 0
            || self.max_message_bytes == 0
            || self.max_frame_bytes == 0
        {
            return Err(invalid("server limits must be nonzero"));
        }
        Ok(())
    }
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

/// A registry construction refusal keeps its classification: an unsupported
/// (e.g. retired, still-saved) venue is `Unsupported`, and the `VenueError`
/// itself rides as the source, so its kind and outcome survive this boundary.
#[cfg(feature = "venues")]
fn construction_refusal(error: safe_cex_engine::VenueError) -> io::Error {
    let kind = match error.kind {
        Some(safe_cex_engine::ErrorKind::Unsupported) => io::ErrorKind::Unsupported,
        _ => io::ErrorKind::InvalidInput,
    };
    io::Error::new(kind, error)
}

#[derive(Clone)]
struct AccountAccess {
    token: Arc<str>,
    commands: mpsc::Sender<Control>,
}

#[cfg(feature = "address-nonce")]
type AccountResult = io::Result<()>;
#[cfg(not(feature = "address-nonce"))]
type AccountResult = ();

/// Call `add_account` and `serve` inside a tokio `LocalSet`. Each engine remains
/// single-threaded, including venues whose pending jobs are not `Send`.
pub struct FrameServer {
    config: ServerConfig,
    accounts: HashMap<String, AccountAccess>,
    tasks: Vec<JoinHandle<AccountResult>>,
    shutdown: watch::Sender<bool>,
}

impl FrameServer {
    pub fn new(config: ServerConfig) -> io::Result<Self> {
        config.validate()?;
        Ok(Self {
            config,
            accounts: HashMap::new(),
            tasks: Vec::new(),
            shutdown: watch::channel(false).0,
        })
    }

    /// Registers an account on `venue`, constructed from the same options JSON
    /// the wasm host accepts; construction rules reject before any I/O.
    #[cfg(feature = "venues")]
    pub fn add_venue<T: Transport + 'static>(
        &mut self,
        id: &str,
        token: &str,
        venue: &str,
        options_json: &str,
        transport: T,
    ) -> io::Result<()> {
        self.register_venue(id, token, venue, options_json, transport, None)
    }

    /// Trusted account setup with opaque credential refs in options. The provider
    /// is deployment-owned and never accepted from the client command wire.
    #[cfg(feature = "venues")]
    pub fn add_venue_with_signer<T: Transport + 'static>(
        &mut self,
        id: &str,
        token: &str,
        venue: &str,
        options_json: &str,
        transport: T,
        signer: safe_cex_engine::signing::Provider,
    ) -> io::Result<()> {
        self.register_venue(id, token, venue, options_json, transport, Some(signer))
    }

    #[cfg(feature = "venues")]
    fn register_venue<T: Transport + 'static>(
        &mut self,
        id: &str,
        token: &str,
        venue: &str,
        options_json: &str,
        transport: T,
        signer: Option<safe_cex_engine::signing::Provider>,
    ) -> io::Result<()> {
        struct Register<'a, T> {
            inputs: safe_cex_store_frames::Inputs,
            server: &'a mut FrameServer,
            id: &'a str,
            token: &'a str,
            transport: T,
        }
        impl<T: Transport + 'static> safe_cex_venues::Visit for Register<'_, T> {
            type Output = io::Result<()>;
            fn visit<V: Venue + 'static>(self, engine: safe_cex_engine::Engine<V>) -> Self::Output {
                self.server.add_account_with_inputs(
                    self.id,
                    self.token,
                    Host::new(engine, self.transport),
                    self.inputs,
                )
            }
        }
        let options: safe_cex_venues::EngineOptions = serde_json::from_str(options_json)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?;
        let inputs = safe_cex_store_frames::Inputs::new(
            "",
            venue,
            options
                .tuning
                .as_ref()
                .is_some_and(|t| t.calculate_upnl_from_realtime_last_price),
        );
        let register = Register {
            inputs,
            server: self,
            id,
            token,
            transport,
        };
        let result = if let Some(signer) = signer {
            safe_cex_venues::build_with_signer_in_context(
                safe_cex_venues::ConstructionContext::Hosted,
                venue,
                options,
                Some(crate::production_entropy()),
                Some(signer),
                register,
            )
        } else {
            safe_cex_venues::build_in_context(
                safe_cex_venues::ConstructionContext::Hosted,
                venue,
                options,
                Some(crate::production_entropy()),
                register,
            )
        };
        result.map_err(construction_refusal)?
    }

    /// Tokens grant full access to one preconfigured account. They must be
    /// distinct, nonempty opaque strings without whitespace. Never put them in URLs.
    /// Engines must not have received commands; startup and Store seeding are allowed.
    pub fn add_account<V: Venue + 'static, T: Transport + 'static>(
        &mut self,
        id: &str,
        token: &str,
        host: Host<V, T>,
    ) -> io::Result<()> {
        self.add_account_with_inputs(id, token, host, safe_cex_store_frames::Inputs::default())
    }

    fn add_account_with_inputs<V: Venue + 'static, T: Transport + 'static>(
        &mut self,
        id: &str,
        token: &str,
        host: Host<V, T>,
        inputs: safe_cex_store_frames::Inputs,
    ) -> io::Result<()> {
        self.config.validate_for::<V>()?;
        if host.engine.has_received_commands() {
            return Err(invalid(
                "account engine must not receive commands before server registration",
            ));
        }
        if id.is_empty()
            || id.len() > 128
            || !id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
            || self.accounts.contains_key(id)
        {
            return Err(invalid("invalid or duplicate account ID"));
        }
        if token.is_empty()
            || !token.bytes().all(protocol_token)
            || self
                .accounts
                .values()
                .any(|account| account.token.as_ref() == token)
        {
            return Err(invalid("invalid or duplicate account token"));
        }
        let (commands, inbox) = mpsc::channel(256);
        let actor = Account::new(host, self.config.clone());
        *actor.store_inputs.lock().unwrap() = inputs;
        self.tasks.push(tokio::task::spawn_local(
            actor.run(inbox, self.shutdown.subscribe()),
        ));
        self.accounts.insert(
            id.to_owned(),
            AccountAccess {
                token: token.into(),
                commands,
            },
        );
        Ok(())
    }

    /// Stop accepting, close clients, then join all account actors. TLS and
    /// application session authorization belong to the embedding deployment.
    pub async fn serve(
        mut self,
        listener: TcpListener,
        shutdown: impl Future<Output = ()>,
    ) -> io::Result<()> {
        let accounts = Arc::new(self.accounts.clone());
        let mut connections = JoinSet::new();
        let mut next_client = 0u64;
        tokio::pin!(shutdown);
        let result = loop {
            tokio::select! {
                biased;
                _ = &mut shutdown => break Ok(()),
                Some(_) = connections.join_next(), if !connections.is_empty() => {},
                incoming = listener.accept() => match incoming {
                    Ok((stream, _)) => {
                        if connections.len() >= self.config.max_connections { drop(stream); continue; }
                        let Some(client) = next_client.checked_add(1) else { break Err(io::Error::other("client IDs exhausted")); };
                        next_client = client;
                        connections.spawn_local(connection(stream, client, accounts.clone(), self.config.clone(), self.shutdown.subscribe()));
                    }
                    Err(error) => break Err(error),
                }
            }
        };
        self.shutdown.send_replace(true);
        while connections.join_next().await.is_some() {}
        #[cfg(feature = "address-nonce")]
        let mut result = result;
        for task in self.tasks.drain(..) {
            #[cfg(not(feature = "address-nonce"))]
            let _ = task.await;
            #[cfg(feature = "address-nonce")]
            match task.await {
                Ok(Ok(())) => {}
                Ok(Err(error)) if result.is_ok() => result = Err(error),
                Err(_) if result.is_ok() => {
                    result = Err(io::Error::other("Account task failed during shutdown"));
                }
                _ => {}
            }
        }
        result
    }
}

impl Drop for FrameServer {
    fn drop(&mut self) {
        self.shutdown.send_replace(true);
        // Dropping a serving future must not leave network/engine tasks alive.
        for task in &self.tasks {
            task.abort();
        }
    }
}

/// The venue's `order_minimum`, borrowed from the account's engine for one read.
pub type OrderMinimumOf<'a> = dyn Fn(
        &safe_cex_engine::model::Market,
        safe_cex_engine::model::OrderType,
    ) -> safe_cex_engine::order_minimum::OrderMinimum
    + 'a;

/// A one-off read of the engine Store, lent the venue's `order_minimum`.
type StoreRead = Box<dyn for<'a> FnOnce(&safe_cex_engine::Store, &'a OrderMinimumOf<'a>) + Send>;

/// Each coin (`""`: the account) with an unconfirmed order, and its orders' side where known.
/// What an account's writes leave open ([`AccountHandle::open_writes`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct OpenWrites {
    /// One has not been answered yet.
    pub in_flight: bool,
    /// One ended with an unknown outcome, and no later read of the account's orders settled it.
    pub unknown: bool,
    /// The separate stop of a filled part may still have to be changed or taken back, also once its
    /// entry has ended (`Engine::watches_filled_parts`).
    pub filled_part: bool,
}

/// How long after a write ended unknown a read of the orders must have been asked for to prove what
/// it did: a venue may still take an order it answered late.
const UNKNOWN_SETTLES_AFTER_MS: f64 = 60_000.0;

pub type UnconfirmedCoins = Vec<(String, Option<safe_cex_engine::model::OrderSide>)>;

/// One account actor reached in-process, for hosts that own their client wire.
/// Spawn it inside a tokio `LocalSet`; the handle is `Send` and may cross threads.
#[derive(Clone)]
pub struct AccountHandle {
    commands: mpsc::Sender<Control>,
    stop: Arc<watch::Sender<bool>>,
    disposal: Arc<OnceLock<DisposalCause>>,
    config: ServerConfig,
    capabilities: safe_cex_engine::Capabilities,
    reports_unreadable_orders: bool,
    /// `Venue::fences_command_writes`: only then does `command_with_authority` take an authority.
    fences_command_writes: bool,
    takes_authority: bool,
    /// `Venue::added_fee_rate`.
    added_fee_rate: f64,
    events: crate::Events,
    sockets: Arc<std::sync::Mutex<crate::SocketHealth>>,
    price_sockets: Arc<std::sync::Mutex<crate::price_sockets::PriceSockets>>,
    store_inputs: Arc<std::sync::Mutex<safe_cex_store_frames::Inputs>>,
    placements: crate::own_placements::Placements,
    managed_orders: ManagedOrders,
}

/// Orders this account's algos watch themselves, written by the algo host before it sends.
type ManagedOrders = Arc<std::sync::Mutex<safe_cex_engine::exchange_cancel::ManagedOrders>>;

/// The first disposal request or unrequested actor termination owns this cause.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DisposalCause {
    Stopped,
    Moving,
    ResumeExpired,
    Removed,
    Replaced,
    Crashed,
}

/// One book's levels, best first, as `(symbol, bids, asks)`.
pub type BookLevels = (String, Vec<(f64, f64)>, Vec<(f64, f64)>);

/// A joined client's stream: a full snapshot frame first, then ordered flush
/// frames and JSON notices exactly as the frame-server wire sends them.
pub struct ClientLink {
    pub outgoing: mpsc::Receiver<Outgoing>,
    /// Becomes true when the account drops this client (slow peer, oversized frame, dispose).
    pub canceled: watch::Receiver<bool>,
}

/// Starts an account actor without a frame-server listener. The task ends after
/// `dispose` or when every handle is dropped; await it to observe teardown.
pub fn spawn_account<V: Venue + 'static, T: Transport + 'static>(
    host: Host<V, T>,
    config: ServerConfig,
) -> io::Result<(AccountHandle, JoinHandle<io::Result<()>>)> {
    spawn_account_with_inputs(host, config, safe_cex_store_frames::Inputs::default())
}

fn spawn_account_with_inputs<V: Venue + 'static, T: Transport + 'static>(
    mut host: Host<V, T>,
    config: ServerConfig,
    inputs: safe_cex_store_frames::Inputs,
) -> io::Result<(AccountHandle, JoinHandle<io::Result<()>>)> {
    config.validate_for::<V>()?;
    if host.engine.has_received_commands() {
        return Err(invalid(
            "account engine must not receive commands before server registration",
        ));
    }
    if let Some(observer) = &config.interest_observer {
        host.engine.set_interest_observer(observer.clone());
        if !V::managed_sockets() {
            host.legacy_interest_observer = Some(observer.clone());
        }
    }
    let capabilities = crate::app_record::app_capabilities(host.engine.capabilities());
    let reports_unreadable_orders = host.engine.reports_unreadable_orders();
    let added_fee_rate = host.engine.added_fee_rate();
    let events = host.event_sender();
    let sockets = host.socket_health.cell();
    let price_sockets = host.socket_health.prices();
    let (commands, inbox) = mpsc::channel(256);
    let (stop, stopped) = watch::channel(false);
    let actor = Account::new(host, config.clone());
    *actor.store_inputs.lock().unwrap() = inputs;
    let disposal = actor.disposal.clone();
    let store_inputs = actor.store_inputs.clone();
    let placements = actor.placements.clone();
    let managed_orders = actor.managed_orders.clone();
    let task = tokio::task::spawn_local(async move {
        #[cfg(not(feature = "address-nonce"))]
        {
            actor.run(inbox, stopped).await;
            Ok(())
        }
        #[cfg(feature = "address-nonce")]
        actor.run(inbox, stopped).await
    });
    let handle = AccountHandle {
        commands,
        stop: Arc::new(stop),
        disposal,
        config,
        capabilities,
        reports_unreadable_orders,
        fences_command_writes: V::fences_command_writes(),
        takes_authority: V::fences_command_writes() || V::names_command_writes(),
        added_fee_rate,
        events,
        sockets,
        price_sockets,
        store_inputs,
        placements,
        managed_orders,
    };
    Ok((handle, task))
}

/// `spawn_account` for a venue named as in `FrameServer::add_venue`, with an
/// optional deployment-owned signer.
#[cfg(feature = "venues")]
pub fn spawn_venue_account<T: Transport + 'static>(
    venue: &str,
    options_json: &str,
    transport: T,
    signer: Option<safe_cex_engine::signing::Provider>,
    config: ServerConfig,
) -> io::Result<(AccountHandle, JoinHandle<io::Result<()>>)> {
    struct Spawn<T> {
        inputs: safe_cex_store_frames::Inputs,
        transport: T,
        config: ServerConfig,
    }
    impl<T: Transport + 'static> safe_cex_venues::Visit for Spawn<T> {
        type Output = io::Result<(AccountHandle, JoinHandle<io::Result<()>>)>;
        fn visit<V: Venue + 'static>(self, engine: safe_cex_engine::Engine<V>) -> Self::Output {
            spawn_account_with_inputs(Host::new(engine, self.transport), self.config, self.inputs)
        }
    }
    let mut options: safe_cex_venues::EngineOptions = serde_json::from_str(options_json)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?;
    if let Some(identities) = &config.trusted_signer_identities {
        identities.apply(venue, signer.as_ref(), &mut options)?;
    }
    if let Some(state) = &config.trusted_signer_state {
        state
            .apply(venue, &mut options)
            .map_err(construction_refusal)?;
    }
    let inputs = safe_cex_store_frames::Inputs::new(
        "",
        venue,
        options
            .tuning
            .as_ref()
            .is_some_and(|t| t.calculate_upnl_from_realtime_last_price),
    );
    let spawn = Spawn {
        inputs,
        transport,
        config,
    };
    let entropy = Some(crate::production_entropy());
    let result = match signer {
        Some(signer) => safe_cex_venues::build_with_signer_in_context(
            safe_cex_venues::ConstructionContext::Hosted,
            venue,
            options,
            entropy,
            Some(signer),
            spawn,
        ),
        None => safe_cex_venues::build_in_context(
            safe_cex_venues::ConstructionContext::Hosted,
            venue,
            options,
            entropy,
            spawn,
        ),
    };
    let (handle, task) = result.map_err(construction_refusal)??;
    // AGT-196: Coinbase completes a repeated client id with the existing
    // order's id, which may be another login's, so caller ids prove nothing.
    if matches!(venue, "coinbase" | "coinbasespot") {
        crate::own_placements::lock(&handle.placements).set_idempotent_client_ids();
    }
    Ok((handle, task))
}

/// Why `AccountHandle::input` refused a client message; `notice` is the
/// frame-server error notice to send back.
#[derive(Debug)]
pub struct InputRefused {
    pub notice: Arc<str>,
}

/// Poison-safe: it only decides whether a notice is shown.
fn managed(
    orders: &ManagedOrders,
) -> std::sync::MutexGuard<'_, safe_cex_engine::exchange_cancel::ManagedOrders> {
    orders
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

impl AccountHandle {
    /// The order identities this account's own clients placed (AGT-196).
    pub fn placements(&self) -> crate::own_placements::Placements {
        self.placements.clone()
    }

    /// `command`, about to be sent as `client`, places or amends orders its algo watches itself:
    /// the user is not told when the exchange cancels one.
    pub fn manage_orders(&self, client: u64, command: &Command) {
        managed(&self.managed_orders).manage(client, command);
    }

    /// Configure account labels for the native UI sections before clients join.
    pub fn configure_store_frames(&self, account: &str, venue: &str) {
        self.store_inputs.lock().unwrap().configure(account, venue);
    }
    pub fn store_algos<T: Serialize + ?Sized>(
        &self,
        chasers: &[safe_cex_store_frames::ActiveChaser],
        twaps: &T,
    ) {
        self.store_inputs.lock().unwrap().algos(chasers, twaps);
    }
    pub fn store_grids(&self, grids: Vec<serde_json::Value>) {
        self.store_inputs.lock().unwrap().grids(grids);
    }
    /// Publish pending native UI changes before retiring this account actor.
    pub async fn flush_store_frames(&self) {
        let (reply, done) = oneshot::channel();
        if self.commands.send(Control::FlushStore(reply)).await.is_ok() {
            let _ = done.await;
        }
    }
    pub fn store_balance_info(&self, info: &serde_json::Value) {
        self.store_inputs.lock().unwrap().balance_info(info);
    }

    /// The venue's engine capabilities as apps are told them, fixed at construction.
    pub fn capabilities(&self) -> &safe_cex_engine::Capabilities {
        &self.capabilities
    }

    /// Whether this venue fences every command write, so a send authority is taken, not refused.
    pub fn fences_command_writes(&self) -> bool {
        self.fences_command_writes
    }

    /// Whether a command may carry a send authority here: the engine keeps it, or this host asks it as
    /// each write leaves (TEAL-1617).
    pub fn takes_authority(&self) -> bool {
        self.takes_authority
    }

    /// The fee our orders add to the market's maker and taker rates, as a fraction of notional.
    pub fn added_fee_rate(&self) -> f64 {
        self.added_fee_rate
    }

    /// Per-channel socket state the host has observed, for `store.socketHealth`.
    pub fn socket_health(&self) -> crate::SocketHealth {
        *self
            .sockets
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }

    /// What the connections that bring this account's prices say about the ones it holds.
    pub fn price_state(&self) -> safe_cex_engine::price_state::PriceState {
        self.price_sockets
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .state()
    }

    /// `client` must be unique among this account's live clients.
    pub async fn join(&self, client: u64, account_auth: bool) -> Result<ClientLink, &'static str> {
        let capacity = self.config.client_queue_capacity;
        self.join_as(client, account_auth, capacity, Hearing::WhenSent)
            .await
    }

    /// `join` for a host that says itself what its client received (`notice_heard`).
    pub async fn join_proving(&self, client: u64) -> Result<ClientLink, &'static str> {
        let capacity = self.config.client_queue_capacity;
        self.join_as(client, true, capacity, Hearing::WhenProved)
            .await
    }

    /// A client of `join_proving` provably received the standing notice of `order`: it is not
    /// replayed to clients that join from here on. False when the account could not take it now.
    pub fn notice_heard(&self, order: &str) -> bool {
        self.commands
            .try_send(Control::NoticeHeard(order.to_owned()))
            .is_ok()
    }

    /// `join` with its own outbound queue depth, for trusted in-process clients
    /// (algos) that must not be dropped as slow peers under a burst.
    pub async fn join_with_capacity(
        &self,
        client: u64,
        account_auth: bool,
        capacity: usize,
    ) -> Result<ClientLink, &'static str> {
        self.join_as(client, account_auth, capacity, Hearing::Never)
            .await
    }

    async fn join_as(
        &self,
        client: u64,
        account_auth: bool,
        capacity: usize,
        hearing: Hearing,
    ) -> Result<ClientLink, &'static str> {
        let (outgoing, frames) = mpsc::channel(capacity.max(1));
        let (cancel, canceled) = watch::channel(false);
        let (ready, joined) = oneshot::channel();
        let join = Control::Join {
            client,
            outgoing,
            cancel,
            account_auth,
            hearing,
            ready,
        };
        self.commands
            .send(join)
            .await
            .map_err(|_| "account stopped")?;
        joined.await.map_err(|_| "account stopped")??;
        Ok(ClientLink {
            outgoing: frames,
            canceled,
        })
    }

    /// Decodes one JSON command exactly as the frame-server wire does.
    /// `Err` carries the notice to return; `Ok(false)` means the account's
    /// queue is full or it stopped, which the frame server treats as a disconnect.
    pub fn input(&self, client: u64, text: &str) -> Result<bool, InputRefused> {
        let control = match safe_cex_engine::command::decode_host_input(text) {
            Ok(HostInput::PublicFeedUpdate(_)) => {
                return Err(InputRefused {
                    notice: encode_notice(ServerNotice::Error {
                        command: None,
                        error: "public feed updates require a trusted host provider",
                    }),
                });
            }
            Ok(HostInput::Command { command, .. }) => Control::Command {
                client,
                command,
                authority: None,
                fence: None,
            },
            Ok(HostInput::PollScaleChanged { scale, ceiling_ms }) => Control::PollScaleChanged {
                client,
                scale,
                ceiling_ms,
            },
            Ok(HostInput::NetworkRestored) => Control::NetworkRestored,
            Err(_) => {
                return Err(InputRefused {
                    notice: encode_notice(ServerNotice::Error {
                        command: None,
                        error: "invalid command",
                    }),
                });
            }
        };
        Ok(self.commands.try_send(control).is_ok())
    }

    /// Runs `read` against the engine store on the account's thread, between turns.
    pub async fn read<R: Send + 'static>(
        &self,
        read: impl FnOnce(&safe_cex_engine::Store) -> R + Send + 'static,
    ) -> Option<R> {
        self.read_with_minimum(move |store, _| read(store)).await
    }

    /// [`Self::read`], also given the venue's `order_minimum` for the Store's markets.
    pub async fn read_with_minimum<R: Send + 'static>(
        &self,
        read: impl for<'a> FnOnce(&safe_cex_engine::Store, &'a OrderMinimumOf<'a>) -> R + Send + 'static,
    ) -> Option<R> {
        let (reply, result) = oneshot::channel();
        let read = Box::new(
            move |store: &safe_cex_engine::Store, minimum: &OrderMinimumOf<'_>| {
                let _ = reply.send(read(store, minimum));
            },
        );
        self.commands.send(Control::Read(read)).await.ok()?;
        result.await.ok()
    }

    /// The account's whole current state as one SCXF snapshot frame, for a
    /// consumer that decodes rows with the same applier as the stream.
    pub async fn snapshot_frame(&self) -> Option<Vec<u8>> {
        let (reply, result) = oneshot::channel();
        self.commands.send(Control::Snapshot(reply)).await.ok()?;
        result.await.ok()
    }

    /// `Engine::unconfirmed_orders`, after every command already queued; `None` when the engine
    /// cannot tell or the account is closed. It waits in the queue of the account's commands, so a caller
    /// must bound how many it has in flight.
    pub async fn unconfirmed_orders(&self) -> Option<UnconfirmedCoins> {
        let (reply, result) = oneshot::channel();
        self.commands.send(Control::Unconfirmed(reply)).await.ok()?;
        result.await.ok()?
    }

    /// Whether a write of this account is out, or ended without proof of what it did. `None` when
    /// the account is closed.
    pub async fn open_writes(&self) -> Option<OpenWrites> {
        let (reply, result) = oneshot::channel();
        self.commands.send(Control::OpenWrites(reply)).await.ok()?;
        result.await.ok()
    }

    /// A typed engine command from an in-process client (algos). `false` when
    /// the account's queue is full or it stopped: the command was not sent.
    pub fn command(&self, client: u64, command: Command) -> bool {
        self.command_guarded(client, command, None, None)
    }

    /// `command` carrying a send authority (TEAL-872). It is refused `notSent` if the authority
    /// is already false when the account takes it, or when its venue cannot fence its writes.
    /// Once a revocation succeeds, none of its requests is claimed or still signing (each sign
    /// task keeps its attempt's guards until its future drops); one claimed before may still
    /// reach the wire (`Engine::set_command_authority`).
    pub fn command_with_authority(
        &self,
        client: u64,
        command: Command,
        authority: safe_cex_engine::CommandAuthority,
    ) -> bool {
        self.command_guarded(client, command, Some(authority), None)
    }

    /// `command` with whichever guards it has. Unlike an authority, the fence (a caller's
    /// deadline) works on every venue.
    pub fn command_guarded(
        &self,
        client: u64,
        command: Command,
        authority: Option<safe_cex_engine::CommandAuthority>,
        fence: Option<CommandFence>,
    ) -> bool {
        self.commands
            .try_send(Control::Command {
                client,
                command,
                authority,
                fence,
            })
            .is_ok()
    }

    /// Sends a resident write only if its orders still match the native account, under its send
    /// authority (TEAL-872) and fence (TEAL-930) when it carries them.
    pub fn command_from_order_view(
        &self,
        client: u64,
        command: Command,
        view: OrderView,
        authority: Option<safe_cex_engine::CommandAuthority>,
        fence: Option<CommandFence>,
    ) -> bool {
        self.commands
            .try_send(Control::ResidentCommand {
                client,
                command,
                view,
                authority,
                fence,
            })
            .is_ok()
    }

    /// Whether the venue tells every order that keeps its list stale (TEAL-935): only then does
    /// a resident wait for a current order view.
    pub fn reports_unreadable_orders(&self) -> bool {
        self.reports_unreadable_orders
    }

    /// Confirms what the resident's order view could establish at the time of this read.
    pub async fn confirms_order_view(&self, view: OrderView) -> bool {
        self.read(move |store| has_order_view(store, view)).await == Some(true)
    }

    /// The current levels of `symbols`' books; unknown symbols are omitted.
    pub async fn books(&self, symbols: Vec<String>) -> Option<Vec<BookLevels>> {
        let (reply, result) = oneshot::channel();
        self.commands
            .send(Control::Books(symbols, reply))
            .await
            .ok()?;
        result.await.ok()
    }

    /// Delivers host-owned public data to an account built with
    /// `PublicFeedPolicy::Shared` (trusted provider ingress, never client input).
    pub fn public_feed(&self, update: safe_cex_engine::PublicFeedUpdate) -> bool {
        self.events
            .send(crate::HostEvent::PublicFeedUpdate(update))
            .is_ok()
    }

    pub fn leave(&self, client: u64) {
        let _ = self.commands.try_send(Control::Leave(client));
    }

    /// Bind the first disposal before host-owned algo cleanup; this does not stop I/O.
    /// Actor termination or an earlier disposal cannot be relabeled by a later request.
    pub fn begin_disposal(&self, cause: DisposalCause) {
        self.disposal.get_or_init(|| {
            if self.commands.is_closed() {
                DisposalCause::Crashed
            } else if *self.stop.borrow() {
                DisposalCause::Stopped
            } else {
                cause
            }
        });
    }

    pub fn disposal_cause(&self) -> Option<DisposalCause> {
        self.disposal.get().copied()
    }

    /// Stops the actor: clients are canceled, venue sockets close, timers end.
    pub fn dispose(&self) {
        self.begin_disposal(DisposalCause::Stopped);
        self.stop.send_replace(true);
    }
}

/// What an account sends a client: SCXF frames, or JSON notices (`type: done | error | event | ...`).
#[derive(Clone, Debug)]
pub enum Outgoing {
    Frame(Arc<[u8]>),
    Text(Arc<str>),
}
impl Outgoing {
    fn message(self) -> Message {
        match self {
            Self::Frame(bytes) => Message::binary(bytes.to_vec()),
            Self::Text(text) => Message::text(text.to_string()),
        }
    }
}

pub type CommandFence = Arc<dyn Fn() -> Result<(), &'static str> + Send + Sync>;

/// The order rows a projection read, and the freshness generation they were current under. A list
/// stale for some symbols only is a view too: the generation moves whenever another goes stale.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct OrderView {
    revision: u64,
    freshness: u64,
}

impl OrderView {
    pub fn of(store: &safe_cex_engine::Store) -> Self {
        OrderView {
            revision: store.orders_revision(),
            freshness: store.orders_freshness(),
        }
    }
}

fn has_order_view(store: &safe_cex_engine::Store, view: OrderView) -> bool {
    let loaded = store.loaded();
    loaded.orders && !store.orders_stale_everywhere() && OrderView::of(store) == view
}

/// When a client counts as having heard a standing notice (`Engine::standing_notices`).
#[derive(Clone, Copy, PartialEq, Eq)]
enum Hearing {
    /// As soon as it is queued to the client.
    WhenSent,
    /// Once the client's host says so (`AccountHandle::notice_heard`).
    WhenProved,
    /// Never: a client in this process, with nobody behind it.
    Never,
}

/// The order a standing notice names.
fn noticed_order(event: &safe_cex_engine::LogEvent) -> Option<&str> {
    let (_, id) = event.fields.iter().find(|(name, _)| *name == "orderId")?;
    id.as_str()
}

/// How long nobody must have listened before unneeded prices stop: a page that reloads or
/// reconnects costs hundreds of subscriptions otherwise.
const NARROW_PRICES_AFTER: Duration = Duration::from_secs(120);

/// How long a coin whose price an algo asked for stays among the needed ones.
const LOOKED_AT_FOR: Duration = Duration::from_secs(5 * 60);

/// The account's side of the board it shares with its exchange's other accounts.
struct SharedFeed {
    reader: crate::shared_feed::Reader,
    /// The account's markets when it last read everything.
    catalogue: Option<safe_cex_engine::store::ReadMark>,
    looked_at: HashMap<String, tokio::time::Instant>,
    /// What its clients named with `SetTickerSymbols`.
    named: Vec<String>,
    shadow: Option<crate::shared_feed::Shadow>,
}

struct Feeds {
    publisher: crate::shared_feed::Publisher,
    told: Option<safe_cex_engine::store::ReadMark>,
}

async fn feed_changed(shared: &mut Option<SharedFeed>) {
    match shared {
        Some(shared) if shared.shadow.is_none() => shared.reader.changed().await,
        _ => std::future::pending().await,
    }
}
/// How often the page sections are brought up to date while no page hears them: the unrealized PnL
/// windows a later page shows take one sample a second.
const UNHEARD_SECTIONS_EVERY: Duration = Duration::from_secs(1);

enum Control {
    /// Some client provably received the standing notice of this order.
    NoticeHeard(String),
    FlushStore(oneshot::Sender<()>),
    Join {
        client: u64,
        outgoing: mpsc::Sender<Outgoing>,
        cancel: watch::Sender<bool>,
        account_auth: bool,
        hearing: Hearing,
        ready: oneshot::Sender<Result<(), &'static str>>,
    },
    Command {
        client: u64,
        command: Command,
        /// TEAL-872: the host's send authority for this command, if any.
        authority: Option<safe_cex_engine::CommandAuthority>,
        fence: Option<CommandFence>,
    },
    ResidentCommand {
        client: u64,
        command: Command,
        view: OrderView,
        authority: Option<safe_cex_engine::CommandAuthority>,
        fence: Option<CommandFence>,
    },
    NetworkRestored,
    PollScaleChanged {
        client: u64,
        scale: f64,
        ceiling_ms: Option<f64>,
    },
    Leave(u64),
    Read(StoreRead),
    Snapshot(oneshot::Sender<Vec<u8>>),
    Unconfirmed(oneshot::Sender<Option<UnconfirmedCoins>>),
    OpenWrites(oneshot::Sender<OpenWrites>),
    Books(Vec<String>, oneshot::Sender<Vec<BookLevels>>),
}

/// AGT-196: the whole command was proven not to have placed anything: the
/// engine's `notSent`, or `rejected` with no accepted leg, element or
/// protective side effect (the rule `order_frames::settle_intent` applies).
fn definitively_refused(error: &VenueError) -> bool {
    use safe_cex_engine::error::Outcome;
    use safe_cex_engine::write_plan::ElementResult;
    matches!(error.outcome, Some(Outcome::NotSent | Outcome::Rejected))
        && error.partial.is_none()
        && error.protection.is_none()
        && error.elements.as_ref().is_none_or(|elements| {
            elements
                .iter()
                .all(|element| matches!(element.result, ElementResult::NotSent { .. }))
        })
}

/// Subprotocol a client offers beside `safe-cex-frame.v1` to receive
/// `accountAuth` notices; the negotiated protocol stays v1.
pub const ACCOUNT_AUTH_PROTOCOL: &str = "safe-cex-frame.account-auth";

struct Peer {
    outgoing: mpsc::Sender<Outgoing>,
    cancel: watch::Sender<bool>,
    books: HashSet<String>,
    candles: HashSet<(String, Interval)>,
    tickers: Option<HashSet<String>>,
    /// Offered ACCOUNT_AUTH_PROTOCOL: older v1 clients reject unknown notices.
    account_auth: bool,
}
struct Pending {
    /// It can place, change or cancel an order.
    writes: bool,
    join_command: crate::own_placements::JoinCommand,
    client: Option<u64>,
    original: u32,
    /// A placement, or an amend of an order this account placed: the symbols
    /// its completion ids are recorded under as this account's own orders.
    own: Option<Vec<String>>,
    /// Identities its receipts newly recorded, forgotten if it is refused.
    recorded: Vec<crate::own_placements::Key>,
    /// A placement's legs, by index: their symbols and caller-chosen client ids.
    legs: Vec<crate::own_placements::Leg>,
    /// Every (symbol, client id) its receipts named, to match a batch's
    /// proven legs by identity.
    sent: Vec<crate::own_placements::Key>,
    /// A placement's `OwnPlacements::held_rows` at dispatch: rows it may join
    /// (an OKX full-position TP/SL) but never claims.
    held: Vec<String>,
    /// A placement's `OwnPlacements::joinable` at dispatch: own orders it may
    /// join, whose new leg is then its own.
    joinable: Vec<String>,
    /// Placement leg groups or an own fixed full-leg amend's price evidence.
    /// Other commands carry none.
    leg_kinds: Option<crate::own_placements::LegKinds>,
}

struct StartupFailure {
    notice: Arc<str>,
    private_pending: bool,
    recheck: Option<StartupRecheck>,
}

struct StartupRecheck {
    attempts: u8,
    next: Option<tokio::time::Instant>,
    floor: Duration,
}

impl StartupRecheck {
    fn new(now: tokio::time::Instant, floor: Duration, jitter: Duration) -> Self {
        Self {
            attempts: 0,
            next: now.checked_add(Duration::from_secs(300).max(floor) + jitter),
            floor,
        }
    }
    fn defer(&mut self, now: tokio::time::Instant, floor: Duration) {
        self.floor = self.floor.max(floor);
        if let Some(next) = &mut self.next {
            let Some(floor) = now.checked_add(floor) else {
                self.next = None;
                return;
            };
            *next = (*next).max(floor);
        }
    }
    fn claim(&mut self, now: tokio::time::Instant, jitter: impl FnOnce() -> Duration) -> bool {
        if self.next.is_none_or(|next| now < next) {
            return false;
        }
        self.attempts += 1;
        self.next = (self.attempts < 3)
            .then(|| {
                now.checked_add(
                    Duration::from_secs(300 << self.attempts).max(self.floor) + jitter(),
                )
            })
            .flatten();
        true
    }
}

fn startup_recheck_jitter() -> Duration {
    let mut bytes = [0; 4];
    if getrandom::getrandom(&mut bytes).is_err() {
        return Duration::from_secs(30);
    }
    Duration::from_millis(u64::from(u32::from_le_bytes(bytes)) % 30_001)
}

struct Account<V: Venue, T: Transport> {
    #[cfg(feature = "address-nonce")]
    host: crate::SetupRunOwner<V, T>,
    #[cfg(not(feature = "address-nonce"))]
    host: Host<V, T>,
    config: ServerConfig,
    peers: HashMap<u64, Peer>,
    books: HashMap<String, usize>,
    candles: HashMap<(String, Interval), usize>,
    pending: HashMap<u32, Pending>,
    next_command: u32,
    /// Replayed to clients that join after startup failed, so none waits on it.
    startup_failure: Option<StartupFailure>,
    /// How each client hears a standing notice; `Hearing::WhenSent` where it is not named.
    hearing: HashMap<u64, Hearing>,
    /// Orders whose standing notice some client has heard, so it is not replayed.
    heard: HashSet<String>,
    /// Warn+ notices mirrored to stderr while clients are attached: per code, the
    /// last line written and how many were held back since.
    mirrored: HashMap<String, (std::time::Instant, u32)>,
    disposal: Arc<OnceLock<DisposalCause>>,
    store_inputs: Arc<std::sync::Mutex<safe_cex_store_frames::Inputs>>,
    store_frames: safe_cex_store_frames::Emitter,
    shared: Option<SharedFeed>,
    feeds: Option<Feeds>,
    /// Since when no page has listened.
    unheard_since: Option<tokio::time::Instant>,
    /// The algos' markets the price streams are narrowed to; `None` while all stream.
    streamed_for: Option<std::collections::BTreeSet<String>>,
    /// When a write last ended without proof of what it did.
    unknown_write_at: Option<f64>,
    /// When `store_frames` last ran.
    sections_made: Option<tokio::time::Instant>,
    /// `Store::quote_news` at the last flush.
    quote_news: u64,
    placements: crate::own_placements::Placements,
    managed_orders: ManagedOrders,
    /// The store's order revision `observe_legs` last looked at.
    legs_revision: Option<u64>,
}

impl<V: Venue, T: Transport> Account<V, T> {
    fn new(mut host: Host<V, T>, config: ServerConfig) -> Self {
        host.engine.set_book_deltas(true);
        let shared = config.shared_feed.as_ref().map(|board| SharedFeed {
            reader: board.reader(),
            catalogue: None,
            looked_at: HashMap::new(),
            named: Vec::new(),
            shadow: config.shared_feed_shadow.then(Default::default),
        });
        let feeds = config.feeds.as_ref().map(|board| Feeds {
            publisher: board.publisher(),
            told: None,
        });
        Self {
            #[cfg(feature = "address-nonce")]
            host: crate::SetupRunOwner {
                host: Some(host),
                cleanup: None,
            },
            #[cfg(not(feature = "address-nonce"))]
            host,
            config,
            peers: HashMap::new(),
            books: HashMap::new(),
            candles: HashMap::new(),
            pending: HashMap::new(),
            legs_revision: None,
            next_command: 0,
            startup_failure: None,
            hearing: HashMap::new(),
            heard: HashSet::new(),
            mirrored: HashMap::new(),
            disposal: Arc::default(),
            store_inputs: Arc::default(),
            store_frames: Default::default(),
            shared,
            feeds,
            unheard_since: None,
            streamed_for: None,
            unknown_write_at: None,
            sections_made: None,
            quote_news: 0,
            placements: Arc::default(),
            managed_orders: Arc::default(),
        }
    }

    async fn run(
        mut self,
        mut inbox: mpsc::Receiver<Control>,
        mut shutdown: watch::Receiver<bool>,
    ) -> AccountResult {
        #[cfg(not(feature = "address-nonce"))]
        self.drive(&mut inbox, &mut shutdown).await;
        #[cfg(feature = "address-nonce")]
        {
            use futures_util::FutureExt;
            let result = std::panic::AssertUnwindSafe(self.drive(&mut inbox, &mut shutdown))
                .catch_unwind()
                .await;
            self.disposal.get_or_init(|| DisposalCause::Crashed);
            self.host.stop();
            let cleanup = self
                .host
                .host
                .as_mut()
                .unwrap()
                .engine
                .take_address_setup_cleanup();
            self.host.cleanup = Some(Box::pin(cleanup));
            let cleanup = self.host.cleanup.as_mut().unwrap().await;
            self.host.cleanup = None;
            if let Err(panic) = result {
                std::panic::resume_unwind(panic);
            }
            cleanup.map_err(|_| io::Error::other("Address setup cleanup failed"))
        }
    }

    async fn drive(
        &mut self,
        inbox: &mut mpsc::Receiver<Control>,
        shutdown: &mut watch::Receiver<bool>,
    ) {
        #[cfg(feature = "address-nonce")]
        self.host.turn(|host| {
            if !host.engine.has_started()
                && let Err(error) = host.engine.initialize_address_nonce((host.clock)())
            {
                host.terminal = Some(error);
            }
        });
        // A remote signer answers its address over the socket that is still joining:
        // start once it has, or the engine seals an unbound identity for good. The
        // loop keeps running meanwhile, holding commands until then.
        let mut unstarted = true;
        let mut held_commands = Vec::new();
        self.execute();
        let mut flush = tokio::time::interval(self.config.flush_every);
        flush.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            // Polled on every wake, the flush tick at the least.
            if unstarted && self.host.address_setup_settled() {
                unstarted = false;
                self.host.turn(|host| host.engine.start((host.clock)()));
                for (client, command, authority, fence) in held_commands.drain(..) {
                    self.command_guarded(client, command, authority, fence);
                }
                self.execute();
            }
            tokio::select! {
                _ = shutdown.changed() => break,
                control = inbox.recv() => match control {
                    Some(Control::NoticeHeard(order)) => { self.heard.insert(order); }
                    Some(Control::Join { client, outgoing, cancel, account_auth, hearing, ready }) => {
                        if !self.peers.contains_key(&client) {
                            self.hearing.retain(|client, _| self.peers.contains_key(client));
                            self.hearing.insert(client, hearing);
                        }
                        let _ = ready.send(self.join(client, outgoing, cancel, account_auth));
                    }
                    Some(Control::Command { client, command, authority, fence }) if unstarted => {
                        held_commands.push((client, command, authority, fence));
                    }
                    Some(Control::Command { client, command, authority, fence }) => {
                        self.command_guarded(client, command, authority, fence);
                    }
                    Some(Control::ResidentCommand { client, command, view, authority, fence }) => {
                        self.command_from_order_view(client, command, view, authority, fence);
                    }
                    Some(Control::NetworkRestored) => {
                        self.host.turn(|host| {
                            let now = (host.clock)();
                            host.engine.handle(now, Event::NetworkRestored);
                        });
                    }
                    Some(Control::PollScaleChanged { client, scale, ceiling_ms }) => {
                        if self.peers.contains_key(&client) {
                            self.host.turn(|host| {
                                let now = (host.clock)();
                                host.engine.handle(now, Event::PollCeilingChanged { ceiling_ms });
                                host.engine.handle(now, Event::PollScaleChanged { scale });
                            });
                        }
                    }
                    Some(Control::Leave(client)) => self.leave(client),
                    Some(Control::Read(read)) => {
                        let engine = &self.host.engine;
                        read(engine.store(), &|market, kind| engine.order_minimum(market, kind))
                    }
                    Some(Control::FlushStore(reply)) => { self.flush(); let _ = reply.send(()); }
                    Some(Control::Snapshot(reply)) => {
                        // Absolute values only: a one-off read leaves every stream baseline alone.
                        let frame = self
                            .host
                            .turn(|host| crate::app_snapshot_frame(&mut host.engine, (host.clock)()));
                        if let Some(frame) = frame {
                            let frame = self.decorate_store_frame(frame, true);
                            let _ = reply.send(self.fit_snapshot(frame));
                        }
                    }
                    Some(Control::Unconfirmed(reply)) => {
                        // The engine does not know of a command still held here.
                        let told = (held_commands.is_empty())
                            .then(|| self.host.engine.unconfirmed_orders());
                        let _ = reply.send(told.flatten());
                    }
                    Some(Control::OpenWrites(reply)) => {
                        let mut open = self.open_writes();
                        open.in_flight |= !held_commands.is_empty();
                        let _ = reply.send(open);
                    }
                    Some(Control::Books(symbols, reply)) => {
                        let books = symbols
                            .into_iter()
                            .filter_map(|symbol| {
                                let book = self.host.engine.book(&symbol)?;
                                Some((symbol, book.bids().to_vec(), book.asks().to_vec()))
                            })
                            .collect();
                        let _ = reply.send(books);
                    }
                    None => break,
                },
                Some(event) = self.host.inbox.recv() => self.host.dispatch(event),
                () = feed_changed(&mut self.shared) => self.take_feed(),
                _ = flush.tick() => {
                    let gone: Vec<_> = self.peers.iter().filter(|(_, peer)| peer.outgoing.is_closed()).map(|(id, _)| *id).collect();
                    for client in gone { self.leave(client); }
                    self.follow_listeners();
                    self.flush();
                    self.recheck_startup();
                }
            }
            self.execute();
        }
        self.disposal.get_or_init(|| DisposalCause::Crashed);
        for (_, peer) in self.peers.drain() {
            peer.cancel.send_replace(true);
        }
        self.host.stop();
    }

    fn join(
        &mut self,
        client: u64,
        outgoing: mpsc::Sender<Outgoing>,
        cancel: watch::Sender<bool>,
        account_auth: bool,
    ) -> Result<(), &'static str> {
        if self.peers.contains_key(&client) {
            return Err("duplicate client ID");
        }
        if self.peers.len() >= self.config.max_clients_per_account {
            return Err("account client limit reached");
        }
        if self.hearing_of(client) != Hearing::Never {
            self.stream_every_price();
        }
        // Snapshot and registration share this actor turn. Existing peers
        // establish the same baseline before a new peer takes its snapshot.
        self.flush_for(self.hearing_of(client) != Hearing::Never || self.page_listens());
        let snapshot = self
            .host
            .turn(|host| crate::app_snapshot_frame(&mut host.engine, (host.clock)()));
        let snapshot = snapshot.map(|frame| {
            let frame = self.decorate_store_frame(frame, true);
            Arc::<[u8]>::from(self.fit_snapshot(frame))
        });
        self.execute();
        if let Some(snapshot) = snapshot
            && self.host.terminal.is_none()
            && (snapshot.len() > self.config.max_frame_bytes
                || outgoing.try_send(Outgoing::Frame(snapshot)).is_err())
        {
            return Err("snapshot exceeds connection limits");
        }
        if let Some(failure) = &self.startup_failure {
            let _ = outgoing.try_send(Outgoing::Text(failure.notice.clone()));
        }
        // Told once live; a client joining later still learns which orders hold the list stale.
        for event in self.host.engine.unreadable_order_events() {
            let text = encode_notice(ServerNotice::Event {
                level: event.level.as_str(),
                code: event.code,
                message: &event.message,
                fields: NoticeFields(&event.fields),
            });
            let _ = outgoing.try_send(Outgoing::Text(text));
        }
        self.replay_standing(client, &outgoing);
        self.peers.insert(
            client,
            Peer {
                outgoing,
                cancel,
                books: HashSet::new(),
                candles: HashSet::new(),
                tickers: None,
                account_auth,
            },
        );
        Ok(())
    }

    fn page_listens(&self) -> bool {
        (self.peers.keys()).any(|client| self.hearing_of(*client) != Hearing::Never)
    }

    /// Streams every market's price while a page listens, and only the ones the account needs
    /// once none has for a while: its algos' markets, beside what the venue itself keeps (positions,
    /// orders, books and candles). A venue without `on_ticker_interest` streams all either way.
    fn follow_listeners(&mut self) {
        self.narrow_to_listeners();
        self.narrow_feed();
    }

    /// The same for prices off a shared board, where the venue streams nothing itself.
    fn narrow_feed(&mut self) {
        let Some(shared) = &mut self.shared else {
            return;
        };
        let store = self.host.engine.store();
        let held = || safe_cex_engine::ticker_interest::account_symbols(store).map(str::to_owned);
        (shared.reader).name(held().chain(shared.named.iter().cloned()).collect());
        if shared.shadow.is_some() {
            return;
        }
        let needed = self.streamed_for.as_ref().map(|algos| {
            let now = tokio::time::Instant::now();
            (shared.looked_at).retain(|_, at| now.duration_since(*at) < LOOKED_AT_FOR);
            held()
                .chain(algos.iter().cloned())
                .chain(shared.looked_at.keys().cloned())
                .chain(self.books.keys().cloned())
                .chain(self.candles.keys().map(|(symbol, _)| symbol.clone()))
                .collect()
        });
        let dropped = shared.reader.want_prices(needed);
        if !dropped.is_empty() {
            self.host.take_shared(crate::shared_feed::Taken {
                update: safe_cex_engine::PublicFeedUpdate {
                    ended_tickers: dropped,
                    ..Default::default()
                },
                alive: false,
            });
        }
    }

    fn take_feed(&mut self) {
        let Some(shared) = &mut self.shared else {
            return;
        };
        let store = self.host.engine.store();
        // A row of a market the account does not know yet would be lost.
        if !store.loaded().markets {
            return;
        }
        if let Some(shadow) = &mut shared.shadow {
            if shadow.due() {
                shadow.look(&mut shared.reader, store);
            }
            return;
        }
        if (shared.catalogue).is_none_or(|read| store.catalogue_changed_since(read)) {
            shared.catalogue = Some(store.read_mark());
            shared.reader.read_again();
        }
        if let Some(taken) = shared.reader.take() {
            self.host.turn(|host| host.take_shared(taken));
        }
    }

    /// The source says what its prices, books and candles are now, before the frame takes them.
    fn bring(&mut self) {
        if let Some(feeds) = &mut self.feeds {
            let engine = &self.host.engine;
            let update = engine.shared_update(feeds.told);
            feeds.told = Some(engine.store().read_mark());
            feeds.publisher.publish(update);
        }
    }

    fn narrow_to_listeners(&mut self) {
        if self.page_listens() {
            self.unheard_since = None;
            return self.stream_every_price();
        }
        let now = tokio::time::Instant::now();
        let since = *self.unheard_since.get_or_insert(now);
        // Narrowing before the account's own lists are in would drop what it holds.
        if now.duration_since(since) < NARROW_PRICES_AFTER
            || !self.host.engine.private_startup_complete()
        {
            return;
        }
        let needed = self.store_inputs.lock().unwrap().algo_symbols();
        if self.streamed_for.as_ref() != Some(&needed) {
            let symbols = needed.iter().cloned().collect();
            self.streamed_for = Some(needed);
            self.handle(Command::SetTickerInterest {
                interest: TickerInterest::Symbols(symbols),
            });
        }
    }

    fn stream_every_price(&mut self) {
        if self.streamed_for.take().is_some() {
            self.handle(Command::SetTickerInterest {
                interest: TickerInterest::default(),
            });
        }
    }

    fn hearing_of(&self, client: u64) -> Hearing {
        let hearing = self.hearing.get(&client).copied();
        hearing.unwrap_or(Hearing::WhenSent)
    }

    /// Notices told while nobody heard them, for a client that joins while their cause stands.
    fn replay_standing(&mut self, client: u64, outgoing: &mpsc::Sender<Outgoing>) {
        let hearing = self.hearing_of(client);
        if hearing == Hearing::Never {
            return;
        }
        let store = self.host.engine.store();
        self.heard.retain(|id| store.order(id).is_some());
        for event in self.host.engine.standing_notices() {
            if event.code != safe_cex_engine::log::code::STOP_TOO_SMALL {
                continue;
            }
            let Some(order) = noticed_order(&event).filter(|id| !self.heard.contains(*id)) else {
                continue;
            };
            let message = safe_cex_engine::diagnostic::scrub(&event.message);
            let encode = |message: &str| {
                encode_notice(ServerNotice::Event {
                    level: event.level.as_str(),
                    code: event.code,
                    message,
                    fields: NoticeFields(&event.fields),
                })
            };
            let Some(text) = self.fitted(encode, message.as_str()) else {
                continue;
            };
            if outgoing.try_send(Outgoing::Text(text)).is_ok() && hearing == Hearing::WhenSent {
                self.heard.insert(order.to_owned());
            }
        }
    }

    fn open_writes(&self) -> OpenWrites {
        let engine = &self.host.engine;
        // The engine's own fences outlast a read that cannot prove a placement.
        let fenced = engine
            .unconfirmed_orders()
            .is_some_and(|coins| !coins.is_empty());
        let store = engine.store();
        let read_at = store
            .account_read_cover()
            .or_else(|| store.account_orders_listed_at());
        let settled = |at: f64| {
            let loaded = store.loaded();
            loaded.orders
                && !loaded.orders_stale
                && read_at.is_some_and(|read| read >= at + UNKNOWN_SETTLES_AFTER_MS)
        };
        OpenWrites {
            in_flight: self.pending.values().any(|pending| pending.writes),
            unknown: fenced || self.unknown_write_at.is_some_and(|at| !settled(at)),
            filled_part: engine.watches_filled_parts((self.host.clock)()),
        }
    }

    /// A standing notice just told live: heard at once by a client that needs no proof.
    fn note_told(&mut self, event: &safe_cex_engine::LogEvent) {
        if event.code == safe_cex_engine::log::code::STOP_TOO_SMALL
            && let Some(order) = noticed_order(event)
            && (self.peers.keys()).any(|client| self.hearing_of(*client) == Hearing::WhenSent)
        {
            self.heard.insert(order.to_owned());
        }
    }

    fn execute(&mut self) {
        let mut notices = Vec::new();
        self.host.execute(&mut |notice| notices.push(notice));
        self.host
            .report_terminal(&mut |notice| notices.push(notice));
        // Before this turn's completions settle the commands in flight.
        self.observe_legs(false);
        let mut completed = false;
        for notice in notices {
            match notice {
                Notice::CommandDone { command, result } => {
                    self.host.forget_fences(command);
                    self.host.engine.clear_command_authority(command);
                    let pending = self.pending.remove(&command);
                    if let Some(pending) = &pending
                        && let Some(symbols) = &pending.own
                    {
                        let mut placements = crate::own_placements::lock(&self.placements);
                        placements.record_completion(
                            symbols,
                            &pending.legs,
                            &result,
                            &pending.held,
                            pending.leg_kinds.as_ref(),
                        );
                        placements.settle(
                            symbols,
                            Some(&result),
                            &pending.joinable,
                            pending.leg_kinds.as_ref(),
                            &self.pending_joinable(),
                            &pending.join_command,
                        );
                        completed = true;
                    }
                    if let Some(pending) = pending
                        && let Some(client) = pending.client
                    {
                        managed(&self.managed_orders).settled(client, pending.original, || {
                            crate::own_placements::result_ids(&result)
                        });
                        let text = encode_notice(ServerNotice::Done {
                            command: pending.original,
                            result: Some(&result),
                            error: None,
                            detail: None,
                        });
                        let text = self.bounded_done(pending.original, text);
                        self.send(client, Outgoing::Text(text));
                    }
                }
                Notice::CommandFailed { command, error } => {
                    self.host.forget_fences(command);
                    self.host.engine.clear_command_authority(command);
                    let pending = self.pending.remove(&command);
                    if pending.as_ref().is_some_and(|pending| pending.writes)
                        && !definitively_refused(&error)
                    {
                        self.unknown_write_at = Some((self.host.clock)());
                    }
                    if let Some(pending) = &pending
                        && pending.own.is_some()
                    {
                        let mut placements = crate::own_placements::lock(&self.placements);
                        if definitively_refused(&error) {
                            placements.forget(&pending.recorded);
                        } else if let Some(elements) = &error.elements {
                            placements.record_proven_legs(
                                &pending.sent,
                                &pending.legs,
                                elements,
                                pending.leg_kinds.as_ref(),
                            );
                        }
                        if let Some(symbols) = &pending.own {
                            placements.settle(
                                symbols,
                                None,
                                &[],
                                None,
                                &self.pending_joinable(),
                                &pending.join_command,
                            );
                        }
                        completed = true;
                    }
                    if let Some(pending) = pending
                        && let Some(client) = pending.client
                    {
                        managed(&self.managed_orders).settled(client, pending.original, || {
                            error
                                .partial
                                .as_ref()
                                .map(|partial| partial.order_ids.clone())
                                .unwrap_or_default()
                        });
                        let text = encode_notice(ServerNotice::Done {
                            command: pending.original,
                            result: None,
                            error: Some(error.legacy_text().into()),
                            detail: Some(&error),
                        });
                        let text = self.bounded_done(pending.original, text);
                        self.send(client, Outgoing::Text(text));
                    }
                }
                Notice::CommandProgress { command, receipts } => {
                    if let Some(pending) = self.pending.get_mut(&command)
                        && let Some(symbols) = &pending.own
                    {
                        let added = crate::own_placements::lock(&self.placements).record_receipts(
                            symbols,
                            &pending.legs,
                            &receipts,
                            pending.leg_kinds.as_ref(),
                        );
                        pending.recorded.extend(added);
                        pending.sent.extend(
                            receipts
                                .iter()
                                .map(|receipt| (receipt.symbol.clone(), receipt.identity.clone())),
                        );
                    }
                    if let Some(pending) = self.pending.get(&command)
                        && let Some(client) = pending.client
                    {
                        managed(&self.managed_orders).progress(client, pending.original, &receipts);
                        let text = encode_notice(ServerNotice::CommandProgress {
                            command: pending.original,
                            receipts: &receipts,
                        });
                        self.send(client, Outgoing::Text(text));
                    }
                }
                // Not sent to clients: it only labels this account's own fills.
                Notice::PlacementNativeId {
                    command,
                    symbol,
                    client_order_id,
                    native_id,
                } => {
                    if let Some(pending) = self.pending.get(&command)
                        && pending.own.is_some()
                    {
                        crate::own_placements::lock(&self.placements).record_placement_native_id(
                            &pending.legs,
                            &symbol,
                            &client_order_id,
                            &native_id,
                            pending.leg_kinds.as_ref(),
                        );
                    }
                }
                // Applied in the turn that produced its fill, before that
                // turn's frame (and so the fill) reaches the algo host's tap.
                Notice::OrderNativeId {
                    symbol,
                    order_id,
                    native_id,
                    fill_id,
                } => {
                    crate::own_placements::lock(&self.placements).note_native_id(
                        &symbol,
                        &order_id,
                        &native_id,
                        fill_id.as_deref(),
                    );
                }
                Notice::OrderTriggered {
                    symbol,
                    order_id,
                    by,
                } => {
                    crate::own_placements::lock(&self.placements).link(&symbol, &order_id, &by);
                }
                Notice::AccountAuth {
                    credential,
                    scope,
                    outcome,
                } => self.broadcast_to(
                    Outgoing::Text(encode_notice(ServerNotice::AccountAuth {
                        credential,
                        scope,
                        outcome,
                    })),
                    |peer| peer.account_auth,
                ),
                Notice::StartupFailed {
                    error,
                    read_refusal,
                } => {
                    let engine = &self.host.engine;
                    let unloaded = first_unloaded(
                        engine.store().loaded(),
                        engine.public_feed_policy() != safe_cex_engine::PublicFeedPolicy::Disabled,
                        engine.account_startup(),
                    );
                    self.note_start_failure(&error, unloaded, read_refusal);
                    let mut text = encode_notice(ServerNotice::StartupFailed { detail: &error });
                    if text.len() > self.config.max_frame_bytes {
                        // Late peers replay this notice, so keep a deliverable failure.
                        // Classification survives so clients can still branch on it.
                        let mut bounded = VenueError::new(
                            "Startup failed; its diagnostic exceeded the native message limit",
                        );
                        bounded.kind = error.kind;
                        bounded.outcome = error.outcome;
                        text = encode_notice(ServerNotice::StartupFailed { detail: &bounded });
                    }
                    let private_pending =
                        read_refusal && self.host.engine.private_startup_pending();
                    let mut recheck = self
                        .startup_failure
                        .take()
                        .filter(|_| private_pending)
                        .and_then(|failure| failure.recheck);
                    if private_pending
                        && matches!(
                            error.kind,
                            Some(
                                safe_cex_engine::ErrorKind::AuthInvalid
                                    | safe_cex_engine::ErrorKind::AuthExpired
                                    | safe_cex_engine::ErrorKind::AuthPermission
                            )
                        )
                    {
                        let floor = error
                            .retry_after_ms
                            .filter(|ms| ms.is_finite() && *ms >= 0.)
                            .map_or(Duration::ZERO, |ms| Duration::from_millis(ms.ceil() as u64));
                        let now = tokio::time::Instant::now();
                        match &mut recheck {
                            Some(recheck) => recheck.defer(now, floor),
                            None => {
                                recheck =
                                    Some(StartupRecheck::new(now, floor, startup_recheck_jitter()))
                            }
                        }
                    }
                    self.startup_failure = Some(StartupFailure {
                        notice: text.clone(),
                        private_pending,
                        recheck,
                    });
                    self.broadcast(Outgoing::Text(text))
                }
                // Only a host that negotiates browser issuance receives these.
                Notice::BackgroundRead { .. } => {}
                Notice::Deactivate => {
                    self.broadcast(Outgoing::Text(encode_notice(ServerNotice::Deactivate)))
                }
                Notice::CommandError { command, message } => {
                    if let Some(pending) = self.pending.get(&command)
                        && let Some(client) = pending.client
                    {
                        self.send(
                            client,
                            Outgoing::Text(encode_notice(ServerNotice::CommandError {
                                command: pending.original,
                                message: &message,
                            })),
                        );
                    }
                }
                Notice::Event(mut event) => {
                    let owner = if let Some(index) =
                        event.fields.iter().position(|(key, _)| *key == "command")
                    {
                        // Reject ambiguous fields and values that cannot name a native u32 command.
                        if event.fields[index + 1..]
                            .iter()
                            .any(|(key, _)| *key == "command")
                        {
                            continue;
                        }
                        let Value::Num(command) = &event.fields[index].1 else {
                            continue;
                        };
                        if !command.is_finite()
                            || command.fract() != 0.0
                            || *command < 0.0
                            || *command > f64::from(u32::MAX)
                        {
                            continue;
                        }
                        let Some(pending) = self.pending.get(&(*command as u32)) else {
                            continue;
                        };
                        let Some(client) = pending
                            .client
                            .filter(|client| self.peers.contains_key(client))
                        else {
                            continue;
                        };
                        event.fields[index].1 = Value::from(pending.original);
                        Some(client)
                    } else {
                        // A coverage marker without an owner is not a background diagnostic.
                        if event.code == safe_cex_engine::log::code::HISTORY_INCOMPLETE {
                            continue;
                        }
                        None
                    };
                    managed(&self.managed_orders).quiet(&mut event);
                    self.note_told(&event);
                    let level = event.level.as_str();
                    self.route_log(
                        owner,
                        level,
                        event.level >= Level::Warn,
                        |message| {
                            encode_notice(ServerNotice::Event {
                                level,
                                code: event.code,
                                message,
                                fields: NoticeFields(&event.fields),
                            })
                        },
                        &event.message,
                        Some(event.code),
                    );
                }
            }
        }
        // Ids a completion just recorded get their first look at once.
        self.observe_legs(completed);
        if let Some(error) = self.host.terminal.clone() {
            // A released command may have reached the venue, even when the
            // fatal callback's output was withheld. Settle every owned waiter
            // once without fabricating a NotSent result or a new engine turn.
            self.host.command_fences.clear();
            self.host.command_guards.clear();
            let pending: Vec<_> = self.pending.drain().map(|(_, pending)| pending).collect();
            self.host.engine.clear_command_authorities();
            for pending in pending {
                if let Some(client) = pending.client {
                    let text = encode_notice(ServerNotice::Done {
                        command: pending.original,
                        result: None,
                        error: Some(error.legacy_text().into()),
                        detail: Some(&error),
                    });
                    self.send(
                        client,
                        Outgoing::Text(self.bounded_done(pending.original, text)),
                    );
                }
            }
        }
    }

    /// AGT-333: note new leg rows on this account's own orders when any order
    /// row changed (`OwnPlacements::observe_legs`), or when `force`d.
    fn observe_legs(&mut self, force: bool) {
        let revision = self.host.engine.store().orders_revision();
        if !force && self.legs_revision == Some(revision) {
            return;
        }
        self.legs_revision = Some(revision);
        let dispatched = self.next_command;
        crate::own_placements::lock(&self.placements).observe_legs(
            self.host.engine.store().orders(),
            |symbol| {
                self.pending
                    .values()
                    .any(|pending| pending.own.iter().flatten().any(|own| own == symbol))
                    .then_some(dispatched)
            },
        );
    }

    /// Algo evidence another pending own command can still prove.
    fn pending_joinable(&self) -> Vec<(crate::own_placements::Key, u32)> {
        self.pending
            .iter()
            .filter(|(_, pending)| {
                pending
                    .leg_kinds
                    .as_ref()
                    .is_some_and(|kinds| !kinds.is_empty())
            })
            .flat_map(|(id, pending)| {
                pending.own.iter().flatten().flat_map(move |symbol| {
                    pending
                        .joinable
                        .iter()
                        .map(move |native| ((symbol.clone(), native.clone()), *id))
                })
            })
            .collect()
    }

    /// A Hosted account's start failure, one line per account per MIRROR_EVERY, also
    /// handed to the host's error sink (`report`).
    fn note_start_failure(
        &mut self,
        error: &VenueError,
        unloaded: Option<&'static str>,
        refused: bool,
    ) {
        let Some(label) = self.config.log_label.as_deref() else {
            return;
        };
        let now = std::time::Instant::now();
        if self
            .mirrored
            .get(START_FAILED_CODE)
            .is_some_and(|(at, _)| now.duration_since(*at) < MIRROR_EVERY)
        {
            return;
        }
        self.mirrored.insert(START_FAILED_CODE.to_owned(), (now, 0));
        eprintln!(
            "{}",
            start_failure_line(label, self.config.signing_mode, error)
        );
        crate::report::report(&crate::report::ErrorReport {
            kind: crate::report::ErrorKind::AccountStartFailed,
            user: self.config.report_user.as_ref(),
            label: Some(label),
            target: None,
            error_kind: error.kind.map(|kind| kind.as_str()),
            venue_code: error.venue_code.as_deref(),
            venue: None,
            startup_unloaded: unloaded,
            startup_refused: Some(refused),
            route: None,
            endpoint_class: None,
            cause: None,
        });
    }

    /// Log notices never disconnect peers: an oversized one is cut to fit, and
    /// with no client attached Warn+ goes to stderr instead of being dropped.
    fn route_log(
        &mut self,
        owner: Option<u64>,
        level: &str,
        warn: bool,
        encode: impl Fn(&str) -> Arc<str>,
        message: &str,
        code: Option<&str>,
    ) {
        let sanitized = safe_cex_engine::diagnostic::scrub(message);
        let message = sanitized.as_str();
        let label = self.config.log_label.as_deref().unwrap_or("-");
        let structured =
            if let Some(line) = bitget_journal_line(label, level, code, message, &encode) {
                eprintln!("{line}");
                true
            } else {
                false
            };
        // Each repair says whether it resubscribed or reconnected; the server rate-limits
        // repairs per account and topic already, so every one reaches the journal.
        if always_journaled(code) {
            eprintln!(
                "safe-cex {level} {} [{label}]: {message}",
                code.unwrap_or("log")
            );
        }
        if self.peers.is_empty() {
            if warn && !structured {
                eprintln!(
                    "safe-cex {level} {} [{label}]: {message}",
                    code.unwrap_or("log")
                );
            }
            return;
        }
        // The browser gets every notice, but the journal needs warnings too: a venue
        // retrying forever logged nowhere the server could alert on.
        if warn && !structured {
            let code = code.unwrap_or("log");
            let now = std::time::Instant::now();
            match self.mirrored.get_mut(code) {
                Some((at, held)) if now.duration_since(*at) < MIRROR_EVERY => *held += 1,
                entry => {
                    let held = entry.map_or(0, |(_, held)| *held);
                    let more = if held > 0 {
                        format!(" (+{held} more since)")
                    } else {
                        String::new()
                    };
                    eprintln!("safe-cex {level} {code} [{label}]: {message}{more}");
                    self.mirrored.insert(code.to_owned(), (now, 0));
                }
            }
        }
        if let Some(text) = self.fitted(&encode, message) {
            if let Some(client) = owner {
                self.send(client, Outgoing::Text(text));
            } else {
                self.broadcast(Outgoing::Text(text));
            }
        }
    }

    /// The notice of a scrubbed `message`, shortened until it fits a frame; `None` if nothing does.
    fn fitted(&self, encode: impl Fn(&str) -> Arc<str>, message: &str) -> Option<Arc<str>> {
        let limit = self.config.max_frame_bytes;
        let mut text = encode(message);
        if text.len() > limit {
            // Escaping makes encoded length non-linear, so search the longest prefix that fits.
            let (mut fits, mut over) = (0, message.len());
            while over - fits > 1 {
                let mut mid = (fits + over) / 2;
                while !message.is_char_boundary(mid) {
                    mid -= 1;
                }
                if mid <= fits {
                    break;
                }
                if encode(&message[..mid]).len() <= limit {
                    fits = mid;
                } else {
                    over = mid;
                }
            }
            text = encode(&message[..fits]);
        }
        (text.len() <= limit).then_some(text)
    }

    fn flush(&mut self) {
        self.flush_for(self.page_listens());
    }

    /// `page`: a client outside this process hears this frame, or joins right after it. Without
    /// one the sections made for pages are brought up to date once a second, not on every frame:
    /// each time copies the account's rows and the exchange's whole ticker table.
    fn flush_for(&mut self, page: bool) {
        if self
            .startup_failure
            .as_ref()
            .is_some_and(|failure| failure.private_pending)
            && self.host.terminal.is_none()
            && self.host.engine.private_startup_complete()
        {
            self.startup_failure = None;
        }
        if self.host.end_silent_prices()
            && let Some(shared) = &mut self.shared
        {
            shared.reader.read_again();
        }
        self.take_feed();
        self.bring();
        let frame = self.host.turn(|host| {
            let now = (host.clock)();
            host.engine
                .take_frame(now)
                .map(<[u8]>::to_vec)
                .unwrap_or_else(|| safe_cex_store_frames::empty(now))
        });
        if let Some(frame) = frame {
            let now = tokio::time::Instant::now();
            let due = |at| now.duration_since(at) >= UNHEARD_SECTIONS_EVERY;
            let frame = if page || self.sections_made.is_none_or(due) {
                self.sections_made = Some(now);
                let unheard = (!page).then(|| frame.clone());
                let made = self.decorate_store_frame(frame, false);
                unheard.unwrap_or(made)
            } else {
                self.store_frames.miss(&frame);
                frame
            };
            let news = self.host.engine.store().quote_news();
            let news = std::mem::replace(&mut self.quote_news, news) != news;
            if frame.len() > 16 {
                self.broadcast(Outgoing::Frame(Arc::from(frame)));
            } else if news {
                // Nothing for a page, but an algo may wait for this price or price an order by it.
                let listeners = self.peers.keys().copied();
                let own: Vec<_> = listeners
                    .filter(|client| self.hearing_of(*client) == Hearing::Never)
                    .collect();
                for client in own {
                    self.send(client, Outgoing::Frame(Arc::from(frame.as_slice())));
                }
            }
        }
    }

    fn fit_snapshot(&self, frame: Vec<u8>) -> Vec<u8> {
        if frame.len() > self.config.max_frame_bytes
            && let Some(trimmed) = safe_cex_engine::wire::without_orders_read_tokens(&frame)
        {
            return trimmed;
        }
        frame
    }

    fn decorate_store_frame(&mut self, frame: Vec<u8>, snapshot: bool) -> Vec<u8> {
        let mut input = self.store_inputs.lock().unwrap();
        if input.account.is_empty() {
            return frame;
        }
        let summary = self
            .host
            .socket_health
            .cell()
            .lock()
            .unwrap()
            .summary(crate::now_ms() as u64);
        input.socket_health(&serde_json::json!({
            "publicHealthy": summary.public_healthy, "privateHealthy": summary.private_healthy,
            "publicInitialized": summary.public_initialized, "privateInitialized": summary.private_initialized,
            "businessInitialized": summary.business_initialized, "businessDisconnectCount": summary.business_disconnect_count,
            "publicLastMessage": summary.public_last_message, "privateLastMessage": summary.private_last_message,
            "publicCloseCode": summary.public.close_code, "privateCloseCode": summary.private.close_code,
            "publicCloseCountTotal": summary.public.close_count_total, "privateCloseCountTotal": summary.private.close_count_total,
            "publicCloseStreak": summary.public.close_streak, "privateCloseStreak": summary.private.close_streak,
            "publicReconnectPaused": false, "privateReconnectPaused": false,
        }));
        self.store_frames
            .frame(frame, self.host.engine.store(), &input, snapshot)
    }

    fn recheck_startup(&mut self) {
        let Some(failure) = &mut self.startup_failure else {
            return;
        };
        if !failure.private_pending || self.host.terminal.is_some() {
            return;
        }
        let Some(recheck) = &mut failure.recheck else {
            return;
        };
        if !recheck.claim(tokio::time::Instant::now(), startup_recheck_jitter) {
            return;
        }
        let supported = self
            .host
            .turn(|host| host.engine.recheck_startup_reads((host.clock)()));
        if supported != Some(true) {
            recheck.next = None;
        }
    }

    /// A completion too large to deliver still settles its command, as an error
    /// whose outcome is unknown: the engine may have succeeded.
    fn bounded_done(&self, command: u32, text: Arc<str>) -> Arc<str> {
        if text.len() <= self.config.max_frame_bytes {
            return text;
        }
        let error = VenueError::new(format!(
            "Engine response of {} bytes exceeds the {}-byte native message limit",
            text.len(),
            self.config.max_frame_bytes
        ))
        .outcome(safe_cex_engine::Outcome::Unknown);
        encode_notice(ServerNotice::Done {
            command,
            result: None,
            error: Some(error.legacy_text().into()),
            detail: Some(&error),
        })
    }

    /// Replaces one undeliverable notice with a short warning, when even that fits.
    fn oversized_notice(&self, bytes: usize) -> Option<Outgoing> {
        let message = format!(
            "Dropped a {bytes}-byte notice over the {}-byte native message limit",
            self.config.max_frame_bytes
        );
        eprintln!("safe-cex native server: {message}");
        let text = encode_notice(ServerNotice::Event {
            level: "warn",
            code: "host.notice_dropped",
            fields: NoticeFields(&[]),
            message: &message,
        });
        (text.len() <= self.config.max_frame_bytes).then_some(Outgoing::Text(text))
    }

    fn send(&mut self, client: u64, message: Outgoing) {
        let message = match message {
            Outgoing::Text(text) if text.len() > self.config.max_frame_bytes => {
                match self.oversized_notice(text.len()) {
                    Some(notice) => notice,
                    None => return,
                }
            }
            Outgoing::Frame(frame) if frame.len() > self.config.max_frame_bytes => {
                self.leave(client);
                return;
            }
            message => message,
        };
        if let Some(peer) = self.peers.get(&client)
            && peer.outgoing.try_send(message).is_err()
        {
            self.leave(client);
        }
    }

    fn broadcast(&mut self, message: Outgoing) {
        match message {
            Outgoing::Text(text) if text.len() > self.config.max_frame_bytes => {
                if let Some(notice) = self.oversized_notice(text.len()) {
                    self.deliver(notice);
                }
            }
            Outgoing::Frame(frame) if frame.len() > self.config.max_frame_bytes => {
                let limit = self.config.max_frame_bytes;
                let trimmed = safe_cex_engine::wire::without_orders_read_tokens(&frame);
                if let Some(trimmed) = &trimmed
                    && trimmed.len() <= limit
                {
                    self.deliver(Outgoing::Frame(Arc::from(trimmed.as_slice())));
                    return;
                }
                let mut segments = segment_frame(&frame, limit);
                if let Some(trimmed) = trimmed.as_deref()
                    && let Some(without_proof) = segment_frame(trimmed, limit)
                    && segments
                        .as_ref()
                        .is_none_or(|with_proof| without_proof.len() < with_proof.len())
                {
                    segments = Some(without_proof);
                }
                match segments {
                    Some(segments) => {
                        eprintln!(
                            "safe-cex native server: {}-byte frame exceeded the {}-byte limit; sent as {} frames",
                            frame.len(),
                            self.config.max_frame_bytes,
                            segments.len()
                        );
                        for segment in segments {
                            self.deliver(Outgoing::Frame(segment));
                        }
                    }
                    None => {
                        // One section alone exceeds the limit: no peer can apply this delta,
                        // and resuming without it would diverge, so every peer resnapshots.
                        eprintln!(
                            "safe-cex native server: {}-byte frame has a section over the {}-byte limit; disconnecting peers to resnapshot",
                            frame.len(),
                            self.config.max_frame_bytes
                        );
                        let clients: Vec<_> = self.peers.keys().copied().collect();
                        for client in clients {
                            self.leave(client);
                        }
                    }
                }
            }
            message => self.deliver(message),
        }
    }

    /// Account-auth notices reach only the peers that opted in to them.
    fn broadcast_to(&mut self, message: Outgoing, recipient: impl Fn(&Peer) -> bool) {
        let message = match message {
            Outgoing::Text(text) if text.len() > self.config.max_frame_bytes => {
                match self.oversized_notice(text.len()) {
                    Some(notice) => notice,
                    None => return,
                }
            }
            message => message,
        };
        self.deliver_to(message, recipient);
    }

    fn deliver(&mut self, message: Outgoing) {
        self.deliver_to(message, |_| true)
    }

    fn deliver_to(&mut self, message: Outgoing, recipient: impl Fn(&Peer) -> bool) {
        let gone: Vec<_> = self
            .peers
            .iter()
            .filter(|(_, peer)| recipient(peer))
            .filter_map(|(client, peer)| {
                peer.outgoing
                    .try_send(message.clone())
                    .err()
                    .map(|_| *client)
            })
            .collect();
        for client in gone {
            self.leave(client);
        }
    }

    fn leave(&mut self, client: u64) {
        let Some(peer) = self.peers.remove(&client) else {
            return;
        };
        peer.cancel.send_replace(true);
        for pending in self.pending.values_mut() {
            if pending.client == Some(client) {
                pending.client = None;
            }
        }
        for symbol in peer.books {
            if release(&mut self.books, &symbol) {
                self.handle(Command::UnsubscribeOrderBook { symbol });
            }
        }
        for (symbol, interval) in peer.candles {
            if release(&mut self.candles, &(symbol.clone(), interval)) {
                self.handle(Command::UnsubscribeCandles { symbol, interval });
            }
        }
        if peer.tickers.is_some() {
            self.tickers();
        }
    }

    fn handle(&mut self, command: Command) {
        match (&self.feeds, &command) {
            (Some(feeds), Command::UnsubscribeOrderBook { symbol }) => {
                feeds.publisher.forget_book(symbol);
            }
            (Some(feeds), Command::UnsubscribeCandles { symbol, interval }) => {
                feeds.publisher.forget_candles(symbol, *interval);
            }
            _ => {}
        }
        if let Some(shared) = &mut self.shared {
            let SharedFeed { reader, named, .. } = shared;
            match &command {
                Command::SetTickerSymbols { symbols } => named.clone_from(symbols),
                // The account has no subscription of its own to renew; the board has the whole state.
                Command::RepairSubscription(_) if shared.shadow.is_none() => {
                    return reader.read_again();
                }
                Command::SubscribeOrderBook { symbol } => reader.want_book(symbol, true),
                Command::UnsubscribeOrderBook { symbol } => reader.want_book(symbol, false),
                Command::SubscribeCandles { symbol, interval } => {
                    reader.want_candles(symbol, *interval, true);
                }
                Command::UnsubscribeCandles { symbol, interval } => {
                    reader.want_candles(symbol, *interval, false);
                }
                _ => {}
            }
        }
        self.host
            .turn(|host| host.engine.handle((host.clock)(), Event::Command(command)));
    }

    #[cfg(test)]
    fn command(&mut self, client: u64, command: Command) {
        self.command_guarded(client, command, None, None);
    }

    fn command_from_order_view(
        &mut self,
        client: u64,
        command: Command,
        view: OrderView,
        authority: Option<safe_cex_engine::CommandAuthority>,
        fence: Option<CommandFence>,
    ) {
        if self.host.terminal.is_none() && !has_order_view(self.host.engine.store(), view) {
            if let Some(command) = command.completion_id() {
                let error = VenueError::new(RESIDENT_ORDER_VIEW_CHANGED)
                    .outcome(safe_cex_engine::error::Outcome::NotSent);
                let text = encode_notice(ServerNotice::Done {
                    command,
                    result: None,
                    error: Some(error.legacy_text().into()),
                    detail: Some(&error),
                });
                self.send(client, Outgoing::Text(self.bounded_done(command, text)));
            }
            return;
        }
        self.command_guarded(client, command, authority, fence);
    }

    fn command_guarded(
        &mut self,
        client: u64,
        mut command: Command,
        authority: Option<safe_cex_engine::CommandAuthority>,
        fence: Option<CommandFence>,
    ) {
        // TEAL-872: taken off the queue after its authority ended: nothing was sent
        if authority
            .as_ref()
            .is_some_and(|authority| authority().is_none())
        {
            if let Some(command) = command_id(&mut command) {
                let error = VenueError::new("The account changed before this command was sent")
                    .outcome(safe_cex_engine::Outcome::NotSent);
                let text = encode_notice(ServerNotice::Done {
                    command: *command,
                    result: None,
                    error: Some(error.legacy_text().into()),
                    detail: Some(&error),
                });
                self.send(client, Outgoing::Text(self.bounded_done(*command, text)));
            }
            return;
        }
        if let Some(error) = self.host.terminal.clone() {
            if let Some(command) = command_id(&mut command) {
                let text = encode_notice(ServerNotice::Done {
                    command: *command,
                    result: None,
                    error: Some(error.legacy_text().into()),
                    detail: Some(&error),
                });
                self.send(client, Outgoing::Text(self.bounded_done(*command, text)));
            }
            return;
        }
        if !self.subscription_allowed(client, &command) {
            self.send(
                client,
                Outgoing::Text(encode_notice(ServerNotice::Error {
                    command: None,
                    error: "subscription limit exceeded or invalid symbol",
                })),
            );
            return;
        }
        let Some(peer) = self.peers.get_mut(&client) else {
            return;
        };
        match &command {
            Command::SubscribeOrderBook { symbol } => {
                if peer.books.insert(symbol.clone()) {
                    let count = self.books.entry(symbol.clone()).or_default();
                    *count += 1;
                    if *count == 1 {
                        self.handle(command);
                    } else {
                        self.host
                            .turn(|host| host.engine.request_book_resync(symbol));
                    }
                } else {
                    self.host
                        .turn(|host| host.engine.request_book_resync(symbol));
                }
                return;
            }
            Command::UnsubscribeOrderBook { symbol } => {
                if peer.books.remove(symbol) && release(&mut self.books, symbol) {
                    self.handle(command);
                }
                return;
            }
            Command::SubscribeCandles { symbol, interval } => {
                let key = (symbol.clone(), *interval);
                if peer.candles.insert(key.clone()) {
                    let count = self.candles.entry(key).or_default();
                    *count += 1;
                    if *count == 1 {
                        self.handle(command);
                    }
                }
                return;
            }
            Command::UnsubscribeCandles { symbol, interval } => {
                let key = (symbol.clone(), *interval);
                if peer.candles.remove(&key) && release(&mut self.candles, &key) {
                    self.handle(command);
                }
                return;
            }
            Command::SetTickerSymbols { symbols } => {
                peer.tickers = Some(symbols.iter().cloned().collect());
                self.tickers();
                return;
            }
            Command::SetTickerReceipts { .. } => {
                self.send(
                    client,
                    Outgoing::Text(encode_notice(ServerNotice::Error {
                        command: None,
                        error: "ticker receipts are not supported on a shared account",
                    })),
                );
                return;
            }
            // One engine serves every client, and hosted clients name tickers with
            // `SetTickerSymbols`: one client's interest must not narrow another's.
            Command::SetTickerInterest { .. } => {
                self.send(
                    client,
                    Outgoing::Text(encode_notice(ServerNotice::Error {
                        command: None,
                        error: "ticker interest is not supported on a shared account",
                    })),
                );
                return;
            }
            // The trader's own rate: every client of this account belongs to them.
            Command::SetBuilderFee { .. } => {
                self.handle(command);
                return;
            }
            // Shared and intent-neutral: the engine warns when nothing is live.
            Command::RepairSubscription(_) => {
                self.handle(command);
                return;
            }
            _ => {}
        }
        // Audits, fences and own-placement records read plain orders only, so a server takes no
        // sized one until they do (TEAL-1400).
        if let Command::PlaceSizedOrders { command, .. } | Command::AmendOrderSize { command, .. } =
            command
        {
            let error =
                VenueError::new("Orders sized in coins or dollars aren't supported here yet.")
                    .kind(safe_cex_engine::ErrorKind::Unsupported)
                    .outcome(safe_cex_engine::Outcome::NotSent);
            let text = encode_notice(ServerNotice::Done {
                command,
                result: None,
                error: Some(error.legacy_text().into()),
                detail: Some(&error),
            });
            self.send(client, Outgoing::Text(self.bounded_done(command, text)));
            return;
        }
        if let Some(shared) = &mut self.shared
            && let Some(symbol) = command.reads_price_of()
        {
            let now = tokio::time::Instant::now();
            shared.looked_at.insert(symbol.to_owned(), now);
        }
        let id = command_id(&mut command).expect("all non-subscription commands have an ID");
        let original = *id;
        let owned = self
            .pending
            .values()
            .filter(|pending| pending.client == Some(client));
        let duplicate = owned.clone().any(|pending| pending.original == original);
        if duplicate
            || owned.count() >= self.config.max_pending_per_client
            || self.pending.len() >= self.config.max_pending_per_account
        {
            self.send(
                client,
                Outgoing::Text(encode_notice(ServerNotice::Error {
                    command: Some(original),
                    error: if duplicate {
                        "command ID already pending"
                    } else {
                        "pending command limit reached"
                    },
                })),
            );
            return;
        }
        let Some(internal) = self.next_command.checked_add(1) else {
            self.send(
                client,
                Outgoing::Text(encode_notice(ServerNotice::Error {
                    command: Some(original),
                    error: "account command IDs exhausted",
                })),
            );
            return;
        };
        if let Some(check) = &fence
            && let Err(message) = check()
        {
            let error = VenueError::new(message).outcome(safe_cex_engine::error::Outcome::NotSent);
            let text = encode_notice(ServerNotice::Done {
                command: original,
                result: None,
                error: Some(error.legacy_text().into()),
                detail: Some(&error),
            });
            self.send(client, Outgoing::Text(self.bounded_done(original, text)));
            return;
        }
        self.next_command = internal;
        *id = internal;
        if let Some(authority) = authority {
            let now = (self.host.clock)();
            if V::names_command_writes() && !V::fences_command_writes() {
                let guard = crate::managed_http::WriteGuard::new(authority, &command);
                self.host.command_guards.insert(internal, guard);
            } else if !self
                .host
                .engine
                .set_command_authority(now, internal, authority)
            {
                // Unreachable with fresh internal ids; never run a command unfenced.
                let error = VenueError::new("This command could not be fenced; it was not sent")
                    .outcome(safe_cex_engine::Outcome::NotSent);
                let text = encode_notice(ServerNotice::Done {
                    command: original,
                    result: None,
                    error: Some(error.legacy_text().into()),
                    detail: Some(&error),
                });
                self.send(client, Outgoing::Text(self.bounded_done(original, text)));
                return;
            }
        }
        if let Some(fence) = fence {
            self.host.command_fences.insert(internal, fence);
        }
        let own = self.own_symbols(&command);
        let legs = match &command {
            Command::PlaceOrders { orders, .. } => orders
                .iter()
                .map(|order| (order.symbol.clone(), order.client_order_id.clone()))
                .collect(),
            _ => Vec::new(),
        };
        let mut leg_kinds = match &command {
            Command::PlaceOrders { orders, .. } => Some(crate::own_placements::leg_kinds(orders)),
            Command::AmendOrder { id, price, .. }
            | Command::AmendOrderWithSymbol { id, price, .. }
                if own.is_some() =>
            {
                self.host
                    .engine
                    .store()
                    .orders()
                    .iter()
                    .find(|order| {
                        order.id == *id
                            && own
                                .as_ref()
                                .is_some_and(|symbols| symbols.contains(&order.symbol))
                    })
                    .map(|order| crate::own_placements::amend_leg_kinds(order, *price))
            }
            _ => None,
        };
        if let Some(kinds) = &mut leg_kinds {
            crate::own_placements::adjust_leg_prices(kinds, |symbol| {
                self.host
                    .engine
                    .store()
                    .market(symbol)
                    .map(|market| market.precision.price)
            });
        }
        let (held, joinable) = match (&command, &own) {
            (Command::PlaceOrders { .. }, Some(symbols)) => {
                let placements = crate::own_placements::lock(&self.placements);
                (
                    placements.held_rows(symbols, self.host.engine.store().orders()),
                    placements.joinable(symbols),
                )
            }
            (
                Command::AmendOrder { id, .. } | Command::AmendOrderWithSymbol { id, .. },
                Some(symbols),
            ) => {
                let placements = crate::own_placements::lock(&self.placements);
                let joinable = placements
                    .joinable(symbols)
                    .into_iter()
                    .filter(|native| {
                        id == native
                            || id
                                .strip_prefix(native)
                                .is_some_and(|leg| leg.starts_with('_'))
                    })
                    .collect();
                (Vec::new(), joinable)
            }
            _ => (Vec::new(), Vec::new()),
        };
        self.pending.insert(
            internal,
            Pending {
                writes: {
                    use safe_cex_engine::classify::Intent;
                    !matches!(command.write_intent(), Intent::Read | Intent::Setting)
                },
                join_command: crate::own_placements::JoinCommand::new(
                    internal,
                    &self.pending.keys().copied().collect::<Vec<_>>(),
                ),
                client: Some(client),
                original,
                own,
                recorded: Vec::new(),
                legs,
                sent: Vec::new(),
                held,
                joinable,
                leg_kinds,
            },
        );
        self.handle(command);
    }

    /// AGT-196: whose ids a command's receipts and completion may record. A
    /// placement's are this account's, on its orders' symbols. An amend's are
    /// only when the amended order already is (Hyperliquid and BingX replace it
    /// under new ids): another login sharing the venue account can amend this
    /// one's orders, and must not take over their fills. Never cancels.
    fn own_symbols(&self, command: &Command) -> Option<Vec<String>> {
        let (id, symbol) = match command {
            Command::PlaceOrders { orders, .. } => {
                let mut symbols: Vec<String> =
                    orders.iter().map(|order| order.symbol.clone()).collect();
                symbols.sort_unstable();
                symbols.dedup();
                return Some(symbols);
            }
            Command::AmendOrder { id, .. } => (id, None),
            Command::AmendOrderWithSymbol { id, symbol, .. } => (id, Some(symbol)),
            _ => return None,
        };
        let mut rows =
            self.host.engine.store().orders().iter().filter(|order| {
                order.id == *id && symbol.is_none_or(|symbol| order.symbol == *symbol)
            });
        let order = rows.next()?;
        // Venue ids repeat across symbols: which order an id-only amend edits
        // is then unknown, so nothing is recorded (fail open).
        if rows.any(|other| other.symbol != order.symbol) {
            return None;
        }
        let placements = crate::own_placements::lock(&self.placements);
        let ours = placements.placed(&order.symbol, &order.id)
            || placements.placed_full_leg(order)
            || order
                .client_order_id
                .as_deref()
                .is_some_and(|client| placements.placed(&order.symbol, client));
        ours.then(|| vec![order.symbol.clone()])
    }

    fn subscription_allowed(&self, client: u64, command: &Command) -> bool {
        let Some(peer) = self.peers.get(&client) else {
            return false;
        };
        let mut per_client =
            peer.books.len() + peer.candles.len() + peer.tickers.as_ref().map_or(0, HashSet::len);
        let mut per_account = self.books.len() + self.candles.len();
        let mut tickers = HashSet::<&str>::new();
        for (id, other) in &self.peers {
            if *id != client
                && let Some(symbols) = &other.tickers
            {
                tickers.extend(symbols.iter().map(String::as_str));
            }
        }
        let wanted = match command {
            Command::SetTickerSymbols { symbols } => {
                if symbols.iter().any(|symbol| !valid_symbol(symbol)) {
                    return false;
                }
                let unique: HashSet<_> = symbols.iter().map(String::as_str).collect();
                per_client =
                    per_client - peer.tickers.as_ref().map_or(0, HashSet::len) + unique.len();
                tickers.extend(unique);
                None
            }
            _ => peer.tickers.as_ref(),
        };
        if let Some(wanted) = wanted {
            tickers.extend(wanted.iter().map(String::as_str));
        }
        per_account += tickers.len();
        match command {
            Command::SubscribeOrderBook { symbol } => {
                if !valid_symbol(symbol) {
                    return false;
                }
                per_client += usize::from(!peer.books.contains(symbol));
                per_account += usize::from(!self.books.contains_key(symbol));
            }
            Command::SubscribeCandles { symbol, interval } => {
                if !valid_symbol(symbol) {
                    return false;
                }
                let key = (symbol.clone(), *interval);
                per_client += usize::from(!peer.candles.contains(&key));
                per_account += usize::from(!self.candles.contains_key(&key));
            }
            Command::SetTickerSymbols { .. } => {}
            Command::RepairSubscription(
                SubscriptionTopic::Candles { symbol, .. } | SubscriptionTopic::OrderBook { symbol },
            ) => return valid_symbol(symbol),
            _ => return true,
        }
        per_client <= self.config.max_subscriptions_per_client
            && per_account <= self.config.max_subscriptions_per_account
    }

    fn tickers(&mut self) {
        let mut symbols = HashSet::new();
        for peer in self.peers.values() {
            if let Some(wanted) = &peer.tickers {
                if wanted.is_empty() {
                    symbols.clear();
                    break;
                }
                symbols.extend(wanted.iter().cloned());
            }
        }
        let mut symbols: Vec<_> = symbols.into_iter().collect();
        symbols.sort();
        self.handle(Command::SetTickerSymbols { symbols });
    }
}

impl<V: Venue, T: Transport> Drop for Account<V, T> {
    fn drop(&mut self) {
        self.disposal.get_or_init(|| DisposalCause::Crashed);
        self.host.stop();
    }
}

fn release<K: std::hash::Hash + Eq>(counts: &mut HashMap<K, usize>, key: &K) -> bool {
    let Some(count) = counts.get_mut(key) else {
        return false;
    };
    *count -= 1;
    if *count == 0 {
        counts.remove(key);
        true
    } else {
        false
    }
}

fn command_id(command: &mut Command) -> Option<&mut u32> {
    match command {
        Command::FetchOptionChain { command, .. }
        | Command::FetchOptionChains { command }
        | Command::FetchAccountGreeks { command, .. }
        | Command::PlaceOrders { command, .. }
        | Command::PlaceSizedOrders { command, .. }
        | Command::AmendOrderSize { command, .. }
        | Command::CancelOrders { command, .. }
        | Command::CancelOrdersWithoutStop { command, .. }
        | Command::CoverFilledPart { command, .. }
        | Command::CancelOrdersWithSymbols { command, .. }
        | Command::CancelVisibleOrder { command, .. }
        | Command::AmendOrder { command, .. }
        | Command::AmendOrderWithSymbol { command, .. }
        | Command::CancelSymbolOrders { command, .. }
        | Command::SetLeverage { command, .. }
        | Command::SetMarginType { command, .. }
        | Command::SetPositionMode { command, .. }
        | Command::FetchStpMode { command }
        | Command::FetchAccount { command }
        | Command::FetchOrderBook { command, .. }
        | Command::SetStpMode { command, .. }
        | Command::FetchLeverage { command, .. }
        | Command::FetchMaxLeverage { command, .. }
        | Command::Query { command, .. }
        | Command::FetchCandles { command, .. }
        | Command::Venue { command, .. } => Some(command),
        Command::SetTickerSymbols { .. }
        | Command::SetTickerReceipts { .. }
        | Command::SetTickerInterest { .. }
        | Command::SetBuilderFee { .. }
        | Command::SubscribeOrderBook { .. }
        | Command::UnsubscribeOrderBook { .. }
        | Command::SubscribeCandles { .. }
        | Command::UnsubscribeCandles { .. }
        | Command::RepairSubscription(_) => None,
    }
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "camelCase")]
enum ServerNotice<'a> {
    AccountAuth {
        credential: safe_cex_engine::CredentialSlot,
        scope: safe_cex_engine::AccountReadScope,
        outcome: safe_cex_engine::AuthOutcome,
    },
    CommandError {
        command: u32,
        #[serde(serialize_with = "safe_cex_engine::diagnostic::serialize_text")]
        message: &'a str,
    },
    CommandProgress {
        command: u32,
        receipts: &'a [safe_cex_engine::OrderIdentityReceipt],
    },
    Done {
        command: u32,
        #[serde(skip_serializing_if = "Option::is_none")]
        result: Option<&'a str>,
        #[serde(skip_serializing_if = "Option::is_none")]
        #[serde(serialize_with = "safe_cex_engine::diagnostic::serialize_optional_text")]
        error: Option<std::borrow::Cow<'a, str>>,
        #[serde(skip_serializing_if = "Option::is_none")]
        detail: Option<&'a VenueError>,
    },
    Error {
        #[serde(skip_serializing_if = "Option::is_none")]
        command: Option<u32>,
        #[serde(serialize_with = "safe_cex_engine::diagnostic::serialize_text")]
        error: &'a str,
    },
    Event {
        level: &'a str,
        code: &'a str,
        #[serde(serialize_with = "safe_cex_engine::diagnostic::serialize_text")]
        message: &'a str,
        #[serde(skip_serializing_if = "NoticeFields::is_empty")]
        fields: NoticeFields<'a>,
    },
    Deactivate,
    StartupFailed {
        detail: &'a VenueError,
    },
}

/// The first startup section not yet loaded, in the engine's own order and
/// requirements (`watch_startup`): what had not loaded when a start failed.
fn first_unloaded(
    loaded: safe_cex_engine::model::Loaded,
    tickers: bool,
    account: bool,
) -> Option<&'static str> {
    [
        ("markets", loaded.markets, true),
        ("tickers", loaded.tickers, tickers),
        ("balance", loaded.balance, account),
        ("orders", loaded.orders, account),
        ("positions", loaded.positions, account),
    ]
    .into_iter()
    .find(|(_, done, required)| *required && !done)
    .map(|(name, ..)| name)
}

struct NoticeFields<'a>(&'a [(&'static str, Value)]);

impl NoticeFields<'_> {
    fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl Serialize for NoticeFields<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        let mut map = serializer.serialize_map(Some(self.0.len()))?;
        for (key, value) in self.0 {
            if safe_cex_engine::diagnostic::sensitive_key(key) {
                map.serialize_entry(key, safe_cex_engine::log::REDACTED)?;
                continue;
            }
            match value {
                Value::Str(text) => {
                    map.serialize_entry(key, &safe_cex_engine::diagnostic::scrub(text))?
                }
                Value::StaticStr(text) => map.serialize_entry(key, *text)?,
                Value::Num(number) if number.is_finite() => map.serialize_entry(key, number)?,
                Value::Num(_) => map.serialize_entry(key, &())?,
                Value::Bool(flag) => map.serialize_entry(key, flag)?,
                Value::Redacted => map.serialize_entry(key, safe_cex_engine::log::REDACTED)?,
            }
        }
        map.end()
    }
}

/// The parent a section is only read beside, in the same frame, by frame consumers.
fn section_parent(kind: u16) -> Option<u16> {
    use safe_cex_engine::wire::section;
    match kind {
        section::PREDICTION_MARKETS
        | section::INSTRUMENT_CLASSIFICATIONS
        | section::DERIVATIVE_PRODUCTS => Some(section::MARKETS),
        section::POSITION_GREEKS | section::PREDICTION_HOLDINGS => Some(section::POSITIONS),
        // A segment of ORDERS never arrives without how fresh its rows are.
        section::ORDERS_READ | section::ORDERS_READ_TOKEN => Some(section::ORDERS),
        _ => None,
    }
}

/// Splits a delta frame into consecutive frames under `max` bytes. The engine
/// writes sections in the order consumers apply them, so applying the segments
/// in sequence equals applying the frame, given that each carries the header and
/// full string table, dependent sections stay with their parent, and STATUS
/// (loaded and hedge flags) arrives last with the SETTINGS that read its hedge
/// flag and the POSITIONS whose completeness it carries, so no segment shows a
/// replacement table under the previous table's proof. `None` when the frame is
/// malformed or a unit cannot fit with the table.
fn segment_frame(frame: &[u8], max: usize) -> Option<Vec<Arc<[u8]>>> {
    use safe_cex_engine::wire::section;
    const HEADER: usize = 16;
    let count = u16::from_le_bytes(frame.get(6..8)?.try_into().ok()?) as usize;
    // A unit is a parent section and its dependents: (head kind, bytes, sections).
    let mut units: Vec<(u16, usize, Vec<&[u8]>)> = Vec::with_capacity(count);
    let mut tail: Vec<&[u8]> = Vec::new();
    let mut strings: &[u8] = &[];
    let mut at = HEADER;
    for _ in 0..count {
        let header = frame.get(at..at + 8)?;
        let kind = u16::from_le_bytes([header[0], header[1]]);
        let length = u32::from_le_bytes(header[4..8].try_into().ok()?) as usize;
        let bytes = frame.get(at..at.checked_add(8 + length)?)?;
        at += bytes.len();
        match (kind, section_parent(kind)) {
            (section::STRINGS, _) => strings = bytes,
            (
                section::STATUS
                | section::POSITIONS_COMPLETE_EXCEPT
                | section::ORDERS_STALE_SYMBOLS
                | section::SETTINGS,
                _,
            ) => tail.push(bytes),
            (_, Some(parent)) => {
                let unit = units.last_mut().filter(|unit| unit.0 == parent)?;
                unit.1 += bytes.len();
                unit.2.push(bytes);
            }
            _ => units.push((kind, bytes.len(), vec![bytes])),
        }
    }
    if at != frame.len() {
        return None;
    }
    if !tail.is_empty() {
        if let Some(index) = units.iter().position(|unit| unit.0 == section::POSITIONS) {
            let (_, _, positions) = units.remove(index);
            tail.splice(0..0, positions);
        }
        units.push((section::STATUS, tail.iter().map(|s| s.len()).sum(), tail));
    }
    let fixed = HEADER + strings.len();
    let mut groups: Vec<Vec<&[u8]>> = vec![Vec::new()];
    let mut size = fixed;
    for (_, bytes, sections) in units {
        if fixed + bytes > max {
            return None;
        }
        if size + bytes > max {
            groups.push(Vec::new());
            size = fixed;
        }
        size += bytes;
        groups.last_mut()?.extend(sections);
    }
    Some(
        groups
            .into_iter()
            .map(|group| {
                let mut out = Vec::with_capacity(max.min(frame.len()));
                out.extend_from_slice(&frame[..HEADER]);
                let sections = group.len() + usize::from(!strings.is_empty());
                out[6..8].copy_from_slice(&(sections as u16).to_le_bytes());
                for section in group {
                    out.extend_from_slice(section);
                }
                out.extend_from_slice(strings);
                out.into()
            })
            .collect(),
    )
}

fn encode_notice(notice: ServerNotice<'_>) -> Arc<str> {
    serde_json::to_string(&notice)
        .expect("notice contains only strings, numbers and enums")
        .into()
}

async fn connection(
    stream: TcpStream,
    client: u64,
    accounts: Arc<HashMap<String, AccountAccess>>,
    config: ServerConfig,
    mut shutdown: watch::Receiver<bool>,
) {
    let mut selected = None;
    let mut account_auth = false;
    // Tungstenite requires an unboxed HTTP error response in this callback.
    #[allow(clippy::result_large_err)]
    let callback = |request: &Request, mut response: Response| {
        let protocols = request
            .headers()
            .get("sec-websocket-protocol")
            .and_then(|header| header.to_str().ok())
            .unwrap_or("");
        let version = protocols
            .split(',')
            .any(|protocol| protocol.trim() == "safe-cex-frame.v1");
        account_auth = protocols
            .split(',')
            .any(|protocol| protocol.trim() == ACCOUNT_AUTH_PROTOCOL);
        let mut bearer = protocols
            .split(',')
            .filter_map(|protocol| protocol.trim().strip_prefix("bearer."));
        let browser_token = bearer.next();
        let malformed = bearer.next().is_some() || (browser_token.is_some() && !version);
        let authorized = !malformed
            && request.uri().query().is_none()
            && request
                .uri()
                .path()
                .strip_prefix("/accounts/")
                .and_then(|id| accounts.get(id))
                .is_some_and(|account| {
                    let authorization =
                        request.headers().get("authorization").map(|h| h.as_bytes());
                    let valid = if let Some(token) = browser_token {
                        equal_token(token.as_bytes(), account.token.as_bytes())
                            && authorization.is_none_or(|header| {
                                equal_token(header, format!("Bearer {}", account.token).as_bytes())
                            })
                    } else {
                        authorization.is_some_and(|header| {
                            equal_token(header, format!("Bearer {}", account.token).as_bytes())
                        })
                    };
                    if valid {
                        selected = Some(account.clone());
                    }
                    valid
                });
        if authorized {
            if version {
                response.headers_mut().insert(
                    "sec-websocket-protocol",
                    "safe-cex-frame.v1".parse().unwrap(),
                );
            }
            Ok(response)
        } else {
            let mut response = ErrorResponse::new(Some("unauthorized".to_owned()));
            *response.status_mut() = StatusCode::UNAUTHORIZED;
            Err(response)
        }
    };
    let ws_config = WebSocketConfig::default()
        .max_message_size(Some(config.max_message_bytes))
        .max_frame_size(Some(config.max_message_bytes));
    let mut socket = tokio::select! {
        biased;
        _ = shutdown.changed() => return,
        result = tokio::time::timeout(config.io_timeout, tokio_tungstenite::accept_hdr_async_with_config(stream, callback, Some(ws_config))) => match result { Ok(Ok(socket)) => socket, _ => return },
    };
    let Some(account) = selected else {
        return;
    };
    let (outgoing, mut frames) = mpsc::channel(config.client_queue_capacity);
    let (cancel, mut canceled) = watch::channel(false);
    let (ready, joined) = oneshot::channel();
    let join = Control::Join {
        client,
        outgoing,
        cancel,
        account_auth,
        hearing: Hearing::WhenSent,
        ready,
    };
    let joined = async {
        account.commands.send(join).await.map_err(|_| ())?;
        joined.await.map_err(|_| ())?.map_err(|_| ())
    };
    let accepted = tokio::select! {
        biased;
        _ = shutdown.changed() => false,
        result = tokio::time::timeout(config.io_timeout, joined) => matches!(result, Ok(Ok(()))),
    };
    if accepted {
        loop {
            let message = tokio::select! {
                biased;
                _ = shutdown.changed() => break,
                _ = canceled.changed() => break,
                message = frames.recv() => match message { Some(message) => message.message(), None => break },
                incoming = socket.next() => match incoming {
                    Some(Ok(Message::Text(text))) => match safe_cex_engine::command::decode_host_input(&text) {
                        Ok(HostInput::PublicFeedUpdate(_)) => Message::text(encode_notice(ServerNotice::Error {
                            command: None, error: "public feed updates require a trusted host provider",
                        }).to_string()),
                        Ok(input) => {
                            let control = match input {
                                HostInput::PublicFeedUpdate(_) => unreachable!("provider controls are rejected before command dispatch"),
                                HostInput::Command { command, .. } => Control::Command { client, command, authority: None, fence: None },
                                HostInput::PollScaleChanged { scale, ceiling_ms } => {
                                    Control::PollScaleChanged { client, scale, ceiling_ms }
                                }
                                HostInput::NetworkRestored => Control::NetworkRestored,
                            };
                            if account.commands.try_send(control).is_err() { break; }
                            continue;
                        }
                        Err(_) => Message::text(encode_notice(ServerNotice::Error { command: None, error: "invalid command" }).to_string()),
                    },
                    Some(Ok(Message::Ping(_))) => {
                        let flushed = tokio::select! {
                            biased;
                            _ = shutdown.changed() => false,
                            _ = canceled.changed() => false,
                            result = tokio::time::timeout(config.io_timeout, socket.flush()) => matches!(result, Ok(Ok(()))),
                        };
                        if !flushed { break; }
                        continue;
                    }
                    Some(Ok(Message::Pong(_))) => continue,
                    Some(Ok(Message::Close(_))) | None | Some(Err(_)) => break,
                    Some(Ok(_)) => Message::text(encode_notice(ServerNotice::Error { command: None, error: "commands must be JSON text" }).to_string()),
                }
            };
            let sent = tokio::select! {
                biased;
                _ = shutdown.changed() => false,
                _ = canceled.changed() => false,
                result = tokio::time::timeout(config.io_timeout, socket.send(message)) => matches!(result, Ok(Ok(()))),
            };
            if !sent {
                break;
            }
        }
    }
    drop(frames);
    // A full control queue cannot leak subscriptions: the actor also prunes
    // closed outbound receivers at every flush.
    let _ = account.commands.try_send(Control::Leave(client));
    let _ = tokio::time::timeout(config.io_timeout, socket.close(None)).await;
}

fn equal_token(supplied: &[u8], expected: &[u8]) -> bool {
    if supplied.len() != expected.len() {
        return false;
    }
    supplied
        .iter()
        .zip(expected)
        .fold(0u8, |different, (a, b)| different | (a ^ b))
        == 0
}

fn protocol_token(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&byte)
}

fn valid_symbol(symbol: &str) -> bool {
    !symbol.is_empty() && symbol.len() <= 256
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Events, HostEvent};

    #[test]
    fn credential_fields_never_reach_native_notice_or_start_failure() {
        let key = concat!("fixture-", "sink-key");
        let message = format!("api_key={key} passphrase={key}");
        let error = VenueError::new(message.clone());
        assert!(
            !start_failure_line("-", Some("delegated"), &error).contains(key),
            "credential reached startup journal line"
        );
        let fields = [("passphrase", Value::from(key))];
        let notice = encode_notice(ServerNotice::Event {
            level: "warn",
            code: "fixture",
            message: &message,
            fields: NoticeFields(&fields),
        });
        assert!(
            !notice.contains(key),
            "credential reached hosted diagnostic frame"
        );
        assert!(
            error.message.contains(key),
            "live error data must stay intact"
        );
    }

    #[test]
    fn a_start_failure_names_the_first_section_not_yet_loaded() {
        use safe_cex_engine::model::Loaded;
        let loaded = |markets, tickers, balance, orders, positions| Loaded {
            markets,
            tickers,
            balance,
            orders,
            positions,
            positions_complete: false,
            orders_stale: false,
            positions_stale: false,
        };
        assert_eq!(
            first_unloaded(Loaded::default(), true, true),
            Some("markets")
        );
        assert_eq!(
            first_unloaded(loaded(true, false, false, false, false), true, true),
            Some("tickers")
        );
        // A disabled public feed never waits for tickers; a public-only engine never for the account.
        assert_eq!(
            first_unloaded(loaded(true, false, false, true, false), false, true),
            Some("balance")
        );
        assert_eq!(
            first_unloaded(loaded(true, true, true, true, false), true, true),
            Some("positions")
        );
        assert_eq!(
            first_unloaded(loaded(true, true, false, false, false), true, false),
            None
        );
        assert_eq!(
            first_unloaded(loaded(true, true, true, true, true), true, true),
            None
        );
    }

    #[test]
    fn bitget_diagnostics_journal_the_original_structured_fields_once() {
        for (level, code) in [
            ("info", "bitget.account.mode"),
            ("warn", "bitget.close.diagnostic"),
        ] {
            let encoded = std::cell::Cell::new(0);
            let fields = vec![
                ("accountMode", Value::from("uta")),
                ("requestedSize", Value::from("0.6")),
                ("nativeCode", Value::from("040757")),
                ("nativeMsg", Value::from("native\n\"msg\"")),
            ];
            let encode = |message: &str| {
                encoded.set(encoded.get() + 1);
                encode_notice(ServerNotice::Event {
                    level,
                    code,
                    message,
                    fields: NoticeFields(&fields),
                })
            };
            let line =
                bitget_journal_line("fixture-tag", level, Some(code), "native\nmessage", &encode)
                    .unwrap();
            assert_eq!(encoded.get(), 1);
            assert_eq!(
                line.lines().count(),
                1,
                "native text must remain JSON-escaped"
            );
            let value: serde_json::Value =
                serde_json::from_str(line.split_once(": ").unwrap().1).unwrap();
            assert_eq!(value["fields"]["nativeCode"], "040757");
            assert_eq!(value["fields"]["nativeMsg"], "native\n\"msg\"");
            assert_eq!(value["fields"]["requestedSize"], "0.6");
            assert_eq!(value["fields"]["accountMode"], "uta");
            assert_eq!(value["message"], "native\nmessage");
            assert_eq!(value["code"], code);
            // The bool returned by this actual journal path suppresses both old warn mirrors.
            assert!(
                bitget_journal_line(
                    "fixture-tag",
                    level,
                    Some("request.failed"),
                    "unchanged",
                    &encode
                )
                .is_none()
            );
            assert_eq!(encoded.get(), 1);
        }
    }

    #[test]
    fn bitget_diagnostics_route_once_with_or_without_a_browser_peer() {
        for attached in [false, true] {
            for (level, code) in [
                ("info", "bitget.account.mode"),
                ("warn", "bitget.close.diagnostic"),
            ] {
                let mut actor = stub_account(8192);
                let mut receiver = attached.then(|| peer(&mut actor, 1).0);
                let encodes = std::cell::Cell::new(0);
                let fields = vec![
                    ("accountMode", Value::from("uta")),
                    ("nativeMsg", Value::from("native\nmessage")),
                ];
                actor.route_log(
                    None,
                    level,
                    level == "warn",
                    |message| {
                        encodes.set(encodes.get() + 1);
                        encode_notice(ServerNotice::Event {
                            level,
                            code,
                            message,
                            fields: NoticeFields(&fields),
                        })
                    },
                    "fixture",
                    Some(code),
                );
                // One journal encoding; an attached peer gets exactly one further wire encoding.
                assert_eq!(encodes.get(), if attached { 2 } else { 1 });
                assert!(
                    !actor.mirrored.contains_key(code),
                    "no second legacy warning mirror"
                );
                if let Some(receiver) = &mut receiver {
                    let Outgoing::Text(text) = receiver.try_recv().unwrap() else {
                        panic!("event notice");
                    };
                    let json: serde_json::Value = serde_json::from_str(&text).unwrap();
                    assert_eq!(json["fields"]["accountMode"], "uta");
                    assert_eq!(json["fields"]["nativeMsg"], "native\nmessage");
                    assert!(receiver.try_recv().is_err(), "one browser event only");
                }
            }
        }
    }

    #[test]
    fn every_subscription_repair_outcome_reaches_the_journal() {
        assert!(always_journaled(Some("subscription.repaired")));
        assert!(always_journaled(Some("subscription.count")));
        assert!(!always_journaled(Some("subscription.rejected")));
        assert!(!always_journaled(None));
    }

    #[test]
    fn a_hosted_start_failure_line_names_its_kind_code_and_signing_mode() {
        let error = VenueError::new("OKX 50105: Passphrase error".to_owned())
            .kind(safe_cex_engine::ErrorKind::AuthInvalid)
            .venue_code("50105".to_owned());
        assert_eq!(
            start_failure_line("u:ab12 Main okx", Some("hosted_cosign"), &error),
            "safe-cex warn hosted.start_failed [u:ab12 Main okx]: kind=authInvalid venue_code=50105 \
             signing_mode=hosted_cosign message=\"OKX 50105: Passphrase error\""
        );
        let bare = VenueError::new("x".repeat(300));
        let line = start_failure_line("-", None, &bare);
        assert!(
            line.contains("kind=unknown venue_code=none signing_mode=unknown"),
            "{line}"
        );
        assert!(line.len() < 300, "the message is cut: {line}");
    }
    use safe_cex_engine::book::Book;
    use safe_cex_engine::{Cx, HttpRequest, Response, SocketId, TimerId};
    use std::cell::RefCell;
    use std::rc::Rc;

    struct Stub(Rc<RefCell<Vec<Command>>>);
    impl Venue for Stub {
        fn fences_command_writes() -> bool {
            true
        }
        type Pending = ();
        fn start(&mut self, _: &mut Cx<'_, ()>) {}
        fn on_open(&mut self, cx: &mut Cx<'_, ()>, socket: SocketId) {
            let command =
                u32::try_from(socket.0).expect("fixture carries a command ID in its socket slot");
            cx.done(command, "[]".into());
        }
        fn on_message(&mut self, cx: &mut Cx<'_, ()>, _: SocketId, text: &str) {
            if text == "order stream gap" {
                cx.hold_order_coverage();
                return;
            }
            if text == "auth" {
                let request = cx.request(
                    safe_cex_engine::Method::Get,
                    "https://fixture/account".into(),
                    vec![],
                    None,
                    (),
                );
                cx.tag_account_read(
                    request,
                    safe_cex_engine::CredentialSlot::Secondary,
                    safe_cex_engine::AccountReadScope::Orders,
                );
                return;
            }
            if let Some(command) = text.strip_prefix("event:") {
                let fields = match command {
                    "missing" => Vec::new(),
                    "string" => vec![("command", Value::from("2"))],
                    "boolean" => vec![("command", Value::Bool(true))],
                    "duplicate" => vec![("command", 2u32.into()), ("command", 2u32.into())],
                    value => vec![("command", Value::Num(value.parse().expect("event command")))],
                };
                cx.event(
                    Level::Warn,
                    safe_cex_engine::log::code::HISTORY_INCOMPLETE,
                    "\"é".repeat(400),
                    fields,
                );
                return;
            }
            if text == "background" {
                cx.notice(
                    Level::Warn,
                    safe_cex_engine::log::code::ROW_SKIPPED,
                    "background warning",
                );
                return;
            }
            if let Some(command) = text.strip_prefix("fail:") {
                cx.fail(command.parse().expect("failed command"), "refused");
                return;
            }
            if let Some(command) = text.strip_prefix("error:") {
                let command = command.parse().expect("error command");
                cx.command_error(command, "placement rejected");
                return;
            }
            if let Some(id) = text.strip_prefix("cancelled:") {
                cx.event(
                    Level::Error,
                    safe_cex_engine::log::code::ORDER_REJECTED,
                    "cancelled",
                    vec![
                        ("exchangeCancel", "postOnly".into()),
                        ("orderType", "limit".into()),
                        ("clientOrderId", id.into()),
                    ],
                );
                return;
            }
            if let Some(command) = text.strip_prefix("placed:") {
                let command: u32 = command.parse().expect("placed command");
                cx.done(command, format!(r#"["venue-{command}"]"#));
                return;
            }
            let command: u32 = text.parse().expect("receipt command");
            cx.command_progress(
                command,
                vec![safe_cex_engine::OrderIdentityReceipt {
                    symbol: "BTC-USD".into(),
                    kind: safe_cex_engine::OrderIdentityKind::ClientOrderId,
                    identity: format!("native-{command}"),
                }],
            );
        }
        fn on_close(&mut self, _: &mut Cx<'_, ()>, _: SocketId, _: u16) {}
        fn on_response(&mut self, _: &mut Cx<'_, ()>, _: (), _: Response<'_>) {}
        fn account_auth_outcome(
            &self,
            _: &(),
            _: &Response<'_>,
            _: f64,
            _store: &safe_cex_engine::Store,
        ) -> Option<safe_cex_engine::AuthOutcome> {
            Some(safe_cex_engine::AuthOutcome::Rejected)
        }
        fn on_request_failed(&mut self, _: &mut Cx<'_, ()>, _: (), _: &str) {}
        fn on_timer(&mut self, _: &mut Cx<'_, ()>, _: TimerId) {}
        fn on_command(&mut self, cx: &mut Cx<'_, ()>, command: Command) {
            if matches!(&command, Command::FetchLeverage {symbol, ..} if symbol == "fatal") {
                cx.send(
                    SocketId(safe_cex_engine::resource_ids::MAX_RESOURCE_ID + 1),
                    ControlFrame::subscription("unsafe"),
                );
                return;
            }
            if matches!(&command, Command::CancelSymbolOrders { .. }) {
                cx.request(
                    safe_cex_engine::Method::Post,
                    "https://fixture/cancel".into(),
                    vec![],
                    None,
                    (),
                );
            }
            self.0.borrow_mut().push(command);
        }
        fn book(&self, _: &str) -> Option<&Book> {
            None
        }
        fn books(&self) -> Box<dyn Iterator<Item = (&str, &Book)> + '_> {
            Box::new(std::iter::empty())
        }
    }
    /// AGT-196 review A (5f75821a55): Coinbase answers a repeated client id
    /// with the existing order's id, so its accounts never claim a caller-id
    /// placement; other venues do.
    #[cfg(feature = "venues")]
    #[tokio::test(flavor = "current_thread")]
    async fn coinbase_accounts_never_claim_caller_id_placements() {
        tokio::task::LocalSet::new()
            .run_until(async {
                for (venue, idempotent) in
                    [("coinbase", true), ("coinbasespot", true), ("bybit", false)]
                {
                    let options = serde_json::json!({"publicDataOnly": true}).to_string();
                    let (handle, task) = spawn_venue_account(
                        venue,
                        &options,
                        NoTransport,
                        None,
                        ServerConfig::default(),
                    )
                    .unwrap();
                    assert_eq!(
                        crate::own_placements::lock(&handle.placements).idempotent_client_ids(),
                        idempotent,
                        "{venue}"
                    );
                    handle.dispose();
                    task.await.unwrap().unwrap();
                }
            })
            .await;
    }

    #[cfg(feature = "venues")]
    #[tokio::test(flavor = "current_thread")]
    async fn hosted_constructor_supplies_display_metadata_and_user_tuning() {
        tokio::task::LocalSet::new().run_until(async {
            for (venue, tuning, expected) in [("bybit", false, true), ("bybit", true, true), ("bingx", false, false), ("bingx", true, true)] {
                let options = serde_json::json!({"publicDataOnly":true,"tuning":{"calculateUpnlFromRealtimeLastPrice":tuning}}).to_string();
                let (handle, task) = spawn_venue_account(venue, &options, NoTransport, None, ServerConfig::default()).unwrap();
                handle.configure_store_frames("account-1", venue);
                assert_eq!(handle.store_inputs.lock().unwrap().calculate_upnl_from_last, expected, "{venue}/{tuning}");
                handle.dispose();
                task.await.unwrap().unwrap();
            }
        }).await;
    }

    struct NoTransport;
    impl Transport for NoTransport {
        fn connect(&self, _: SocketId, _: String, _: Events) -> mpsc::UnboundedSender<String> {
            mpsc::unbounded_channel().0
        }
        fn request(&self, _: HttpRequest, _: Events) {}
    }

    fn event_actor(
        max_frame_bytes: usize,
    ) -> (Account<Stub, NoTransport>, Vec<mpsc::Receiver<Outgoing>>) {
        event_actor_with(max_frame_bytes, NoTransport)
    }

    fn event_actor_with<T: Transport>(
        max_frame_bytes: usize,
        transport: T,
    ) -> (Account<Stub, T>, Vec<mpsc::Receiver<Outgoing>>) {
        let mut actor = Account::new(
            Host::new(
                safe_cex_engine::test_support::seeded_engine(Stub(Rc::default())),
                transport,
            ),
            ServerConfig {
                max_frame_bytes,
                ..ServerConfig::default()
            },
        );
        let mut receivers = Vec::new();
        for client in [1, 2] {
            let (outgoing, receiver) = mpsc::channel(8);
            let (cancel, _) = watch::channel(false);
            actor.peers.insert(
                client,
                Peer {
                    outgoing,
                    cancel,
                    books: HashSet::new(),
                    candles: HashSet::new(),
                    tickers: None,
                    account_auth: false,
                },
            );
            receivers.push(receiver);
            actor.command(
                client,
                Command::FetchLeverage {
                    command: 77,
                    symbol: "BTC-USD".into(),
                },
            );
        }
        (actor, receivers)
    }

    fn emit_event(actor: &mut Account<Stub, NoTransport>, text: &str) {
        actor.host.engine.handle(
            1.,
            Event::WsMessage {
                socket: SocketId(0),
                text,
            },
        );
        actor.execute();
    }

    fn receive_notice(receiver: &mut mpsc::Receiver<Outgoing>) -> serde_json::Value {
        let Ok(Outgoing::Text(message)) = receiver.try_recv() else {
            panic!("expected a text notice");
        };
        serde_json::from_str(&message).unwrap()
    }

    #[test]
    fn native_store_inputs_flush_without_a_venue_update_or_text_side_channel() {
        let (mut actor, mut receivers) = event_actor(1_000_000);
        actor
            .store_inputs
            .lock()
            .unwrap()
            .configure("acct", "bybit");
        // Discard command fixture setup notices, then flush the initial sections.
        for rx in &mut receivers {
            while rx.try_recv().is_ok() {}
        }
        actor.flush();
        for rx in &mut receivers {
            let Ok(Outgoing::Frame(frame)) = rx.try_recv() else {
                panic!("native frame");
            };
            let kinds: Vec<_> = safe_cex_engine::wire::sections(&frame)
                .map(|(k, _)| k)
                .collect();
            for kind in 26..=32 {
                assert!(kinds.contains(&kind), "missing {kind}");
            }
        }
        actor
            .store_inputs
            .lock()
            .unwrap()
            .balance_info(&serde_json::json!({"tier":"pro"}));
        actor.flush();
        for rx in &mut receivers {
            let Ok(Outgoing::Frame(frame)) = rx.try_recv() else {
                panic!("native metadata frame");
            };
            let (_, bytes) = safe_cex_engine::wire::sections(&frame)
                .find(|(k, _)| *k == 32)
                .unwrap();
            let info = safe_cex_store_frames::decode_section(bytes).unwrap();
            assert!(info.get("tier").unwrap().as_str() == Some("pro"));
            assert!(rx.try_recv().is_err(), "no store side channel");
        }
    }

    #[test]
    fn command_events_translate_overlapping_external_ids_before_done_without_broadcasting() {
        let (mut actor, mut receivers) = event_actor(4096);
        actor.host.engine.handle(
            1.,
            Event::WsMessage {
                socket: SocketId(0),
                text: "event:1",
            },
        );
        actor.host.engine.handle(
            1.,
            Event::WsOpened {
                socket: SocketId(1),
            },
        );
        actor.execute();
        let event = receive_notice(&mut receivers[0]);
        assert_eq!(event["code"], "history.incomplete");
        assert_eq!(event["fields"]["command"].as_f64(), Some(77.0));
        let done = receive_notice(&mut receivers[0]);
        assert_eq!(done["type"], "done");
        assert_eq!(done["command"], 77);
        assert!(receivers[1].try_recv().is_err());
        assert!(receivers[0].try_recv().is_err());
        emit_event(&mut actor, "event:2");
        assert_eq!(
            receive_notice(&mut receivers[1])["fields"]["command"].as_f64(),
            Some(77.0)
        );
        assert!(receivers[0].try_recv().is_err());
    }

    #[tokio::test]
    async fn terminal_engine_failure_settles_pending_commands_and_late_joins_without_frames() {
        struct Recorded(Rc<RefCell<Vec<safe_cex_engine::Method>>>);
        impl Transport for Recorded {
            fn connect(&self, _: SocketId, _: String, _: Events) -> mpsc::UnboundedSender<String> {
                panic!("no new sockets")
            }
            fn request(&self, request: HttpRequest, _: Events) {
                self.0.borrow_mut().push(request.method);
            }
        }
        let sent = Rc::new(RefCell::new(Vec::new()));
        let (mut actor, mut receivers) = event_actor_with(4096, Recorded(sent.clone()));
        // A real physical POST precedes the resource fault. The failure must
        // retain Unknown even though the next action batch never leaves Rust.
        actor.command(
            1,
            Command::CancelSymbolOrders {
                command: 88,
                symbol: "BTC-USD".into(),
            },
        );
        actor.execute();
        assert_eq!(*sent.borrow(), [safe_cex_engine::Method::Post]);
        let timer = tokio::spawn(std::future::pending::<()>());
        actor.host.timers.insert(TimerId(80), timer.abort_handle());
        let signing = tokio::spawn(std::future::pending::<()>());
        actor.host.signing_tasks.insert(
            safe_cex_engine::RequestId(81),
            crate::managed_http::Task(signing.abort_handle()),
        );
        let (outgoing, mut socket) = mpsc::unbounded_channel();
        actor.host.sockets.insert(SocketId(82), outgoing);
        let events = actor.host.event_sender();
        // The next callback queues an invalid resource after the POST has
        // physically left. The common engine guard must withhold its batch.
        actor.host.engine.handle(
            1.,
            Event::Command(Command::FetchLeverage {
                command: 99,
                symbol: "fatal".into(),
            }),
        );
        actor.execute();
        assert!(actor.host.engine.failed());
        assert!(events.is_closed());
        assert!(
            actor.host.timers.is_empty()
                && actor.host.signing_tasks.is_empty()
                && actor.host.sockets.is_empty()
        );
        assert!(timer.await.unwrap_err().is_cancelled());
        assert!(signing.await.unwrap_err().is_cancelled());
        assert!(socket.recv().await.is_none());
        for (index, receiver) in receivers.iter_mut().enumerate() {
            let first = receive_notice(receiver);
            assert_eq!(first["type"], "startupFailed");
            assert_eq!(first["detail"]["kind"], "internal");
            assert_eq!(first["detail"]["outcome"], "unknown");
            let expected = if index == 0 { vec![77, 88] } else { vec![77] };
            let mut commands = Vec::new();
            for _ in &expected {
                let done = receive_notice(receiver);
                assert_eq!(done["type"], "done");
                assert_eq!(done["detail"]["kind"], "internal");
                assert_eq!(done["detail"]["outcome"], "unknown");
                commands.push(done["command"].as_u64().unwrap());
            }
            commands.sort();
            assert_eq!(commands, expected);
            assert!(receiver.try_recv().is_err());
        }
        assert!(actor.pending.is_empty());
        actor.execute();
        actor.flush();
        actor.host.dispatch(HostEvent::Timer(TimerId(80)));
        assert!(
            receivers
                .iter_mut()
                .all(|receiver| receiver.try_recv().is_err())
        );
        let (outgoing, mut messages) = mpsc::channel(4);
        actor
            .join(7, outgoing, watch::channel(false).0, false)
            .unwrap();
        let failure = receive_notice(&mut messages);
        assert_eq!(failure["type"], "startupFailed");
        assert!(
            messages.try_recv().is_err(),
            "dead engine cannot generate a snapshot"
        );
        actor.command(
            7,
            Command::FetchLeverage {
                command: 55,
                symbol: "BTC-USD".into(),
            },
        );
        let done = receive_notice(&mut messages);
        assert_eq!(done["type"], "done");
        assert_eq!(done["command"], 55);
        assert_eq!(done["detail"]["outcome"], "unknown");
        assert!(actor.pending.is_empty());
        assert_eq!(*sent.borrow(), [safe_cex_engine::Method::Post]);
    }

    // TEAL-1190: a chase re-prices after its own post-only bounce, so clients hear of it as
    // info; the same cancel of an order a user placed stays an error.
    #[test]
    fn an_exchange_cancel_of_an_algos_order_is_info() {
        let (mut actor, mut receivers) = event_actor(4096);
        while receivers[0].try_recv().is_ok() {}
        let mut place = |command, managed: bool| {
            let placed = Command::PlaceOrders {
                command,
                orders: Vec::new(),
            };
            if managed {
                super::managed(&actor.managed_orders).manage(1, &placed);
            }
            actor.command(1, placed);
            let internal = actor.next_command;
            let mut heard = Vec::new();
            for text in [internal.to_string(), format!("cancelled:native-{internal}")] {
                let now = (actor.host.clock)();
                actor.host.engine.handle(
                    now,
                    Event::WsMessage {
                        socket: SocketId(1),
                        text: &text,
                    },
                );
                actor.execute();
            }
            while let Ok(Outgoing::Text(text)) = receivers[0].try_recv() {
                heard.push(serde_json::from_str::<serde_json::Value>(&text).unwrap());
            }
            let event = heard.iter().find(|notice| notice["type"] == "event");
            event.expect("the event is still sent")["level"].clone()
        };
        assert_eq!(place(71, true), "info");
        assert_eq!(place(72, false), "error");
    }

    // TEAL-872: a command taken off the account's queue after its authority ended is answered
    // notSent under its own id and never reaches the engine; one whose authority holds is
    // handled, its authority registered for the requests it owns.
    #[test]
    fn a_command_taken_after_its_authority_ended_is_not_sent() {
        let (mut actor, mut receivers) = event_actor(4096);
        while receivers[0].try_recv().is_ok() {}
        let handled =
            |actor: &Account<Stub, NoTransport>| actor.host.engine.venue().0.borrow().len();
        let (before, waiting) = (handled(&actor), actor.pending.len());
        actor.command_guarded(
            1,
            Command::FetchLeverage {
                command: 81,
                symbol: "BTC-USD".into(),
            },
            Some({
                let revoked = safe_cex_engine::test_support::Revocable::default();
                assert!(revoked.revoke());
                revoked.authority()
            }),
            None,
        );
        let done = receive_notice(&mut receivers[0]);
        assert_eq!(done["type"], "done");
        assert_eq!(done["command"], 81);
        assert_eq!(done["detail"]["outcome"], "notSent");
        assert_eq!(handled(&actor), before, "never handled");
        assert_eq!(actor.pending.len(), waiting, "nothing waits on it");

        actor.command_guarded(
            1,
            Command::FetchLeverage {
                command: 82,
                symbol: "BTC-USD".into(),
            },
            Some(safe_cex_engine::test_support::Revocable::default().authority()),
            None,
        );
        assert_eq!(handled(&actor), before + 1, "control: handled");
        let internal = *actor
            .pending
            .iter()
            .find(|(_, pending)| pending.original == 82)
            .unwrap()
            .0;
        assert!(
            actor.host.engine.has_command_authority(internal),
            "the engine checks it before each signature and IO handoff"
        );
    }

    /// TEAL-872 (Codex r1 6): a command's authority goes when it ends, done, failed, or drained
    /// by a fatal engine fault, so no guard a finished command could still take is left behind.
    #[test]
    fn a_commands_authority_goes_when_it_ends() {
        for end in ["done", "failed", "fatal"] {
            let (mut actor, mut receivers) = event_actor(4096);
            while receivers[0].try_recv().is_ok() {}
            actor.command_guarded(
                1,
                Command::FetchLeverage {
                    command: 84,
                    symbol: "BTC-USD".into(),
                },
                Some(safe_cex_engine::test_support::Revocable::default().authority()),
                None,
            );
            let internal = *actor
                .pending
                .iter()
                .find(|(_, pending)| pending.original == 84)
                .unwrap()
                .0;
            assert!(actor.host.engine.has_command_authority(internal));
            match end {
                "done" => {
                    actor.host.engine.handle(
                        1.,
                        Event::WsOpened {
                            socket: SocketId(u64::from(internal)),
                        },
                    );
                    actor.execute();
                }
                "failed" => emit_event(&mut actor, &format!("fail:{internal}")),
                _ => {
                    actor.command(
                        1,
                        Command::FetchLeverage {
                            command: 85,
                            symbol: "fatal".into(),
                        },
                    );
                    actor.execute();
                    assert!(actor.host.terminal.is_some(), "the engine faulted");
                }
            }
            assert!(
                !actor.pending.values().any(|pending| pending.original == 84),
                "{end}: it ended"
            );
            assert!(
                !actor.host.engine.has_command_authority(internal),
                "{end}: its authority went with it"
            );
        }
    }

    #[tokio::test]
    async fn terminal_failure_during_join_drain_withholds_the_saved_snapshot() {
        let (mut actor, _) = event_actor(4096);
        actor.host.engine.handle(
            1.,
            Event::Command(Command::FetchLeverage {
                command: 99,
                symbol: "fatal".into(),
            }),
        );
        assert!(
            !actor.host.engine.failed(),
            "fault is still queued before join"
        );
        let (outgoing, mut messages) = mpsc::channel(4);
        actor
            .join(7, outgoing, watch::channel(false).0, false)
            .unwrap();
        assert!(actor.host.engine.failed());
        assert_eq!(receive_notice(&mut messages)["type"], "startupFailed");
        assert!(
            messages.try_recv().is_err(),
            "a saved pre-failure frame cannot escape after drain fails"
        );
    }

    #[test]
    fn command_events_suppress_malformed_unowned_and_disconnected_ids() {
        let (mut actor, mut receivers) = event_actor(4096);
        for text in [
            "event:string",
            "event:boolean",
            "event:duplicate",
            "event:missing",
            "event:1.5",
            "event:-1",
            "event:4294967296",
            "event:NaN",
            "event:inf",
            "event:999",
        ] {
            emit_event(&mut actor, text);
            assert!(receivers[0].try_recv().is_err(), "{text}");
            assert!(receivers[1].try_recv().is_err(), "{text}");
        }
        actor.host.engine.handle(
            1.,
            Event::WsOpened {
                socket: SocketId(1),
            },
        );
        actor.execute();
        receive_notice(&mut receivers[0]);
        emit_event(&mut actor, "event:1");
        assert!(receivers[0].try_recv().is_err());
        assert!(receivers[1].try_recv().is_err());
        actor.leave(2);
        emit_event(&mut actor, "event:2");
        assert!(
            receivers[0].try_recv().is_err(),
            "departed diagnostics cannot migrate"
        );
        emit_event(&mut actor, "background");
        assert_eq!(receive_notice(&mut receivers[0])["code"], "row.skipped");
    }

    #[test]
    fn command_event_diagnostics_remain_bounded_without_disconnect_or_owner_leak() {
        let (mut actor, mut receivers) = event_actor(180);
        emit_event(&mut actor, "event:1");
        let Ok(Outgoing::Text(message)) = receivers[0].try_recv() else {
            panic!("bounded event");
        };
        assert!(message.len() <= 180);
        let event: serde_json::Value = serde_json::from_str(&message).unwrap();
        assert_eq!(event["fields"]["command"].as_f64(), Some(77.0));
        assert_eq!(event["code"], "history.incomplete");
        assert!(event["message"].as_str().unwrap().starts_with("\"é"));
        assert!(receivers[1].try_recv().is_err());
        assert_eq!(actor.peers.len(), 2);
        assert_eq!(actor.pending.len(), 2);
    }

    #[test]
    fn credential_evidence_reaches_all_account_peers_without_command_ownership_or_cross_account_leaks()
     {
        let mut actors = Vec::new();
        let mut receivers = Vec::new();
        for _ in 0..2 {
            let mut actor = Account::new(
                Host::new(
                    safe_cex_engine::test_support::seeded_engine(Stub(Rc::new(RefCell::new(
                        Vec::new(),
                    )))),
                    NoTransport,
                ),
                ServerConfig::default(),
            );
            let mut peers = Vec::new();
            for client in [1, 2] {
                let (outgoing, receiver) = mpsc::channel(8);
                let (cancel, _) = watch::channel(false);
                actor.peers.insert(
                    client,
                    Peer {
                        outgoing,
                        cancel,
                        books: HashSet::new(),
                        candles: HashSet::new(),
                        tickers: None,
                        // Client 2 is a v1 client that never offered the notice.
                        account_auth: client == 1,
                    },
                );
                peers.push(receiver);
            }
            receivers.push(peers);
            actors.push(actor);
        }
        actors[0].host.engine.handle(
            0.,
            Event::WsMessage {
                socket: SocketId(0),
                text: "auth",
            },
        );
        actors[0].host.engine.handle(
            1.,
            Event::HttpResponse {
                request: safe_cex_engine::RequestId(1),
                response: Response {
                    status: 401,
                    headers: "",
                    body: "{}",
                },
            },
        );
        actors[0].execute();
        let Ok(Outgoing::Text(message)) = receivers[0][0].try_recv() else {
            panic!("account auth notice")
        };
        assert_eq!(
            message.as_ref(),
            r#"{"type":"accountAuth","credential":"secondary","scope":"orders","outcome":"rejected"}"#
        );
        for peer in &mut receivers[0] {
            assert!(
                peer.try_recv().is_err(),
                "only opted-in peers receive it, once"
            );
        }
        for peer in &mut receivers[1] {
            assert!(peer.try_recv().is_err());
        }
        assert!(actors.iter().all(|actor| actor.pending.is_empty()));
    }

    #[test]
    fn command_errors_keep_original_client_id_and_cannot_leak_after_completion() {
        let mut actor = Account::new(
            Host::new(
                safe_cex_engine::test_support::seeded_engine(Stub(Rc::new(RefCell::new(
                    Vec::new(),
                )))),
                NoTransport,
            ),
            ServerConfig::default(),
        );
        let mut receivers = Vec::new();
        for client in [1, 2] {
            let (outgoing, receiver) = mpsc::channel(8);
            let (cancel, _) = watch::channel(false);
            actor.peers.insert(
                client,
                Peer {
                    outgoing,
                    cancel,
                    books: HashSet::new(),
                    candles: HashSet::new(),
                    tickers: None,
                    account_auth: false,
                },
            );
            receivers.push(receiver);
            actor.command(
                client,
                Command::FetchLeverage {
                    command: 77,
                    symbol: "BTC-USD".into(),
                },
            );
        }
        actor.host.engine.handle(
            1.,
            Event::WsMessage {
                socket: SocketId(0),
                text: "error:1",
            },
        );
        actor.host.engine.handle(
            1.,
            Event::WsOpened {
                socket: SocketId(1),
            },
        );
        actor.execute();
        let Ok(Outgoing::Text(message)) = receivers[0].try_recv() else {
            panic!("command error")
        };
        assert_eq!(
            message.as_ref(),
            r#"{"type":"commandError","command":77,"message":"placement rejected"}"#
        );
        let Ok(Outgoing::Text(done)) = receivers[0].try_recv() else {
            panic!("command done")
        };
        assert_eq!(
            done.as_ref(),
            r#"{"type":"done","command":77,"result":"[]"}"#
        );
        assert!(receivers[1].try_recv().is_err());
        assert_eq!(actor.pending.len(), 1);
        actor.host.engine.handle(
            2.,
            Event::WsMessage {
                socket: SocketId(0),
                text: "error:1",
            },
        );
        actor.execute();
        assert!(receivers[0].try_recv().is_err());
        assert!(receivers[1].try_recv().is_err());
    }

    /// AGT-196: placement dispatch receipts and completion ids are recorded as
    /// this account's own orders; other commands' receipts are not. Amends are
    /// covered in `server_ledger_tests.rs`.
    #[test]
    fn placements_record_their_receipts_and_result_ids_only() {
        let commands = Rc::new(RefCell::new(Vec::new()));
        let mut actor = Account::new(
            Host::new(
                safe_cex_engine::test_support::seeded_engine(Stub(commands.clone())),
                NoTransport,
            ),
            ServerConfig::default(),
        );
        let (outgoing, _receiver) = mpsc::channel(8);
        let (cancel, _) = watch::channel(false);
        actor.peers.insert(
            1,
            Peer {
                outgoing,
                cancel,
                books: HashSet::new(),
                candles: HashSet::new(),
                tickers: None,
                account_auth: false,
            },
        );
        let order = serde_json::from_value(serde_json::json!({
            "symbol": "BTC-USD", "type": "limit", "side": "buy", "amount": 1.0, "price": 1.0
        }))
        .unwrap();
        actor.command(
            1,
            Command::PlaceOrders {
                command: 40,
                orders: vec![order],
            },
        );
        actor.command(
            1,
            Command::FetchLeverage {
                command: 41,
                symbol: "BTC-USD".into(),
            },
        );
        actor.execute();
        assert!(
            commands
                .borrow()
                .iter()
                .any(|command| matches!(command, Command::PlaceOrders { command: 1, .. })),
            "the placement reached the venue as internal command 1: {:?}",
            commands.borrow()
        );
        let placements = actor.placements.clone();
        let reply = |actor: &mut Account<_, _>, text: &str| {
            actor.host.engine.handle(
                1.,
                Event::WsMessage {
                    socket: SocketId(0),
                    text,
                },
            );
            actor.execute();
        };
        for text in ["1", "2", "placed:1"] {
            reply(&mut actor, text);
        }
        let placements = crate::own_placements::lock(&placements);
        assert!(placements.placed("BTC-USD", "native-1"), "dispatch receipt");
        assert!(placements.placed("BTC-USD", "venue-1"), "completion id");
        assert!(
            !placements.placed("BTC-USD", "native-2"),
            "a read's receipt is not a placement"
        );
    }

    #[test]
    fn command_receipts_keep_owner_mapping_until_done_and_never_reach_other_peers() {
        let commands = Rc::new(RefCell::new(Vec::new()));
        let mut actor = Account::new(
            Host::new(
                safe_cex_engine::test_support::seeded_engine(Stub(commands)),
                NoTransport,
            ),
            ServerConfig::default(),
        );
        let mut receivers = Vec::new();
        for client in [1, 2] {
            let (outgoing, receiver) = mpsc::channel(8);
            let (cancel, _) = watch::channel(false);
            actor.peers.insert(
                client,
                Peer {
                    outgoing,
                    cancel,
                    books: HashSet::new(),
                    candles: HashSet::new(),
                    tickers: None,
                    account_auth: false,
                },
            );
            receivers.push(receiver);
            actor.command(
                client,
                Command::FetchLeverage {
                    command: 77,
                    symbol: "BTC-USD".into(),
                },
            );
        }
        assert_eq!(actor.pending.len(), 2);
        for _ in 0..2 {
            actor.host.engine.handle(
                1.,
                Event::WsMessage {
                    socket: SocketId(0),
                    text: "1",
                },
            );
            actor.execute();
            let Ok(Outgoing::Text(message)) = receivers[0].try_recv() else {
                panic!("receipt")
            };
            assert_eq!(
                message.as_ref(),
                r#"{"type":"commandProgress","command":77,"receipts":[{"symbol":"BTC-USD","kind":"clientOrderId","identity":"native-1"}]}"#
            );
            assert!(receivers[1].try_recv().is_err());
            assert_eq!(actor.pending.len(), 2, "progress must not complete routing");
        }
        actor.leave(1);
        assert_eq!(actor.pending.get(&1).unwrap().client, None);
        actor.host.engine.handle(
            2.,
            Event::WsMessage {
                socket: SocketId(0),
                text: "1",
            },
        );
        actor.execute();
        assert!(
            receivers[1].try_recv().is_err(),
            "departed owner's identity cannot migrate"
        );
        actor.host.engine.handle(
            2.,
            Event::WsMessage {
                socket: SocketId(0),
                text: "2",
            },
        );
        actor.execute();
        let Ok(Outgoing::Text(message)) = receivers[1].try_recv() else {
            panic!("second owner receipt")
        };
        assert!(message.contains("native-2"));
        actor.host.engine.handle(
            3.,
            Event::WsOpened {
                socket: SocketId(2),
            },
        );
        actor.execute();
        let Ok(Outgoing::Text(message)) = receivers[1].try_recv() else {
            panic!("done")
        };
        assert_eq!(
            message.as_ref(),
            r#"{"type":"done","command":77,"result":"[]"}"#
        );
        assert!(!actor.pending.contains_key(&2));
        actor.host.engine.handle(
            4.,
            Event::WsMessage {
                socket: SocketId(0),
                text: "2",
            },
        );
        actor.execute();
        assert!(
            receivers[1].try_recv().is_err(),
            "completion closes receipt routing"
        );
    }

    #[tokio::test]
    async fn full_peer_queue_cancels_and_releases_interest_without_dropping_a_delta() {
        let commands = Rc::new(RefCell::new(Vec::new()));
        let mut actor = Account::new(
            Host::new(
                safe_cex_engine::test_support::seeded_engine(Stub(commands.clone())),
                NoTransport,
            ),
            ServerConfig::default(),
        );
        let (outgoing, mut frames) = mpsc::channel(1);
        let (cancel, canceled) = watch::channel(false);
        actor.peers.insert(
            1,
            Peer {
                outgoing,
                cancel,
                books: HashSet::new(),
                candles: HashSet::new(),
                tickers: None,
                account_auth: false,
            },
        );
        actor.command(
            1,
            Command::SubscribeOrderBook {
                symbol: "BTCUSDT".into(),
            },
        );
        actor.broadcast(Outgoing::Frame(vec![1].into()));
        actor.broadcast(Outgoing::Frame(vec![2].into()));
        assert!(
            *canceled.borrow(),
            "slow peer must reconnect and resnapshot"
        );
        assert!(actor.peers.is_empty() && actor.books.is_empty());
        assert!(
            matches!(frames.recv().await, Some(Outgoing::Frame(frame)) if frame.as_ref() == [1])
        );
        assert!(
            frames.recv().await.is_none(),
            "never resume with a skipped delta"
        );
        assert!(matches!(
            commands.borrow().last(),
            Some(Command::UnsubscribeOrderBook { .. })
        ));
    }

    fn sectioned_frame(payloads: &[usize]) -> Vec<u8> {
        let names: Vec<String> = (0..payloads.len()).map(|i| format!("symbol-{i}")).collect();
        let mut w = safe_cex_engine::wire::FrameWriter::new(Vec::new(), 7.0);
        for (i, bytes) in payloads.iter().enumerate() {
            w.begin(100 + i as u16);
            let name = w.string(&names[i]);
            w.u32(name);
            w.f64s(std::iter::repeat_n(i as f64, bytes / 8));
            w.end();
        }
        w.finish()
    }

    fn sections_of(frames: &[&[u8]]) -> Vec<(u16, Vec<u8>)> {
        frames
            .iter()
            .flat_map(|frame| safe_cex_engine::wire::sections(frame))
            .filter(|(kind, _)| *kind != safe_cex_engine::wire::section::STRINGS)
            .map(|(kind, payload)| (kind, payload.to_vec()))
            .collect()
    }

    #[test]
    fn oversized_frames_split_into_ordered_segments_sharing_the_string_table() {
        let frame = sectioned_frame(&[400, 400, 400, 400]);
        let max = frame.len() / 2;
        let segments = segment_frame(&frame, max).expect("every section fits alone");
        assert!(segments.len() >= 2);
        let strings = safe_cex_engine::wire::sections(&frame)
            .find(|(kind, _)| *kind == safe_cex_engine::wire::section::STRINGS)
            .unwrap()
            .1;
        for segment in &segments {
            assert!(segment.len() <= max);
            assert_eq!(segment[..4], frame[..4]);
            assert_eq!(
                segment[8..16],
                frame[8..16],
                "segments keep the frame clock"
            );
            assert_eq!(
                safe_cex_engine::wire::sections(segment)
                    .find(|(kind, _)| *kind == safe_cex_engine::wire::section::STRINGS)
                    .unwrap()
                    .1,
                strings
            );
        }
        let parts: Vec<&[u8]> = segments.iter().map(|s| s.as_ref()).collect();
        assert_eq!(sections_of(&parts), sections_of(&[&frame]));
        let one_section = sectioned_frame(&[4000]);
        assert!(segment_frame(&one_section, one_section.len() - 1).is_none());
        assert!(
            segment_frame(&frame[..frame.len() - 1], max).is_none(),
            "malformed"
        );
    }

    fn kinded_frame(sections: &[(u16, usize)]) -> Vec<u8> {
        let mut w = safe_cex_engine::wire::FrameWriter::new(Vec::new(), 3.0);
        for (kind, bytes) in sections {
            w.begin(*kind);
            let name = w.string("BTC");
            w.u32(name);
            w.f64s(std::iter::repeat_n(1.0, bytes / 8));
            w.end();
        }
        w.finish()
    }

    #[test]
    fn segments_keep_dependent_sections_with_their_parent_and_status_last() {
        use safe_cex_engine::wire::section::*;
        let frame = kinded_frame(&[
            (STATUS, 64),
            (SETTINGS, 64),
            (MARKETS, 400),
            (PREDICTION_MARKETS, 300),
            (INSTRUMENT_CLASSIFICATIONS, 300),
            (TICKERS, 400),
            (POSITIONS, 400),
            (POSITION_GREEKS, 300),
            (PREDICTION_HOLDINGS, 300),
            (BOOK, 400),
        ]);
        let segments = segment_frame(&frame, 1_300).expect("units fit");
        assert!(segments.len() >= 3);
        let kinds: Vec<Vec<u16>> = segments
            .iter()
            .map(|segment| {
                safe_cex_engine::wire::sections(segment)
                    .map(|(kind, _)| kind)
                    .filter(|kind| *kind != STRINGS)
                    .collect()
            })
            .collect();
        let segment_of = |wanted: u16| kinds.iter().position(|k| k.contains(&wanted)).unwrap();
        for (parent, child) in [
            (MARKETS, PREDICTION_MARKETS),
            (MARKETS, INSTRUMENT_CLASSIFICATIONS),
            (POSITIONS, POSITION_GREEKS),
            (POSITIONS, PREDICTION_HOLDINGS),
        ] {
            assert_eq!(
                segment_of(parent),
                segment_of(child),
                "{child} stays with {parent}"
            );
        }
        assert_eq!(
            segment_of(STATUS),
            kinds.len() - 1,
            "loaded flags follow their data"
        );
        assert_eq!(
            segment_of(SETTINGS),
            segment_of(STATUS),
            "settings read the hedge flag"
        );
        // A unit larger than the limit, or a dependent without its parent, cannot be split.
        assert!(segment_frame(&frame, 1_000).is_none());
        let orphan = kinded_frame(&[(TICKERS, 400), (POSITION_GREEKS, 400), (BOOK, 400)]);
        assert!(segment_frame(&orphan, 900).is_none());
    }

    /// TEAL-1258, TEAL-992: the symbols a list misses or is stale for follow the STATUS they narrow.
    #[test]
    fn segments_keep_named_symbols_with_their_status() {
        use safe_cex_engine::wire::section::*;
        let frame = kinded_frame(&[
            (STATUS, 64),
            (ORDERS_STALE_SYMBOLS, 16),
            (POSITIONS_COMPLETE_EXCEPT, 16),
            (ORDERS, 400),
            (POSITIONS, 400),
            (BOOK, 400),
        ]);
        let segments = segment_frame(&frame, 900).expect("units fit");
        assert!(segments.len() >= 2);
        let kinds: Vec<u16> = safe_cex_engine::wire::sections(segments.last().unwrap())
            .map(|(kind, _)| kind)
            .collect();
        let status = kinds.iter().position(|kind| *kind == STATUS).unwrap();
        assert_eq!(
            kinds[status + 1..=status + 2],
            [ORDERS_STALE_SYMBOLS, POSITIONS_COMPLETE_EXCEPT]
        );
    }

    /// Codex on #4068 at 435edbcd: a segment carrying a replacement POSITIONS table
    /// before its STATUS showed that table under the previous population's proof.
    #[test]
    fn segments_commit_a_positions_table_with_its_completeness() {
        use safe_cex_engine::{Store, ingest, wire::FrameWriter, wire::section};
        let write = |source: &mut Store, display: usize| {
            let pending = source.take_pending();
            let mut w = FrameWriter::new(Vec::new(), 5.0);
            source.write(&pending, &mut w);
            // Display data written after the account sections, as candles are.
            w.begin(section::CANDLES);
            w.f64s(std::iter::repeat_n(1.0, display / 8));
            w.end();
            w.finish()
        };
        let mut checked = 0;
        // false: an unreadable leg withholds proof; true: a healthy update keeps it.
        for complete in [false, true] {
            let mut source = Store::default();
            source.set_positions(vec![]);
            source.reconcile_positions(true);
            let snapshot = write(&mut source, 0);
            source.set_positions(vec![]);
            source.reconcile_positions(complete);
            let frame = write(&mut source, 800);
            for max in (200..frame.len()).step_by(8) {
                let Some(segments) = segment_frame(&frame, max) else {
                    continue;
                };
                if segments.len() < 2 {
                    continue;
                }
                let mut receiver = Store::default();
                let mut state = ingest::IngestState::default();
                let parsed = ingest::parse(&snapshot).unwrap();
                ingest::apply(&mut receiver, &mut state, &parsed, true).unwrap();
                assert!(receiver.positions_complete());
                let mut replaced = false;
                for (index, segment) in segments.iter().enumerate() {
                    let parsed = ingest::parse(segment).unwrap();
                    ingest::apply(&mut receiver, &mut state, &parsed, false).unwrap();
                    replaced |= safe_cex_engine::wire::sections(segment)
                        .any(|(kind, _)| kind == section::POSITIONS);
                    assert_eq!(
                        receiver.positions_complete(),
                        !replaced || complete,
                        "complete={complete}: segment {index} of {} at {max} bytes",
                        segments.len()
                    );
                }
                assert!(replaced);
                checked += 1;
            }
        }
        assert!(checked > 0, "some limit splits the frame");
    }

    /// H6 (codex-hcmq3f): a segment carrying ORDERS without ORDERS_READ would
    /// reach a page before the cover that says how fresh its rows are.
    #[test]
    fn orders_never_segment_apart_from_their_read_cover() {
        use safe_cex_engine::wire::section::*;
        let frame = kinded_frame(&[
            (TICKERS, 400),
            (ORDERS, 400),
            (ORDERS_READ, 8),
            (ORDERS_READ_TOKEN, 16),
            (BOOK, 400),
        ]);
        // Every limit that splits the frame, including those whose boundary
        // would fall between ORDERS and its cover.
        let mut split = 0;
        for max in (400..frame.len()).step_by(8) {
            let Some(segments) = segment_frame(&frame, max) else {
                continue;
            };
            split += usize::from(segments.len() > 1);
            for segment in &segments {
                let kinds: Vec<u16> = safe_cex_engine::wire::sections(segment)
                    .map(|(kind, _)| kind)
                    .collect();
                for cover in [ORDERS_READ, ORDERS_READ_TOKEN] {
                    assert_eq!(
                        kinds.contains(&ORDERS),
                        kinds.contains(&cover),
                        "ORDERS travels with its cover at {max}: {kinds:?}"
                    );
                }
            }
        }
        assert!(split > 0);
    }

    fn peer(
        actor: &mut Account<Stub, NoTransport>,
        client: u64,
    ) -> (mpsc::Receiver<Outgoing>, watch::Receiver<bool>) {
        let (outgoing, frames) = mpsc::channel(32);
        let (cancel, canceled) = watch::channel(false);
        actor.peers.insert(
            client,
            Peer {
                outgoing,
                cancel,
                books: HashSet::new(),
                candles: HashSet::new(),
                tickers: None,
                account_auth: false,
            },
        );
        (frames, canceled)
    }

    fn stub_account(max_frame_bytes: usize) -> Account<Stub, NoTransport> {
        Account::new(
            Host::new(
                safe_cex_engine::test_support::seeded_engine(Stub(Rc::new(RefCell::new(
                    Vec::new(),
                )))),
                NoTransport,
            ),
            ServerConfig {
                max_frame_bytes,
                ..ServerConfig::default()
            },
        )
    }

    #[test]
    fn resident_command_waits_for_native_orders_even_before_the_next_frame() {
        let mut actor = stub_account(8192);
        let (mut outgoing, _) = peer(&mut actor, 1);
        actor.host.engine.store_mut().set_orders(vec![]);
        let observed = OrderView::of(actor.host.engine.store());
        assert!(!actor.host.engine.store().loaded().orders_stale);
        actor.host.engine.handle(
            1.,
            Event::WsMessage {
                socket: SocketId(0),
                text: "order stream gap",
            },
        );
        assert!(actor.host.engine.store().loaded().orders_stale);
        let order: safe_cex_engine::model::PlaceOrderOpts =
            serde_json::from_value(serde_json::json!({
                "symbol": "BTC-USD", "type": "stop_market", "side": "sell", "amount": 1.0,
                "price": 2.0, "triggerPrice": 2.0, "reduceOnly": true
            }))
            .unwrap();
        actor.command_from_order_view(
            1,
            Command::PlaceOrders {
                command: 40,
                orders: vec![order.clone()],
            },
            observed,
            None,
            None,
        );
        assert!(actor.host.engine.venue().0.borrow().is_empty());
        let Outgoing::Text(text) = outgoing.try_recv().unwrap() else {
            panic!("expected resident refusal");
        };
        let notice: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(notice["command"], 40);
        assert_eq!(notice["detail"]["outcome"], "notSent");

        actor.host.engine.store_mut().set_orders(vec![]);
        let current = OrderView::of(actor.host.engine.store());
        actor.command_from_order_view(
            1,
            Command::PlaceOrders {
                command: 41,
                orders: vec![order.clone()],
            },
            observed,
            None,
            None,
        );
        assert!(
            actor.host.engine.venue().0.borrow().is_empty(),
            "current orders cannot authorize an old projection"
        );
        actor.command_from_order_view(
            1,
            Command::PlaceOrders {
                command: 42,
                orders: vec![order],
            },
            current,
            None,
            None,
        );
        assert_eq!(actor.host.engine.venue().0.borrow().len(), 1);
    }

    /// TEAL-1400: its records read plain orders only, so a sized one must not slip past them.
    #[test]
    fn a_sized_order_or_amend_is_refused_unsent() {
        let mut actor = stub_account(8192);
        let (mut outgoing, _) = peer(&mut actor, 1);
        for json in [
            r#"{"op":"placeOrders","command":40,"orders":[{"symbol":"BTC-USD","type":"limit","side":"buy","price":2,"size":{"unit":"base","value":1}}]}"#,
            r#"{"op":"amendOrderSize","command":40,"id":"1","symbol":"BTC-USD","size":{"unit":"base","value":1}}"#,
        ] {
            let command = safe_cex_engine::command::decode_command(json).unwrap();
            actor.command_guarded(1, command, None, None);
            let Outgoing::Text(text) = outgoing.try_recv().unwrap() else {
                panic!("expected a refusal");
            };
            let notice: serde_json::Value = serde_json::from_str(&text).unwrap();
            assert_eq!(notice["command"], 40);
            assert_eq!(notice["detail"]["outcome"], "notSent");
        }
        assert!(actor.host.engine.venue().0.borrow().is_empty());
        assert!(actor.pending.is_empty());
    }

    /// TEAL-992: a list stale for one symbol is a view for the others; a list stale for the account is not.
    #[test]
    fn a_list_stale_for_one_symbol_is_still_an_order_view() {
        let mut target = safe_cex_engine::Store::default();
        for (symbols, viewed) in [(&["BTC-USD"][..], true), (&[], false)] {
            let mut writer = safe_cex_engine::wire::FrameWriter::new(Vec::new(), 0.);
            writer.begin(safe_cex_engine::wire::section::STATUS);
            writer.u32s([
                safe_cex_engine::wire::loaded_flag::ORDERS
                    | safe_cex_engine::wire::loaded_flag::ORDERS_STALE,
                0,
            ]);
            writer.f64(0.);
            writer.end();
            if !symbols.is_empty() {
                writer.begin(safe_cex_engine::wire::section::ORDERS_STALE_SYMBOLS);
                writer.u32(symbols.len() as u32);
                for symbol in symbols {
                    let symbol = writer.string(symbol);
                    writer.u32(symbol);
                }
                writer.end();
            }
            let frame = writer.finish();
            safe_cex_engine::ingest::apply(
                &mut target,
                &mut Default::default(),
                &safe_cex_engine::ingest::parse(&frame).unwrap(),
                false,
            )
            .unwrap();
            assert!(target.loaded().orders_stale);
            assert_eq!(has_order_view(&target, OrderView::of(&target)), viewed);
        }
    }

    /// Review D1 (PR #4482): a gap opens and is read over with IDENTICAL rows, so the order
    /// revision never moves. A view confirmed before the gap must not authorize a resident write
    /// or confirm a hold release after it.
    #[test]
    fn review_a_gap_read_over_with_identical_rows_spoils_a_pre_gap_view() {
        let mut actor = stub_account(8192);
        let (mut outgoing, _) = peer(&mut actor, 1);
        actor.host.engine.store_mut().set_orders(vec![]);
        let before = OrderView::of(actor.host.engine.store());
        let revision = actor.host.engine.store().orders_revision();
        actor.host.engine.handle(
            1.,
            Event::WsMessage {
                socket: SocketId(0),
                text: "order stream gap",
            },
        );
        assert!(actor.host.engine.store().loaded().orders_stale);
        {
            let store = actor.host.engine.store_mut();
            let mark = safe_cex_engine::order_read_cover::OrderReadMark {
                seq: store.order_read_sequence(),
                sent: 2.,
                epoch: 0,
            };
            let scope = safe_cex_engine::order_read_cover::OrderReadScope::Account {
                key: "all",
                account: &["all"],
            };
            store.commit_orders_read(mark, scope, |_| true, Vec::new(), &[]);
        }
        let store = actor.host.engine.store();
        assert!(
            store.loaded().orders && !store.loaded().orders_stale,
            "the gap was read over"
        );
        assert_eq!(
            store.orders_revision(),
            revision,
            "identical rows: revision unchanged"
        );
        assert!(
            !has_order_view(store, before),
            "a pre-gap view cannot confirm a hold release"
        );
        let order: safe_cex_engine::model::PlaceOrderOpts =
            serde_json::from_value(serde_json::json!({
                "symbol": "BTC-USD", "type": "stop_market", "side": "sell", "amount": 1.0,
                "price": 2.0, "triggerPrice": 2.0, "reduceOnly": true
            }))
            .unwrap();
        actor.command_from_order_view(
            1,
            Command::PlaceOrders {
                command: 70,
                orders: vec![order.clone()],
            },
            before,
            None,
            None,
        );
        assert!(
            actor.host.engine.venue().0.borrow().is_empty(),
            "pre-gap view placed a stop"
        );
        let Outgoing::Text(text) = outgoing.try_recv().unwrap() else {
            panic!("refusal")
        };
        let notice: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(notice["detail"]["outcome"], "notSent");
        let after = OrderView::of(actor.host.engine.store());
        assert!(has_order_view(actor.host.engine.store(), after));
        actor.command_from_order_view(
            1,
            Command::PlaceOrders {
                command: 71,
                orders: vec![order],
            },
            after,
            None,
            None,
        );
        assert_eq!(
            actor.host.engine.venue().0.borrow().len(),
            1,
            "a post-gap view may write"
        );
    }

    #[test]
    fn one_oversized_frame_reaches_every_peer_in_segments_without_disconnecting() {
        let frame = sectioned_frame(&[400, 400, 400]);
        let mut actor = stub_account(frame.len() - 100);
        let mut peers = [peer(&mut actor, 1), peer(&mut actor, 2)];
        actor.broadcast(Outgoing::Frame(frame.clone().into()));
        assert_eq!(actor.peers.len(), 2, "no peer is dropped");
        for (frames, canceled) in &mut peers {
            assert!(!*canceled.borrow());
            let mut received = Vec::new();
            while let Ok(Outgoing::Frame(segment)) = frames.try_recv() {
                received.push(segment);
            }
            assert!(received.len() >= 2);
            let parts: Vec<&[u8]> = received.iter().map(|s| s.as_ref()).collect();
            assert_eq!(sections_of(&parts), sections_of(&[&frame]));
        }
        // A section that cannot fit alone leaves no deliverable delta: peers resnapshot.
        let unsplittable = sectioned_frame(&[actor.config.max_frame_bytes]);
        actor.broadcast(Outgoing::Frame(unsplittable.into()));
        assert!(actor.peers.is_empty());
        assert!(peers.iter().all(|(_, canceled)| *canceled.borrow()));
    }

    #[test]
    fn oversized_proof_leaves_orders_deliverable() {
        check_oversized_proof_delivery(false);
    }

    #[test]
    fn oversized_proof_does_not_fill_the_last_peer_slot_with_only_part_of_a_delta() {
        check_oversized_proof_delivery(true);
    }

    fn check_oversized_proof_delivery(segmentable: bool) {
        use safe_cex_engine::wire::{FrameWriter, section, sections};

        let mut writer = FrameWriter::new(Vec::new(), 0.);
        writer.begin(section::ORDERS);
        let order = writer.string("order");
        writer.u32(order);
        if segmentable {
            writer.f64s([0.; 8]);
        }
        writer.end();
        writer.begin(section::ORDERS_READ);
        writer.u32(0);
        writer.end();
        writer.begin(section::ORDERS_READ_TOKEN);
        let token = writer.string("01234567-89ab-4def-8123-456789abcdef-000000000001");
        writer.u32s([token, 1, 0]);
        writer.end();
        if segmentable {
            writer.begin(section::BALANCE);
            writer.f64s([0.; 16]);
            writer.end();
        }
        let frame = writer.finish();
        let trimmed = safe_cex_engine::wire::without_orders_read_tokens(&frame).unwrap();
        let max = trimmed.len();
        let segments = segment_frame(&frame, max);
        assert_eq!(segments.as_ref().map(Vec::len), segmentable.then_some(2));
        let mut actor = stub_account(max);
        let snapshot = actor.fit_snapshot(frame.clone());
        assert!(snapshot.len() <= max);
        let mut expected = vec![section::ORDERS, section::ORDERS_READ];
        if segmentable {
            expected.push(section::BALANCE);
        }
        expected.push(section::STRINGS);
        assert_eq!(
            sections(&snapshot)
                .map(|(kind, _)| kind)
                .collect::<Vec<_>>(),
            expected
        );
        let (mut frames, canceled) = peer(&mut actor, 1);
        if segmentable {
            while actor.peers[&1].outgoing.capacity() > 1 {
                actor.peers[&1]
                    .outgoing
                    .try_send(Outgoing::Text("queued".into()))
                    .unwrap();
            }
        }
        actor.broadcast(Outgoing::Frame(Arc::from(frame)));
        if segmentable {
            for _ in 0..31 {
                assert!(matches!(frames.try_recv(), Ok(Outgoing::Text(_))));
            }
        }
        let Ok(Outgoing::Frame(delta)) = frames.try_recv() else {
            panic!("peer missed the orders delta");
        };
        assert_eq!(&*delta, snapshot);
        assert!(!*canceled.borrow());
    }

    #[test]
    fn oversized_proof_uses_fewer_segments_when_that_preserves_delivery() {
        use safe_cex_engine::wire::{FrameWriter, section};

        let mut writer = FrameWriter::new(Vec::new(), 0.);
        writer.begin(section::ORDERS);
        let order = writer.string("order");
        writer.u32(order);
        writer.f64s([0.; 16]);
        writer.end();
        writer.begin(section::ORDERS_READ);
        writer.u32(0);
        writer.end();
        writer.begin(section::ORDERS_READ_TOKEN);
        let token = writer.string("01234567-89ab-4def-8123-456789abcdef-000000000001");
        writer.u32s([token, 1, 0]);
        writer.end();
        for kind in [section::BALANCE, section::TICKERS] {
            writer.begin(kind);
            writer.f64s([0.; 16]);
            writer.end();
        }
        let frame = writer.finish();
        let trimmed = safe_cex_engine::wire::without_orders_read_tokens(&frame).unwrap();
        let max = (1..trimmed.len())
            .find(|&max| {
                segment_frame(&trimmed, max).is_some_and(|parts| parts.len() == 2)
                    && segment_frame(&frame, max).is_some_and(|parts| parts.len() == 3)
            })
            .expect("proof needs three queue slots and the mandatory data needs two");
        let mut actor = stub_account(max);
        let (mut frames, canceled) = peer(&mut actor, 1);
        let outgoing = &actor.peers[&1].outgoing;
        let queued = outgoing.capacity() - 2;
        for _ in 0..queued {
            outgoing.try_send(Outgoing::Text("queued".into())).unwrap();
        }
        actor.broadcast(Outgoing::Frame(frame.into()));
        for _ in 0..queued {
            assert!(matches!(frames.try_recv(), Ok(Outgoing::Text(_))));
        }
        let parts: Vec<_> = (0..2)
            .map(|_| match frames.try_recv().unwrap() {
                Outgoing::Frame(frame) => frame,
                _ => panic!("peer missed an orders delta segment"),
            })
            .collect();
        let parts: Vec<_> = parts.iter().map(AsRef::as_ref).collect();
        assert_eq!(sections_of(&parts), sections_of(&[&trimmed]));
        assert!(!*canceled.borrow());
    }

    #[test]
    fn static_startup_fields_encode_identically_to_owned_strings() {
        let borrowed = [
            ("state", Value::StaticStr("neverStarted")),
            ("kind", Value::StaticStr("timeout")),
        ];
        let owned = [
            ("state", Value::from("neverStarted")),
            ("kind", Value::from("timeout")),
        ];
        let expected = r#"{"state":"neverStarted","kind":"timeout"}"#;
        assert_eq!(
            serde_json::to_string(&NoticeFields(&borrowed)).unwrap(),
            expected
        );
        assert_eq!(
            serde_json::to_string(&NoticeFields(&owned)).unwrap(),
            expected
        );
    }

    #[test]
    fn oversized_notices_are_replaced_for_that_message_only() {
        let mut actor = stub_account(256);
        let (mut a, a_canceled) = peer(&mut actor, 1);
        let (mut b, b_canceled) = peer(&mut actor, 2);
        let huge = "ordinary diagnostic text ".repeat(50);
        actor.broadcast(Outgoing::Text(encode_notice(ServerNotice::Event {
            level: "error",
            code: "test.diagnostic",
            fields: NoticeFields(&[]),
            message: &huge,
        })));
        for frames in [&mut a, &mut b] {
            let Ok(Outgoing::Text(text)) = frames.try_recv() else {
                panic!("peer receives the replacement warning");
            };
            assert!(text.len() <= 256 && text.contains("native message limit"));
            assert!(!text.contains(&huge));
        }
        let done = actor.bounded_done(
            9,
            encode_notice(ServerNotice::Done {
                command: 9,
                result: Some(&huge),
                error: None,
                detail: None,
            }),
        );
        actor.send(1, Outgoing::Text(done));
        let Ok(Outgoing::Text(text)) = a.try_recv() else {
            panic!("the command still settles");
        };
        let done: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(done["command"], 9);
        assert!(done.get("result").is_none());
        assert!(
            done["error"]
                .as_str()
                .unwrap()
                .contains("exceeds the 256-byte")
        );
        assert_eq!(actor.peers.len(), 2);
        assert!(!*a_canceled.borrow() && !*b_canceled.borrow());
        assert!(
            b.try_recv().is_err(),
            "a per-client completion stays per-client"
        );
    }

    #[derive(Default)]
    struct FailsStartup {
        rechecks: Rc<std::cell::Cell<u8>>,
        can_recheck: bool,
        recover: bool,
    }
    impl Venue for FailsStartup {
        type Pending = ();
        fn rechecks_startup_reads() -> bool {
            true
        }
        fn start(&mut self, cx: &mut Cx<'_, ()>) {
            cx.store.set_markets(vec![safe_cex_engine::model::Market {
                id: "BTC".into(),
                symbol: "BTCUSDT".into(),
                pretty_symbol: None,
                base: "BTC".into(),
                quote: "USDT".into(),
                active: true,
                precision: safe_cex_engine::model::Precision {
                    amount: 0.001,
                    price: 0.1,
                },
                limits: safe_cex_engine::model::Limits {
                    amount: safe_cex_engine::model::MinMax {
                        min: 0.001,
                        max: 100.,
                    },
                    leverage: safe_cex_engine::model::MinMax { min: 1., max: 50. },
                    price: None,
                },
                contract_size: None,
                is_expiring: None,
                is_inverse: None,
                is_spot: None,
                is_perpetual: Some(true),
                is_read_only: None,
                isolated_only: None,
                reduce_only_market: false,
                taker_fee: None,
                maker_fee: None,
            }]);
            cx.startup_read_refused(
                &VenueError::new("key rejected").kind(safe_cex_engine::ErrorKind::AuthInvalid),
            );
        }
        fn recheck_startup_reads(&mut self, cx: &mut Cx<'_, ()>) -> bool {
            if !self.can_recheck {
                return false;
            }
            self.rechecks.set(self.rechecks.get() + 1);
            cx.request(
                safe_cex_engine::Method::Get,
                "https://fixture/account".into(),
                vec![],
                None,
                (),
            );
            if self.recover {
                cx.store
                    .set_balance(safe_cex_engine::model::Balance::default());
                cx.store.set_positions(vec![]);
                cx.store.set_orders(vec![]);
            }
            true
        }
        fn on_open(&mut self, _: &mut Cx<'_, ()>, _: SocketId) {}
        fn on_message(&mut self, cx: &mut Cx<'_, ()>, _: SocketId, text: &str) {
            let error =
                VenueError::new("key rejected again").kind(safe_cex_engine::ErrorKind::AuthInvalid);
            if text == "refuse again" {
                cx.startup_read_refused(&error);
            } else {
                cx.startup_failed(error);
            }
        }
        fn on_close(&mut self, _: &mut Cx<'_, ()>, _: SocketId, _: u16) {}
        fn on_response(&mut self, _: &mut Cx<'_, ()>, _: (), _: Response<'_>) {}
        fn on_request_failed(&mut self, _: &mut Cx<'_, ()>, _: (), _: &str) {}
        fn on_timer(&mut self, _: &mut Cx<'_, ()>, _: TimerId) {}
        fn on_command(&mut self, _: &mut Cx<'_, ()>, _: Command) {}
        fn book(&self, _: &str) -> Option<&Book> {
            None
        }
        fn books(&self) -> Box<dyn Iterator<Item = (&str, &Book)> + '_> {
            Box::new(std::iter::empty())
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn recorded_stop_reasons_survive_cleanup_and_actor_termination() {
        tokio::task::LocalSet::new()
            .run_until(async {
                for cause in [
                    DisposalCause::ResumeExpired,
                    DisposalCause::Removed,
                    DisposalCause::Replaced,
                    DisposalCause::Crashed,
                ] {
                    let (handle, task) = spawn_account(
                        Host::new(
                            safe_cex_engine::test_support::seeded_engine(Stub(Rc::default())),
                            NoTransport,
                        ),
                        ServerConfig::default(),
                    )
                    .unwrap();
                    handle.begin_disposal(cause);
                    assert!(handle.snapshot_frame().await.is_some());
                    let later = handle.clone();
                    handle.dispose();
                    task.await.unwrap().unwrap();
                    later.begin_disposal(DisposalCause::Moving);
                    assert_eq!(later.disposal_cause(), Some(cause));
                }
            })
            .await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn first_disposal_cause_survives_cloned_handles_cleanup_and_actor_abort() {
        tokio::task::LocalSet::new()
            .run_until(async {
                for mode in ["moving", "stopped", "aborted"] {
                    let (handle, task) = spawn_account(
                        Host::new(
                            safe_cex_engine::test_support::seeded_engine(Stub(Rc::default())),
                            NoTransport,
                        ),
                        ServerConfig::default(),
                    )
                    .unwrap();
                    let later = handle.clone();
                    let expected = if mode == "moving" {
                        handle.begin_disposal(DisposalCause::Moving);
                        assert!(
                            handle.snapshot_frame().await.is_some(),
                            "algo cleanup can still use the live actor"
                        );
                        handle.dispose();
                        task.await.unwrap().unwrap();
                        DisposalCause::Moving
                    } else if mode == "stopped" {
                        handle.dispose();
                        later.begin_disposal(DisposalCause::Moving);
                        task.await.unwrap().unwrap();
                        DisposalCause::Stopped
                    } else {
                        task.abort();
                        assert!(task.await.unwrap_err().is_cancelled());
                        later.begin_disposal(DisposalCause::Moving);
                        DisposalCause::Crashed
                    };
                    later.begin_disposal(DisposalCause::Moving);
                    later.begin_disposal(DisposalCause::Stopped);
                    assert_eq!(handle.disposal_cause(), Some(expected), "{mode}");
                    assert_eq!(later.disposal_cause(), Some(expected), "{mode}");
                }
            })
            .await;
    }

    /// TEAL-1307: older apps read only `Bybit` (3), in the frames an account sends and in its capabilities.
    #[cfg(feature = "venues")]
    #[tokio::test(flavor = "current_thread")]
    async fn a_bybit_account_names_the_history_reader_older_apps_know() {
        struct Account;
        impl safe_cex_venues::Visit for Account {
            type Output = AccountHandle;
            fn visit<V: Venue + 'static>(
                self,
                engine: safe_cex_engine::Engine<V>,
            ) -> AccountHandle {
                let host = Host::new(engine, NoTransport);
                spawn_account(host, ServerConfig::default()).unwrap().0
            }
        }
        let history = |frame: &[u8]| {
            let mut sections = safe_cex_engine::wire::sections(frame);
            let (_, record) = sections
                .find(|(kind, _)| *kind == safe_cex_engine::wire::section::CAPABILITIES)
                .unwrap();
            u32::from_le_bytes(record[4..8].try_into().unwrap()) >> 20 & 0xf
        };
        tokio::task::LocalSet::new()
            .run_until(async {
                let options = serde_json::from_str(r#"{ "publicDataOnly": true }"#).unwrap();
                let entropy = safe_cex_engine::test_support::seeded_entropy(17);
                let built = safe_cex_venues::build("bybit", options, Some(entropy), Account);
                let handle = built.unwrap_or_else(|error| panic!("{}", error.message));
                let named = safe_cex_engine::PositionHistory::Bybit;
                assert_eq!(handle.capabilities().position_history, named);
                assert_eq!(history(&handle.snapshot_frame().await.unwrap()), 3);
                let mut link = handle.join(5, false).await.unwrap();
                let joined = loop {
                    if let Some(Outgoing::Frame(frame)) = link.outgoing.recv().await {
                        break frame;
                    }
                };
                assert_eq!(history(&joined), 3);
            })
            .await;
    }

    /// TEAL-872 (Claude r1): a command queued through the handle carries its host authority to
    /// the actor, so one whose authority ended is answered `notSent` and never handled.
    #[tokio::test(flavor = "current_thread")]
    async fn a_command_queued_with_an_authority_keeps_it() {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let seen = Rc::<RefCell<Vec<Command>>>::default();
                let (handle, _task) = spawn_account(
                    Host::new(
                        safe_cex_engine::test_support::seeded_engine(Stub(seen.clone())),
                        NoTransport,
                    ),
                    ServerConfig::default(),
                )
                .unwrap();
                let mut link = handle.join(5, false).await.unwrap();
                let ended = safe_cex_engine::test_support::Revocable::default();
                assert!(ended.revoke());
                let leverage = |command| Command::FetchLeverage {
                    command,
                    symbol: "BTC-USD".into(),
                };
                assert!(handle.command_with_authority(5, leverage(91), ended.authority()));
                assert!(handle.command_with_authority(
                    5,
                    leverage(92),
                    safe_cex_engine::test_support::Revocable::default().authority()
                ));
                let refused = tokio::time::timeout(std::time::Duration::from_secs(5), async {
                    loop {
                        let Some(Outgoing::Text(text)) = link.outgoing.recv().await else {
                            continue;
                        };
                        let notice: serde_json::Value = serde_json::from_str(&text).unwrap();
                        if notice["type"] == "done" && notice["command"] == 91 {
                            return notice;
                        }
                    }
                })
                .await
                .expect("the ended one is answered");
                assert_eq!(refused["detail"]["outcome"], "notSent");
                let handled = tokio::time::timeout(std::time::Duration::from_secs(5), async {
                    while seen.borrow().is_empty() {
                        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                    }
                })
                .await;
                assert!(handled.is_ok(), "control: the held one is handled");
                assert_eq!(
                    seen.borrow().len(),
                    1,
                    "the ended one never reaches the venue"
                );
                handle.dispose();
            })
            .await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_snapshot_read_returns_one_whole_scxf_frame() {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let (handle, _task) = spawn_account(
                    Host::new(
                        safe_cex_engine::test_support::seeded_engine(Stub(Rc::default())),
                        NoTransport,
                    ),
                    ServerConfig::default(),
                )
                .unwrap();
                let frame = handle
                    .snapshot_frame()
                    .await
                    .expect("a live account answers");
                assert_eq!(frame[..4], 0x4658_4353_u32.to_le_bytes());
                handle.dispose();
            })
            .await;
    }

    #[tokio::test]
    async fn a_startup_failure_reaches_clients_that_join_later() {
        let mut actor = Account::new(
            Host::new(
                safe_cex_engine::test_support::seeded_engine(FailsStartup::default()),
                NoTransport,
            ),
            ServerConfig::default(),
        );
        let now = (actor.host.clock)();
        actor.host.engine.start(now);
        actor.execute();
        let (outgoing, mut messages) = mpsc::channel(4);
        actor
            .join(7, outgoing, watch::channel(false).0, false)
            .unwrap();
        assert!(matches!(messages.recv().await, Some(Outgoing::Frame(_))));
        let Some(Outgoing::Text(text)) = messages.recv().await else {
            panic!("startup failure was not replayed");
        };
        assert_eq!(
            text.as_ref(),
            r#"{"type":"startupFailed","detail":{"message":"key rejected","kind":"authInvalid"}}"#
        );
    }

    struct TellsUnreadable;
    impl Venue for TellsUnreadable {
        type Pending = ();
        fn start(&mut self, cx: &mut Cx<'_, ()>) {
            cx.order_unreadable("stop-1", "BTCUSDT");
            cx.order_unreadable("stop-2", "ETHUSDT");
            cx.order_readable("stop-2");
        }
        fn on_open(&mut self, _: &mut Cx<'_, ()>, _: SocketId) {}
        fn on_message(&mut self, _: &mut Cx<'_, ()>, _: SocketId, _: &str) {}
        fn on_close(&mut self, _: &mut Cx<'_, ()>, _: SocketId, _: u16) {}
        fn on_response(&mut self, _: &mut Cx<'_, ()>, _: (), _: Response<'_>) {}
        fn on_request_failed(&mut self, _: &mut Cx<'_, ()>, _: (), _: &str) {}
        fn on_timer(&mut self, _: &mut Cx<'_, ()>, _: TimerId) {}
        fn on_command(&mut self, _: &mut Cx<'_, ()>, _: Command) {}
        fn book(&self, _: &str) -> Option<&Book> {
            None
        }
        fn books(&self) -> Box<dyn Iterator<Item = (&str, &Book)> + '_> {
            Box::new(std::iter::empty())
        }
    }

    /// Loads an empty account and keeps every interest it is told.
    #[derive(Default)]
    struct StreamsPrices {
        told: std::rc::Rc<std::cell::RefCell<Vec<TickerInterest>>>,
    }
    impl Venue for StreamsPrices {
        type Pending = ();
        fn start(&mut self, cx: &mut Cx<'_, ()>) {
            let market = serde_json::json!({
                "id": "BTCUSDT", "symbol": "BTCUSDT", "base": "BTC", "quote": "USDT", "active": true,
                "precision": {"amount": 0.001, "price": 0.1},
                "limits": {"amount": {"min": 0.001, "max": 100.0}, "leverage": {"min": 1.0, "max": 50.0}},
            });
            (cx.store).set_markets(vec![serde_json::from_value(market).unwrap()]);
            cx.store.set_balance(Default::default());
            cx.store.set_orders(Vec::new());
            cx.store.set_positions(Vec::new());
        }
        fn on_ticker_interest(&mut self, _: &mut Cx<'_, ()>, interest: TickerInterest) {
            self.told.borrow_mut().push(interest);
        }
        fn on_open(&mut self, _: &mut Cx<'_, ()>, _: SocketId) {}
        fn on_message(&mut self, _: &mut Cx<'_, ()>, _: SocketId, _: &str) {}
        fn on_close(&mut self, _: &mut Cx<'_, ()>, _: SocketId, _: u16) {}
        fn on_response(&mut self, _: &mut Cx<'_, ()>, _: (), _: Response<'_>) {}
        fn on_request_failed(&mut self, _: &mut Cx<'_, ()>, _: (), _: &str) {}
        fn on_timer(&mut self, _: &mut Cx<'_, ()>, _: TimerId) {}
        fn on_command(&mut self, _: &mut Cx<'_, ()>, _: Command) {}
        fn book(&self, _: &str) -> Option<&Book> {
            None
        }
        fn books(&self) -> Box<dyn Iterator<Item = (&str, &Book)> + '_> {
            Box::new(std::iter::empty())
        }
    }

    /// TEAL-1575: every price streams while a page listens, and only the algos' markets (beside
    /// what the venue itself keeps) once none has for two minutes.
    #[tokio::test(start_paused = true)]
    async fn prices_narrow_without_a_page_and_widen_before_one_joins() {
        let venue = StreamsPrices::default();
        let told = venue.told.clone();
        let mut engine = safe_cex_engine::test_support::seeded_engine(venue);
        engine.set_account_startup(true);
        let mut actor = Account::new(Host::new(engine, NoTransport), ServerConfig::default());
        let named = |symbols: &[&str]| {
            TickerInterest::Symbols(symbols.iter().map(|symbol| (*symbol).to_owned()).collect())
        };
        let join = |actor: &mut Account<StreamsPrices, NoTransport>, client, hearing| {
            let (outgoing, messages) = mpsc::channel(64);
            actor.hearing.insert(client, hearing);
            actor
                .join(client, outgoing, watch::channel(false).0, false)
                .unwrap();
            messages
        };
        let _algos = join(&mut actor, 1, Hearing::Never);
        let wait = async |actor: &mut Account<StreamsPrices, NoTransport>, seconds| {
            actor.follow_listeners();
            tokio::time::advance(Duration::from_secs(seconds)).await;
            actor.follow_listeners();
        };
        wait(&mut actor, 600).await;
        assert!(
            told.borrow().is_empty(),
            "the account's lists are not in yet"
        );

        let now = (actor.host.clock)();
        actor.host.engine.start(now);
        actor.execute();
        wait(&mut actor, 1).await;
        wait(&mut actor, 1).await;
        assert_eq!(told.take(), [named(&[])], "once");
        let chase = |symbol: &str, stopped: bool| -> safe_cex_store_frames::ActiveChaser {
            serde_json::from_value(serde_json::json!({
                "id": symbol, "symbol": symbol, "side": "buy", "size": 1.0, "attempts": 0,
                "maxAttempts": 10, "reduceOnly": false, "isStopped": stopped,
                "stopReason": "", "currentOrderIds": [], "remainingSize": 1.0,
            }))
            .unwrap()
        };
        let twaps = serde_json::json!([{"symbol": "ETHUSDT"}]);
        let chasers = [chase("BTCUSDT", false), chase("SOLUSDT", true)];
        actor.store_inputs.lock().unwrap().algos(&chasers, &twaps);
        wait(&mut actor, 1).await;
        assert_eq!(told.take(), [named(&["BTCUSDT", "ETHUSDT"])]);

        let _page = join(&mut actor, 2, Hearing::WhenProved);
        assert_eq!(
            told.take(),
            [TickerInterest::default()],
            "before its snapshot"
        );
        wait(&mut actor, 600).await;
        assert!(told.borrow().is_empty());
        actor.leave(2);
        wait(&mut actor, 119).await;
        assert!(
            told.borrow().is_empty(),
            "a page that reloads costs nothing"
        );
        wait(&mut actor, 1).await;
        assert_eq!(told.take(), [named(&["BTCUSDT", "ETHUSDT"])]);
    }

    /// BTCUSDT at one price. `crash` ends its actor by a panic, a second after the start.
    struct OnePrice {
        crash: bool,
        source: bool,
    }
    impl Venue for OnePrice {
        type Pending = ();
        fn start(&mut self, cx: &mut Cx<'_, ()>) {
            let market = serde_json::json!({
                "id": "BTCUSDT", "symbol": "BTCUSDT", "base": "BTC", "quote": "USDT", "active": true,
                "precision": {"amount": 0.001, "price": 0.1},
                "limits": {"amount": {"min": 0.001, "max": 100.0}, "leverage": {"min": 1.0, "max": 50.0}},
            });
            (cx.store).set_markets(vec![serde_json::from_value(market).unwrap()]);
            let price = |last| safe_cex_engine::model::Ticker {
                id: "BTCUSDT".into(),
                symbol: "BTCUSDT".into(),
                last,
                ..Default::default()
            };
            (cx.store).set_tickers(vec![price(if self.source { 2. } else { 1. })]);
            if self.crash {
                cx.set_timer(1_000.);
            }
        }
        fn on_timer(&mut self, _: &mut Cx<'_, ()>, _: TimerId) {
            panic!("the source crashed");
        }
        fn on_open(&mut self, _: &mut Cx<'_, ()>, _: SocketId) {}
        fn on_message(&mut self, _: &mut Cx<'_, ()>, _: SocketId, _: &str) {}
        fn on_close(&mut self, _: &mut Cx<'_, ()>, _: SocketId, _: u16) {}
        fn on_response(&mut self, _: &mut Cx<'_, ()>, _: (), _: Response<'_>) {}
        fn on_request_failed(&mut self, _: &mut Cx<'_, ()>, _: (), _: &str) {}
        fn on_command(&mut self, _: &mut Cx<'_, ()>, _: Command) {}
        fn book(&self, _: &str) -> Option<&Book> {
            None
        }
        fn books(&self) -> Box<dyn Iterator<Item = (&str, &Book)> + '_> {
            Box::new(std::iter::empty())
        }
    }

    /// TEAL-1575: a source that crashes ends the prices it brought and no account, and the next one
    /// makes them current again.
    #[tokio::test]
    async fn a_crashed_source_ends_its_prices_and_no_account() {
        let board = Arc::new(crate::shared_feed::Board::default());
        let spawn = |venue: OnePrice| {
            let source = venue.source;
            let mut engine = safe_cex_engine::test_support::seeded_engine(venue);
            if !source {
                let shared = safe_cex_engine::PublicFeedPolicy::Shared;
                engine.set_public_feed_policy(shared).unwrap();
            }
            let config = ServerConfig {
                shared_feed: (!source).then(|| board.clone()),
                feeds: source.then(|| board.clone()),
                flush_every: Duration::from_millis(5),
                ..Default::default()
            };
            spawn_account(Host::new(engine, NoTransport), config).unwrap()
        };
        let sees = async |account: &AccountHandle, expected: (f64, bool)| {
            let read = async || {
                account
                    .read(|store| {
                        let price = store.ticker("BTCUSDT").unwrap().last;
                        (price, store.awaits_quote("BTCUSDT"))
                    })
                    .await
            };
            let seen = tokio::time::timeout(Duration::from_secs(10), async {
                while read().await != Some(expected) {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            });
            assert!(seen.await.is_ok(), "{expected:?}: {:?}", read().await);
        };
        let run = async {
            let accounts: Vec<_> = (0..2)
                .map(|_| {
                    spawn(OnePrice {
                        crash: false,
                        source: false,
                    })
                })
                .collect();
            let source = |crash| OnePrice {
                crash,
                source: true,
            };
            let (_first, first) = spawn(source(true));
            for (account, _) in &accounts {
                sees(account, (2., false)).await;
            }
            assert!(first.await.is_err(), "it panicked");
            for (account, _) in &accounts {
                sees(account, (2., true)).await;
            }
            let _second = spawn(source(false));
            for (account, _) in &accounts {
                sees(account, (2., false)).await;
            }
        };
        tokio::task::LocalSet::new().run_until(run).await;
    }

    /// Tells one resting stop too small as it starts.
    #[derive(Default)]
    struct TellsSmallStop {
        told: bool,
        message: String,
    }
    fn small_stop(message: &str) -> safe_cex_engine::LogEvent {
        safe_cex_engine::LogEvent {
            level: Level::Warn,
            code: safe_cex_engine::log::code::STOP_TOO_SMALL,
            message: message.into(),
            fields: vec![("orderId", "stop-1".into())],
        }
    }
    impl Venue for TellsSmallStop {
        type Pending = ();
        fn start(&mut self, cx: &mut Cx<'_, ()>) {
            let order = safe_cex_engine::model::CancelOrderRef {
                id: "stop-1".into(),
                symbol: "BTCUSDT".into(),
            };
            cx.store.set_orders(vec![order.limit_stand_in()]);
            self.told = true;
            let told = small_stop(&self.message);
            cx.event(told.level, told.code, told.message, told.fields);
        }
        fn standing_notices(&self) -> Vec<safe_cex_engine::LogEvent> {
            let other = safe_cex_engine::LogEvent {
                code: safe_cex_engine::log::code::ORDER_REJECTED,
                ..small_stop("another code is never replayed")
            };
            let told = [other, small_stop(&self.message)];
            told.into_iter().filter(|_| self.told).collect()
        }
        fn on_open(&mut self, _: &mut Cx<'_, ()>, _: SocketId) {}
        fn on_message(&mut self, _: &mut Cx<'_, ()>, _: SocketId, _: &str) {}
        fn on_close(&mut self, _: &mut Cx<'_, ()>, _: SocketId, _: u16) {}
        fn on_response(&mut self, _: &mut Cx<'_, ()>, _: (), _: Response<'_>) {}
        fn on_request_failed(&mut self, _: &mut Cx<'_, ()>, _: (), _: &str) {}
        fn on_timer(&mut self, _: &mut Cx<'_, ()>, _: TimerId) {}
        fn on_command(&mut self, _: &mut Cx<'_, ()>, _: Command) {}
        fn book(&self, _: &str) -> Option<&Book> {
            None
        }
        fn books(&self) -> Box<dyn Iterator<Item = (&str, &Book)> + '_> {
            Box::new(std::iter::empty())
        }
    }

    fn small_stop_actor() -> Account<TellsSmallStop, NoTransport> {
        Account::new(
            Host::new(
                safe_cex_engine::test_support::seeded_engine(TellsSmallStop::default()),
                NoTransport,
            ),
            ServerConfig::default(),
        )
    }
    fn hears(
        actor: &mut Account<TellsSmallStop, NoTransport>,
        client: u64,
        hearing: Hearing,
    ) -> mpsc::Receiver<Outgoing> {
        let (outgoing, messages) = mpsc::channel(8);
        actor.hearing.insert(client, hearing);
        actor
            .join(client, outgoing, watch::channel(false).0, false)
            .unwrap();
        messages
    }
    fn small_stops(messages: &mut mpsc::Receiver<Outgoing>) -> usize {
        std::iter::from_fn(|| messages.try_recv().ok())
            .filter(|message| matches!(message, Outgoing::Text(text) if text.contains("order.stop_too_small")))
            .count()
    }
    fn tell(actor: &mut Account<TellsSmallStop, NoTransport>) {
        let now = (actor.host.clock)();
        actor.host.engine.start(now);
        actor.execute();
    }

    /// TEAL-1575: sections made for pages are not built while only the algo host listens, and a
    /// page that joins gets them all.
    #[tokio::test(start_paused = true)]
    async fn page_sections_are_built_for_pages_and_once_a_second_without_one() {
        const ACTIVE_CHASERS: u16 = 27;
        fn with_sections(messages: &mut mpsc::Receiver<Outgoing>) -> usize {
            std::iter::from_fn(|| messages.try_recv().ok())
                .filter(|message| {
                    matches!(message, Outgoing::Frame(frame)
                        if safe_cex_engine::wire::sections(frame)
                            .any(|(kind, _)| kind == ACTIVE_CHASERS))
                })
                .count()
        }
        let mut actor = small_stop_actor();
        actor
            .store_inputs
            .lock()
            .unwrap()
            .configure("account-1", "bybit");
        let mut algos = hears(&mut actor, 1, Hearing::Never);
        with_sections(&mut algos);
        let mut built = 0;
        let mut last = actor.sections_made;
        for _ in 0..100 {
            tokio::time::advance(Duration::from_millis(60)).await;
            actor.flush();
            built += usize::from(actor.sections_made != last);
            last = actor.sections_made;
        }
        assert!((5..=6).contains(&built), "{built} times in 6 seconds");
        assert_eq!(with_sections(&mut algos), 0, "nobody here reads them");

        let mut page = hears(&mut actor, 2, Hearing::WhenProved);
        assert_eq!(with_sections(&mut page), 1, "its snapshot has them");
        assert_eq!(actor.sections_made, Some(tokio::time::Instant::now()));
        tokio::time::advance(Duration::from_millis(60)).await;
        actor.flush();
        assert_eq!(actor.sections_made, Some(tokio::time::Instant::now()));

        // The algo host joins again after a stall: the open page still gets what changed.
        let chase = serde_json::json!({
            "id": "chase-1", "symbol": "BTCUSDT", "side": "buy", "size": 1.0, "attempts": 0,
            "maxAttempts": 10, "reduceOnly": false, "isStopped": false, "stopReason": "",
            "currentOrderIds": [], "remainingSize": 1.0,
        });
        let chasers = [serde_json::from_value(chase).unwrap()];
        with_sections(&mut page);
        let none = serde_json::json!([]);
        actor.store_inputs.lock().unwrap().algos(&chasers, &none);
        tokio::time::advance(2 * UNHEARD_SECTIONS_EVERY).await;
        let _algos = hears(&mut actor, 3, Hearing::Never);
        actor.flush();
        assert_eq!(with_sections(&mut page), 1);
    }

    /// TEAL-1424: told with nobody there, or only the algos, it waits for the first client.
    #[tokio::test]
    async fn a_small_stop_told_to_nobody_is_told_to_the_next_client_once() {
        let mut actor = small_stop_actor();
        let mut algos = hears(&mut actor, 1, Hearing::Never);
        tell(&mut actor);
        assert_eq!(small_stops(&mut algos), 1, "live, as every event");
        let mut later = hears(&mut actor, 2, Hearing::Never);
        assert_eq!(
            small_stops(&mut later),
            0,
            "no replay to an in-process client"
        );
        let mut phone = hears(&mut actor, 3, Hearing::WhenSent);
        assert_eq!(small_stops(&mut phone), 1);
        actor.leave(3);
        let mut again = hears(&mut actor, 4, Hearing::WhenSent);
        assert_eq!(small_stops(&mut again), 0, "not at every reconnect");
    }

    #[tokio::test]
    async fn a_small_stop_a_client_heard_is_not_told_again() {
        let mut actor = small_stop_actor();
        let mut phone = hears(&mut actor, 1, Hearing::WhenSent);
        tell(&mut actor);
        assert_eq!(small_stops(&mut phone), 1);
        let mut second = hears(&mut actor, 2, Hearing::WhenSent);
        assert_eq!(small_stops(&mut second), 0);
        assert_eq!(small_stops(&mut phone), 0, "nor to the first again");
    }

    /// The replay reads as the live notice did: scrubbed, and cut to a frame.
    #[tokio::test]
    async fn a_replayed_small_stop_is_the_live_notice_again() {
        let long = "long text ".repeat(200);
        let secret = "Bearer abcdefghijklmnopqrstuvwxyz0123456789";
        for (message, limit) in [(format!("too small {secret}"), 65_536), (long, 512)] {
            let config = ServerConfig {
                max_frame_bytes: 65_536,
                ..ServerConfig::default()
            };
            let venue = TellsSmallStop {
                message: message.clone(),
                ..TellsSmallStop::default()
            };
            let engine = safe_cex_engine::test_support::seeded_engine(venue);
            let mut actor = Account::new(Host::new(engine, NoTransport), config);
            let mut live = hears(&mut actor, 1, Hearing::WhenProved);
            actor.config.max_frame_bytes = limit;
            tell(&mut actor);
            let texts = |messages: &mut mpsc::Receiver<Outgoing>| -> Vec<String> {
                std::iter::from_fn(|| messages.try_recv().ok())
                    .filter_map(|message| match message {
                        Outgoing::Text(text) => Some(text.to_string()),
                        Outgoing::Frame(_) => None,
                    })
                    .collect()
            };
            let live = texts(&mut live);
            assert_eq!(live.len(), 1);
            assert!(live[0].len() <= limit);
            assert!(!live[0].contains(secret) && !live[0].contains(&message));
            let (outgoing, mut replayed) = mpsc::channel(8);
            actor.hearing.insert(2, Hearing::WhenProved);
            actor.replay_standing(2, &outgoing);
            assert_eq!(texts(&mut replayed), live);
        }
    }

    /// A suspended phone's socket looks open for a while: only its proof counts.
    #[tokio::test]
    async fn a_small_stop_sent_without_proof_is_told_again_until_proved() {
        let mut actor = small_stop_actor();
        let mut asleep = hears(&mut actor, 1, Hearing::WhenProved);
        tell(&mut actor);
        assert_eq!(small_stops(&mut asleep), 1);
        actor.leave(1);
        let mut awake = hears(&mut actor, 2, Hearing::WhenProved);
        assert_eq!(small_stops(&mut awake), 1);
        actor.heard.insert("stop-1".into());
        let mut again = hears(&mut actor, 3, Hearing::WhenProved);
        assert_eq!(small_stops(&mut again), 0);
    }

    /// TEAL-935 (reviewers A and B, #4482): an order told unreadable before a client joins is
    /// still named to that client, and one already cleared is not.
    #[tokio::test]
    async fn an_outstanding_unreadable_order_reaches_clients_that_join_later() {
        let mut actor = Account::new(
            Host::new(
                safe_cex_engine::test_support::seeded_engine(TellsUnreadable),
                NoTransport,
            ),
            ServerConfig::default(),
        );
        let now = (actor.host.clock)();
        actor.host.engine.start(now);
        actor.execute();
        let (outgoing, mut messages) = mpsc::channel(8);
        actor
            .join(7, outgoing, watch::channel(false).0, false)
            .unwrap();
        assert!(matches!(messages.recv().await, Some(Outgoing::Frame(_))));
        let Some(Outgoing::Text(text)) = messages.recv().await else {
            panic!("the outstanding unreadable order was not replayed");
        };
        let notice: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(notice["code"], "orders.unreadable", "{notice}");
        assert_eq!(notice["fields"]["orderId"], "stop-1", "{notice}");
        assert_eq!(notice["fields"]["symbol"], "BTCUSDT", "{notice}");
        assert!(
            messages.try_recv().is_err(),
            "the cleared order is not replayed"
        );
    }

    struct SignerMissingAtStartup;
    impl Venue for SignerMissingAtStartup {
        type Pending = ();
        fn start(&mut self, cx: &mut Cx<'_, ()>) {
            cx.store.set_markets(vec![safe_cex_engine::model::Market {
                id: "BTC".into(),
                symbol: "BTCUSDT".into(),
                pretty_symbol: None,
                base: "BTC".into(),
                quote: "USDT".into(),
                active: true,
                precision: safe_cex_engine::model::Precision {
                    amount: 0.001,
                    price: 0.1,
                },
                limits: safe_cex_engine::model::Limits {
                    amount: safe_cex_engine::model::MinMax {
                        min: 0.001,
                        max: 100.,
                    },
                    leverage: safe_cex_engine::model::MinMax { min: 1., max: 50. },
                    price: None,
                },
                contract_size: None,
                is_expiring: None,
                is_inverse: None,
                is_spot: None,
                is_perpetual: Some(true),
                is_read_only: None,
                isolated_only: None,
                reduce_only_market: false,
                taker_fee: None,
                maker_fee: None,
            }]);
            // As SigningLatch::missing_key reports it: primary material can never sign.
            cx.startup_failed(
                VenueError::new("Signing key is not installed")
                    .kind(safe_cex_engine::ErrorKind::InvalidInput)
                    .outcome(safe_cex_engine::Outcome::NotSent),
            );
        }
        fn on_open(&mut self, _: &mut Cx<'_, ()>, _: SocketId) {}
        fn on_message(&mut self, _: &mut Cx<'_, ()>, _: SocketId, _: &str) {}
        fn on_close(&mut self, _: &mut Cx<'_, ()>, _: SocketId, _: u16) {}
        fn on_response(&mut self, _: &mut Cx<'_, ()>, _: (), _: Response<'_>) {}
        fn on_request_failed(&mut self, _: &mut Cx<'_, ()>, _: (), _: &str) {}
        fn on_timer(&mut self, _: &mut Cx<'_, ()>, _: TimerId) {}
        fn on_command(&mut self, _: &mut Cx<'_, ()>, _: Command) {}
        fn book(&self, _: &str) -> Option<&Book> {
            None
        }
        fn books(&self) -> Box<dyn Iterator<Item = (&str, &Book)> + '_> {
            Box::new(std::iter::empty())
        }
    }

    #[tokio::test]
    async fn probe_a_non_read_startup_failure_survives_unsigned_read_completion() {
        let mut engine = safe_cex_engine::test_support::seeded_engine(SignerMissingAtStartup);
        engine.set_account_startup(true);
        let mut actor = Account::new(Host::new(engine, NoTransport), ServerConfig::default());
        let now = (actor.host.clock)();
        actor.host.engine.start(now);
        actor.execute();
        let failure = actor.startup_failure.as_ref().unwrap();
        assert!(!failure.private_pending);
        assert!(failure.recheck.is_none());
        // Unsigned (or secondary-key) account reads then load every section.
        actor
            .host
            .engine
            .store_mut()
            .set_balance(safe_cex_engine::model::Balance::default());
        actor.host.engine.store_mut().set_positions(vec![]);
        actor.host.engine.store_mut().set_orders(vec![]);
        let (outgoing, mut late) = mpsc::channel(4);
        actor
            .join(9, outgoing, watch::channel(false).0, false)
            .unwrap();
        assert!(matches!(late.try_recv(), Ok(Outgoing::Frame(_))));
        assert!(
            matches!(late.try_recv(), Ok(Outgoing::Text(_))),
            "a signing/config startup failure was retired by read completion"
        );
    }

    #[tokio::test]
    async fn recovered_private_startup_does_not_replay_its_old_failure_to_late_joins() {
        let mut engine = safe_cex_engine::test_support::seeded_engine(FailsStartup::default());
        engine.set_account_startup(true);
        let mut actor = Account::new(Host::new(engine, NoTransport), ServerConfig::default());
        let now = (actor.host.clock)();
        actor.host.engine.start(now);
        actor.execute();
        let (outgoing, mut early) = mpsc::channel(4);
        actor
            .join(1, outgoing, watch::channel(false).0, false)
            .unwrap();
        assert!(matches!(early.try_recv(), Ok(Outgoing::Frame(_))));
        assert!(matches!(early.try_recv(), Ok(Outgoing::Text(_))));
        actor
            .host
            .engine
            .store_mut()
            .set_balance(safe_cex_engine::model::Balance::default());
        let (outgoing, mut partial) = mpsc::channel(4);
        actor
            .join(2, outgoing, watch::channel(false).0, false)
            .unwrap();
        assert!(matches!(partial.try_recv(), Ok(Outgoing::Frame(_))));
        assert!(
            matches!(partial.try_recv(), Ok(Outgoing::Text(_))),
            "balance alone must not clear the refusal"
        );
        while early.try_recv().is_ok() {}
        actor.host.engine.store_mut().set_positions(vec![]);
        actor.host.engine.store_mut().set_orders(vec![]);
        let (outgoing, mut recovered) = mpsc::channel(4);
        actor
            .join(3, outgoing, watch::channel(false).0, false)
            .unwrap();
        assert!(matches!(recovered.try_recv(), Ok(Outgoing::Frame(_))));
        assert!(
            recovered.try_recv().is_err(),
            "same-actor recovery must retire obsolete StartupFailed replay"
        );
        assert!(actor.host.engine.private_startup_complete());
        assert!(
            matches!(early.try_recv(), Ok(Outgoing::Frame(_))),
            "connected peers must receive the frame whose loaded flags clear NX health"
        );
        assert!(
            early.try_recv().is_err(),
            "obsolete failure must not follow recovery"
        );
    }
    #[tokio::test(start_paused = true)]
    async fn startup_recheck_schedule_preserves_floors_jitter_and_three_attempt_budget() {
        let now = tokio::time::Instant::now();
        let jitter = Duration::from_secs(30);
        let mut recheck = StartupRecheck::new(now, Duration::ZERO, jitter);
        assert_eq!(recheck.next, Some(now + Duration::from_secs(330)));
        assert!(!recheck.claim(now + Duration::from_secs(329), || panic!(
            "early jitter must not run"
        )));
        recheck.defer(now, Duration::from_secs(400));
        assert_eq!(recheck.next, Some(now + Duration::from_secs(400)));
        let mut at = recheck.next.unwrap();
        for expected in 1..=3 {
            assert!(recheck.claim(at, || jitter));
            assert_eq!(recheck.attempts, expected);
            if expected < 3 {
                let next = recheck.next.unwrap();
                assert_eq!(next - at, Duration::from_secs(300 << expected) + jitter);
                at = next;
            }
        }
        assert_eq!(recheck.next, None);
        recheck.defer(at, Duration::from_secs(9999));
        assert!(!recheck.claim(at + Duration::from_secs(99999), || jitter));
        assert_eq!(recheck.attempts, 3);
        for _ in 0..16 {
            assert!(startup_recheck_jitter() <= jitter);
        }
    }
    struct ReadTransport(Rc<RefCell<Vec<HttpRequest>>>);
    impl Transport for ReadTransport {
        fn connect(&self, _: SocketId, _: String, _: Events) -> mpsc::UnboundedSender<String> {
            mpsc::unbounded_channel().0
        }
        fn request(&self, request: HttpRequest, _: Events) {
            self.0.borrow_mut().push(request);
        }
    }
    #[tokio::test(start_paused = true)]
    async fn startup_rechecks_are_bounded_reads_and_repeated_refusals_do_not_restart_the_budget() {
        let count = Rc::new(std::cell::Cell::new(0));
        let requests = Rc::new(RefCell::new(Vec::new()));
        let mut engine = safe_cex_engine::test_support::seeded_engine(FailsStartup {
            rechecks: count.clone(),
            can_recheck: true,
            recover: false,
        });
        engine.set_account_startup(true);
        let mut actor = Account::new(
            Host::new(engine, ReadTransport(requests.clone())),
            ServerConfig::default(),
        );
        let now = (actor.host.clock)();
        actor.host.engine.start(now);
        actor.execute();
        actor.recheck_startup();
        assert_eq!(count.get(), 0);
        for attempt in 1..=3 {
            let due = actor
                .startup_failure
                .as_ref()
                .unwrap()
                .recheck
                .as_ref()
                .unwrap()
                .next
                .unwrap();
            tokio::time::advance(due - tokio::time::Instant::now()).await;
            actor.recheck_startup();
            actor.execute();
            assert_eq!(count.get(), attempt);
            assert_eq!(requests.borrow().len(), usize::from(attempt));
            actor.host.engine.handle(
                now,
                Event::WsMessage {
                    socket: SocketId(0),
                    text: "refuse again",
                },
            );
            actor.execute();
            assert_eq!(
                actor
                    .startup_failure
                    .as_ref()
                    .unwrap()
                    .recheck
                    .as_ref()
                    .unwrap()
                    .attempts,
                attempt
            );
        }
        tokio::time::advance(Duration::from_secs(100_000)).await;
        actor.recheck_startup();
        actor.execute();
        assert_eq!(count.get(), 3);
        assert!(requests.borrow().iter().all(|request| request.method
            == safe_cex_engine::Method::Get
            && request.body.is_none()));
        assert!(
            !actor.pending.values().any(|_| true),
            "rechecks create no command receipts"
        );
    }
    #[tokio::test(start_paused = true)]
    async fn startup_recheck_recovery_stops_further_attempts_without_replacing_the_actor() {
        let count = Rc::new(std::cell::Cell::new(0));
        let mut engine = safe_cex_engine::test_support::seeded_engine(FailsStartup {
            rechecks: count.clone(),
            can_recheck: true,
            recover: true,
        });
        engine.set_account_startup(true);
        let mut actor = Account::new(Host::new(engine, NoTransport), ServerConfig::default());
        let now = (actor.host.clock)();
        actor.host.engine.start(now);
        actor.execute();
        tokio::time::advance(Duration::from_secs(331)).await;
        actor.recheck_startup();
        actor.execute();
        actor.flush();
        assert_eq!(count.get(), 1);
        assert!(actor.startup_failure.is_none());
        tokio::time::advance(Duration::from_secs(100_000)).await;
        actor.recheck_startup();
        assert_eq!(count.get(), 1);
        actor.host.engine.handle(
            now,
            Event::WsMessage {
                socket: SocketId(0),
                text: "new refusal",
            },
        );
        actor.execute();
        actor.flush();
        assert!(
            actor.startup_failure.is_some(),
            "existing loaded flags cannot erase a newer refusal"
        );
    }
    #[tokio::test]
    async fn startup_failure_is_not_cleared_by_public_only_data() {
        let mut actor = Account::new(
            Host::new(
                safe_cex_engine::test_support::seeded_engine(FailsStartup::default()),
                NoTransport,
            ),
            ServerConfig::default(),
        );
        let now = (actor.host.clock)();
        actor.host.engine.start(now);
        actor.execute();
        actor
            .host
            .engine
            .store_mut()
            .set_balance(safe_cex_engine::model::Balance::default());
        actor.host.engine.store_mut().set_positions(vec![]);
        actor.host.engine.store_mut().set_orders(vec![]);
        actor.flush();
        assert!(actor.startup_failure.is_some());
        assert!(!actor.host.engine.recheck_startup_reads(now));
    }
    #[tokio::test]
    async fn oversized_log_notice_is_truncated_instead_of_disconnecting_peers() {
        let mut actor = Account::new(
            Host::new(
                safe_cex_engine::test_support::seeded_engine(Stub(Rc::default())),
                NoTransport,
            ),
            ServerConfig {
                max_frame_bytes: 96,
                ..ServerConfig::default()
            },
        );
        let (outgoing, mut frames) = mpsc::channel(4);
        let (cancel, canceled) = watch::channel(false);
        actor.peers.insert(
            1,
            Peer {
                outgoing,
                cancel,
                books: HashSet::new(),
                candles: HashSet::new(),
                tickers: None,
                account_auth: false,
            },
        );
        // The engine cap is larger than this client frame limit.
        actor
            .host
            .engine
            .report_public_feed_error(&"\"é".repeat(200));
        actor.execute();
        assert!(!*canceled.borrow() && actor.peers.contains_key(&1));
        let Some(Outgoing::Text(text)) = frames.recv().await else {
            panic!("expected a log notice");
        };
        assert!(text.len() <= 96, "{} bytes", text.len());
        let notice: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(notice["type"], "event");
        assert!(
            notice["message"].as_str().unwrap().starts_with("\"é"),
            "{text}"
        );
    }

    #[tokio::test]
    async fn dropping_account_aborts_timers_and_closes_transport_input() {
        let mut actor = Account::new(
            Host::new(
                safe_cex_engine::test_support::seeded_engine(Stub(Rc::default())),
                NoTransport,
            ),
            ServerConfig::default(),
        );
        let timer = tokio::spawn(std::future::pending::<()>());
        actor.host.timers.insert(TimerId(1), timer.abort_handle());
        let events = actor.host.events.clone();
        drop(actor);
        assert!(events.send(HostEvent::Timer(TimerId(1))).is_err());
        assert!(timer.await.unwrap_err().is_cancelled());
    }

    #[cfg(feature = "venues")]
    #[tokio::test]
    async fn venues_are_registered_by_name_after_their_construction_rules() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let mut server = FrameServer::new(ServerConfig::default()).unwrap();
                server
                    .add_venue(
                        "a",
                        "token-a",
                        "binance",
                        r#"{"publicDataOnly":true}"#,
                        NoTransport,
                    )
                    .unwrap();
                let (signer, identities) =
                    safe_cex_crypto::signer::LocalSigner::from_setup(Default::default()).unwrap();
                let setup = serde_json::json!({ "publicDataOnly": true, "signing": identities })
                    .to_string();
                server
                    .add_venue_with_signer(
                        "injected",
                        "token-injected",
                        "binance",
                        &setup,
                        NoTransport,
                        Arc::new(signer),
                    )
                    .unwrap();
                // Unavailable hosted venues keep their typed refusal before
                // raw or injected signing setup, including public accounts.
                // #3502 restores Bitrue admission, so it no longer belongs in this OUT matrix.
                for venue in [
                    "nope",
                    "bitmex",
                    "bitmextestnet",
                    "orderly",
                    "polymarket",
                    "txflow",
                    "weex",
                ] {
                    for options in [
                        "{}",
                        r#"{"publicDataOnly":true}"#,
                        r#"{"key":"k","secret":"s"}"#,
                        r#"{"key":"k","remoteSigning":true}"#,
                    ] {
                        let error = server
                            .add_venue("b", "token-b", venue, options, NoTransport)
                            .unwrap_err();
                        assert_unsupported_venue(&error, venue);
                        let error = spawn_venue_account(
                            venue,
                            options,
                            NoTransport,
                            None,
                            ServerConfig::default(),
                        )
                        .err()
                        .expect("spawn is refused");
                        assert_unsupported_venue(&error, venue);
                        let signer = Arc::new(safe_cex_crypto::signer::LocalSigner::new());
                        let error = server
                            .add_venue_with_signer(
                                "b",
                                "token-b",
                                venue,
                                options,
                                NoTransport,
                                signer.clone(),
                            )
                            .expect_err("injected hosted registration is refused");
                        assert_unsupported_venue(&error, venue);
                        let error = spawn_venue_account(
                            venue,
                            options,
                            NoTransport,
                            Some(signer),
                            ServerConfig::default(),
                        )
                        .err()
                        .expect("injected hosted spawn is refused");
                        assert_unsupported_venue(&error, venue);
                    }
                }
                let error = server
                    .add_venue(
                        "b",
                        "token-b",
                        "weex",
                        r#"{"key":"k","secret":"s"}"#,
                        NoTransport,
                    )
                    .unwrap_err();
                // Full Hosted roster admission precedes WEEX credential setup.
                assert_unsupported_venue(&error, "weex");
                assert!(
                    server
                        .add_venue("b", "token-b", "binance", "not json", NoTransport)
                        .is_err()
                );
            })
            .await;
    }

    #[cfg(feature = "venues")]
    fn assert_unsupported_venue(error: &io::Error, venue: &str) {
        assert_eq!(error.kind(), io::ErrorKind::Unsupported, "{venue}");
        assert_eq!(error.to_string(), format!("unsupported venue: {venue}"));
        let detail = error
            .get_ref()
            .and_then(|inner| inner.downcast_ref::<safe_cex_engine::VenueError>())
            .expect("the registry refusal rides as the source");
        assert_eq!(
            detail.kind,
            Some(safe_cex_engine::ErrorKind::Unsupported),
            "{venue}"
        );
        assert_eq!(
            detail.outcome,
            Some(safe_cex_engine::Outcome::NotSent),
            "{venue}"
        );
    }

    #[tokio::test]
    async fn invalid_configuration_is_rejected_before_starting_accounts() {
        tokio::task::LocalSet::new()
            .run_until(async {
                assert!(
                    FrameServer::new(ServerConfig {
                        max_subscriptions_per_client: 0,
                        ..ServerConfig::default()
                    })
                    .is_err()
                );
                let mut server = FrameServer::new(ServerConfig::default()).unwrap();
                let host = || {
                    Host::new(
                        safe_cex_engine::test_support::seeded_engine(Stub(Rc::default())),
                        NoTransport,
                    )
                };
                for (id, token) in [
                    ("", "valid"),
                    ("../bad", "valid"),
                    ("a", ""),
                    ("a", "space token"),
                    ("a", "unsafe,token"),
                ] {
                    assert!(server.add_account(id, token, host()).is_err());
                }
                server.add_account("a", "token-a", host()).unwrap();
                assert!(server.add_account("a", "different", host()).is_err());
                assert!(server.add_account("b", "token-a", host()).is_err());
            })
            .await;
    }
    #[cfg(feature = "venues")]
    #[tokio::test]
    async fn bitunix_subscription_capacity_is_validated_before_account_start() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let config = |limit| ServerConfig {
                    max_subscriptions_per_account: limit,
                    ..ServerConfig::default()
                };
                let limit = safe_cex_engine::socket_lifecycle::MAX_FRAMES;
                for max in [limit + 1, limit * 2] {
                    let result =
                        spawn_venue_account("bitunix", "{}", NoTransport, None, config(max));
                    assert!(
                        matches!(result, Err(ref e) if e.kind() == io::ErrorKind::InvalidInput),
                        "oversized Bitunix configuration must refuse before spawning"
                    );
                    let mut server = FrameServer::new(config(max)).unwrap();
                    assert!(
                        matches!(server.add_venue("bitunix", "token", "bitunix", "{}", NoTransport),
                    Err(ref e) if e.kind() == io::ErrorKind::InvalidInput)
                    );
                }
                for max in [1, limit] {
                    let (account, task) =
                        spawn_venue_account("bitunix", "{}", NoTransport, None, config(max))
                            .expect("within-capacity Bitunix account remains supported");
                    task.abort();
                    drop(account);
                    let mut server = FrameServer::new(config(max)).unwrap();
                    server
                        .add_venue("bitunix", "token", "bitunix", "{}", NoTransport)
                        .unwrap();
                }
                // An undeclared venue retains its deployment's larger configured limit.
                let host = Host::new(
                    safe_cex_engine::test_support::seeded_engine(Stub(Rc::default())),
                    NoTransport,
                );
                let (_, task) = spawn_account(host, config(limit * 2)).unwrap();
                task.abort();
            })
            .await;
    }
}

#[cfg(test)]
#[path = "server_ledger_tests.rs"]
mod ledger_tests;
