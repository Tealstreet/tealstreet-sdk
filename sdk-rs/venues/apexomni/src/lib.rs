//! ApeX Omni perpetuals, driven entirely by host events.
mod account;
mod history;
mod history_wire;
mod part_fill;
mod private_wire;
mod public;
mod public_wire;
mod read;
pub mod sign;
mod socket_codec;
mod trading;
mod unknown_outcome;

use read::Split;
use safe_cex_engine::book::Book;
use safe_cex_engine::credential_selection::{SlotPolicy, Slots};
use safe_cex_engine::signing::Identity;
use safe_cex_engine::{Command, Cx, Response, SocketId, TimerId, Venue};
use std::collections::HashMap;

#[derive(Clone, Default)]
pub struct Options {
    pub testnet: bool,
    pub public_data_only: bool,
    /// The provider identity for every signed request: opaque refs only. The
    /// venue holds no key material; the zkLink seed is its `zklinkSeed` role.
    pub identity: Option<safe_cex_engine::signing::Identity>,
    /// Setup dropped a key that has no signing material; public data only.
    pub credentials_ignored: bool,
    pub tick_interval_ms: Option<f64>,
}
safe_cex_crypto::redacted_debug!(Options);

pub enum Pending {
    Candles(public::Candles),
    Public(Box<read::Read>, public::Request),
    Account(Box<read::Read>, account::Request),
    Trade(trading::Request),
    History(Box<read::Read>, Box<history::Request>),
}

pub struct ApexOmni {
    options: Options,
    /// Primary-only: ApeX has no separate read key.
    slots: Slots<Identity>,
    rest: &'static str,
    contracts: HashMap<String, public::ContractConfig>,
    public: public::Public,
    account: account::Account,
    trading: trading::Trading,
    parts: part_fill::PartFills,
    proof: std::cell::RefCell<Option<(SocketId, String)>>,
    /// Successor reads a completing Background read queues after it retires.
    follow_ups: Vec<read::FollowUp>,
}

#[derive(serde::Deserialize)]
#[serde(untagged)]
enum Code {
    Integer(i64),
    Text(String),
    Number(f64),
    Invalid(serde::de::IgnoredAny),
}
impl Code {
    fn number(&self) -> Option<i64> {
        match self {
            Self::Integer(value) => Some(*value),
            Self::Text(value) => Some(value.parse().unwrap_or(i64::MIN)),
            Self::Number(value) => Some(if *value == 0.0 { 0 } else { i64::MIN }),
            Self::Invalid(_) => Some(i64::MIN),
        }
    }
}
#[derive(serde::Deserialize)]
struct Envelope<'a> {
    code: Option<Code>,
    #[serde(borrow, default)]
    msg: std::borrow::Cow<'a, str>,
    /// ApeX's symbolic name for the refusal; code 3 alone covers several reasons.
    /// Any other JSON type is ignored so it never costs the code and message.
    #[serde(borrow, default)]
    key: Option<EnvelopeKey<'a>>,
}
#[derive(serde::Deserialize)]
#[serde(untagged)]
enum EnvelopeKey<'a> {
    Text(#[serde(borrow)] std::borrow::Cow<'a, str>),
    Other(serde::de::IgnoredAny),
}
impl Envelope<'_> {
    fn key(&self) -> Option<&str> {
        match &self.key {
            Some(EnvelopeKey::Text(key)) => Some(key),
            _ => None,
        }
    }
}

/// The venue may refuse with an empty `msg`; the user is never shown nothing.
fn failure_text(code: i64, venue_text: &str) -> String {
    let reason = match venue_text.trim() {
        "" => "no reason given",
        text => text,
    };
    format!("ApeX Omni request failed [{code}]: {reason}")
}

/// A 403 without ApeX's JSON envelope came from an edge on the path (a CDN or WAF page),
/// not from ApeX judging the key: it ends a start as a failure, never a refused key.
const EDGE_BLOCKED: &str = "ApeX Omni request blocked [403]: ";

fn edge_blocked(body: &str) -> safe_cex_engine::VenueError {
    let excerpt: String = body.trim().chars().take(120).collect();
    let excerpt = if excerpt.is_empty() {
        "empty body".into()
    } else {
        excerpt
    };
    safe_cex_engine::VenueError::new(format!("{EDGE_BLOCKED}{excerpt}"))
        .kind(safe_cex_engine::ErrorKind::Rejected)
        .outcome(safe_cex_engine::Outcome::Rejected)
}

pub(crate) fn is_edge_blocked(error: &safe_cex_engine::VenueError) -> bool {
    error.kind == Some(safe_cex_engine::ErrorKind::Rejected)
        && error.venue_code.is_none()
        && error.message.starts_with(EDGE_BLOCKED)
}

enum ApiResponse {
    Success,
    SignatureRefusal(safe_cex_engine::VenueError),
    Failed(safe_cex_engine::VenueError),
}

fn api_response(response: Response<'_>) -> ApiResponse {
    let envelope = serde_json::from_str::<Envelope<'_>>(response.body).ok();
    if envelope.is_none() && response.body.trim_start().starts_with('{') {
        return ApiResponse::Failed(trading::unknown(
            "ApeX Omni response contains malformed error metadata",
        ));
    }
    let code = envelope
        .as_ref()
        .and_then(|e| e.code.as_ref())
        .and_then(Code::number);
    if (200..300).contains(&response.status) && code.is_none_or(|code| code == 0) {
        return ApiResponse::Success;
    }
    if envelope.is_none() && response.status == 403 {
        return ApiResponse::Failed(edge_blocked(response.body));
    }
    let signature = envelope.as_ref().is_some_and(|e| {
        code.is_some_and(|code| code != 0)
            && (matches!(code, Some(20016 | 401)) || e.msg.to_ascii_lowercase().contains("sign"))
    });
    let error = trading::failure(
        code,
        response.status,
        failure_text(
            code.unwrap_or(i64::from(response.status)),
            envelope
                .as_ref()
                .map(|e| e.msg.as_ref())
                .unwrap_or("invalid response"),
        ),
    );
    if signature {
        ApiResponse::SignatureRefusal(error)
    } else {
        ApiResponse::Failed(error)
    }
}

impl ApexOmni {
    pub fn new(options: Options) -> Self {
        Self {
            rest: if options.testnet {
                "https://testnet.omni.apex.exchange/api"
            } else {
                "https://omni.apex.exchange/api"
            },
            slots: Slots::new(options.identity.clone(), None, SlotPolicy::default()),
            options,
            contracts: HashMap::new(),
            public: public::Public::default(),
            account: account::Account::new(),
            trading: trading::Trading::default(),
            parts: part_fill::PartFills::default(),
            proof: std::cell::RefCell::new(None),
            follow_ups: Vec::new(),
        }
    }

    fn response(&mut self, cx: &mut Cx<'_, Pending>, pending: Pending, response: Response<'_>) {
        match read::split(pending) {
            Split::Read(read, native) => self.read_response(cx, *read, native, response),
            Split::Candles(pending) => self.candle_response(cx, pending, response),
            Split::Trade(pending) => self.trading_response(cx, pending, response),
        }
    }

    fn transport_failed(&mut self, cx: &mut Cx<'_, Pending>, pending: Pending, error: &str) {
        let network = || trading::unknown(error).kind(safe_cex_engine::ErrorKind::Network);
        match read::split(pending) {
            Split::Read(read, native) => self.read_transport_failed(cx, *read, native, network()),
            Split::Candles(pending) => self.candle_transport_failed(cx, pending, error.into()),
            Split::Trade(pending) => self.trading_failed(cx, pending, network()),
        }
    }

    fn failed(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        pending: Pending,
        error: safe_cex_engine::VenueError,
    ) {
        match read::split(pending) {
            Split::Read(read, native) => self.read_failed(cx, *read, native, error),
            Split::Candles(pending) => Self::candle_failed(cx, pending, error),
            Split::Trade(pending) => self.trading_failed(cx, pending, error),
        }
    }
}

impl Venue for ApexOmni {
    /// Every command write is a managed request its command owns (TEAL-872).
    fn fences_command_writes() -> bool {
        true
    }

    fn display_name(&self) -> Option<&str> {
        Some("ApeX")
    }
    fn unknown_outcome_telemetry() -> Option<safe_cex_engine::UnknownOutcomeTelemetry> {
        Some(unknown_outcome::telemetry)
    }

    fn managed_sockets() -> bool {
        true
    }
    fn socket_capabilities() -> safe_cex_engine::socket_lifecycle::SocketCapabilities {
        safe_cex_engine::socket_lifecycle::SocketCapabilities { handoff: false }
    }
    fn on_socket_event(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        event: safe_cex_engine::socket_lifecycle::LifecycleEvent,
    ) -> Result<(), safe_cex_engine::socket_lifecycle::SocketError> {
        self.tell_ended(cx);
        self.socket_event(cx, event)
    }
    fn socket_control(
        &self,
        store: &safe_cex_engine::Store,
        feed: safe_cex_engine::socket_lifecycle::FeedId,
        authenticated: bool,
        text: &str,
    ) -> safe_cex_engine::socket_lifecycle::Control {
        self.classify_control(store, feed, authenticated, text)
    }
    fn subscription_interest(
        &self,
        _: &safe_cex_engine::Store,
        topic: &safe_cex_engine::SubscriptionTopic,
    ) -> Option<(safe_cex_engine::socket_lifecycle::FeedId, String)> {
        self.topic_interest(topic)
    }
    fn encode_socket_interests(
        &self,
        _: &safe_cex_engine::Store,
        feed: safe_cex_engine::socket_lifecycle::FeedId,
        subscribe: bool,
        items: &[safe_cex_engine::socket_lifecycle::Interest],
        emit: &mut dyn FnMut(
            safe_cex_engine::socket_lifecycle::EncodedBatch,
        ) -> Result<(), safe_cex_engine::socket_lifecycle::SocketError>,
    ) -> Result<(), safe_cex_engine::socket_lifecycle::SocketError> {
        self.encode_interests(feed, subscribe, items, emit)
    }
    fn capture_http_reconciliation(
        &self,
        pending: &Pending,
    ) -> Result<
        safe_cex_engine::request_context::ReconciliationData,
        safe_cex_engine::request_context::Error,
    > {
        match pending {
            Pending::Trade(delivery) => trading::capture_reconciliation(delivery),
            _ => Err(safe_cex_engine::request_context::Error::Invalid),
        }
    }
    fn unproven_http_evidence(
        &self,
        pending: &Pending,
        response: Response<'_>,
        evidence: &mut safe_cex_engine::request_context::UnprovenEvidence,
    ) {
        if let Pending::Trade(request) = pending {
            trading::capture_unproven(request, response, evidence);
        }
    }
    fn on_http_owner_retired_preflight(
        &mut self,
        owner: &safe_cex_engine::request_context::HttpOwnerRetirement,
    ) -> Option<safe_cex_engine::request_context::Preflight> {
        self.trading_retired(owner)
    }
    fn on_http_preflight_ready(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        preflight: &safe_cex_engine::request_context::Preflight,
    ) {
        self.tell_ended(cx);
        self.trading_ready(cx, preflight);
    }
    fn on_http_plan_ready(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        plan: &safe_cex_engine::request_context::Plan,
    ) {
        self.tell_ended(cx);
        self.trading_plan_ready(cx, plan);
    }
    fn on_sign_error(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        pending: Pending,
        error: safe_cex_engine::VenueError,
    ) {
        self.tell_ended(cx);
        cx.with_startup_request_failure(pending, error, |cx, pending, error| {
            self.failed(cx, pending, error);
        });
    }
    /// Its cancel of a symbol is the exchange's own request.
    fn symbol_cancel_passes_cancelled(&self) -> bool {
        true
    }
    fn guard_order_mutations(&self) -> bool {
        true
    }
    fn http_release_veto(
        &self,
        store: &safe_cex_engine::Store,
        pending: &Pending,
        release: &safe_cex_engine::request_context::HttpRelease,
    ) -> Result<(), safe_cex_engine::VenueError> {
        self.trading_release_veto(store, pending, release)
    }
    // reconcile_uncertain starts a fresh open-orders read at once, or owes one.
    fn fence_uncertain_placements(&self) -> bool {
        true
    }
    /// The engine asks once per uncertain seal and re-asks while fenced; the fresh
    /// orders read reports through `orders_reconciled` after publication.
    fn reconcile_uncertain(&mut self, cx: &mut Cx<'_, Pending>, _symbols: Option<&[String]>) {
        self.tell_ended(cx);
        self.reconcile_uncertain_placement(cx);
    }
    // Every published open-orders read commits its cover (`commit_orders`).
    fn refreshes_orders(&self) -> bool {
        true
    }

    type Pending = Pending;
    fn startup_reads(pending: &Pending) -> safe_cex_engine::startup::Sections {
        use safe_cex_engine::startup::Sections as S;
        match pending {
            Pending::Public(_, _) => S::MARKETS,
            Pending::Account(_, request) => request.startup_sections(),
            _ => S::NONE,
        }
    }

    fn capabilities(&self) -> safe_cex_engine::Capabilities {
        safe_cex_engine::Capabilities {
            reduce_only_market: true,
            // A plain stop or take profit carries `reduceOnly=true`. Live, 2027-01-01: of two
            // full-size reduce-only stops the second ended `REDUCE_ONLY_CANCELED`, account flat.
            closing_stops_only_close: true,
            fill_history_time: safe_cex_engine::FillHistoryTime::SecondsOrMilliseconds,
            account: safe_cex_engine::AccountLookup::Query,
            order_history: false,
            income_history: false,
            fresh_positions: true,
            order_read_covers: true,
            attached_stop_starts_when_whole: true,
            ..safe_cex_engine::Capabilities::BASE
        }
    }
    fn on_venue_action(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        command: safe_cex_engine::CommandId,
        action: safe_cex_engine::VenueAction,
    ) {
        match action {
            safe_cex_engine::VenueAction::ReadPositions => self.read_positions(cx),
            _ => safe_cex_engine::unsupported_venue_action(cx, command),
        }
    }
    fn read_root_retired(
        &mut self,
        owner: safe_cex_engine::request_context::Owner,
        _pending: Vec<Pending>,
    ) {
        self.account.fresh_positions.retired(owner);
    }
    fn start(&mut self, cx: &mut Cx<'_, Pending>) {
        if self.options.credentials_ignored {
            cx.notice(
                safe_cex_engine::Level::Warn,
                safe_cex_engine::log::code::CONFIG_INVALID,
                "ApeX API key ignored: it has no signing key, so the account shows public data only",
            );
        }
        self.start_public(cx);
    }
    fn on_public_feed(&mut self, cx: &mut Cx<'_, Pending>) {
        self.tell_ended(cx);
        self.revalue_public_positions(cx);
    }
    fn on_open(&mut self, cx: &mut Cx<'_, Pending>, _: SocketId) {
        self.tell_ended(cx);
    }
    fn on_message(&mut self, cx: &mut Cx<'_, Pending>, socket: SocketId, text: &str) {
        self.tell_ended(cx);
        if !self.public_message(cx, socket, text) {
            self.account_message(cx, socket, text);
        }
    }
    fn on_close(&mut self, cx: &mut Cx<'_, Pending>, _: SocketId, _: u16) {
        self.tell_ended(cx);
    }
    fn on_response(&mut self, cx: &mut Cx<'_, Pending>, pending: Pending, response: Response<'_>) {
        self.tell_ended(cx);
        self.response(cx, pending, response);
    }
    fn on_item(&mut self, cx: &mut Cx<'_, Pending>, pending: &mut Pending, item: &str) {
        self.tell_ended(cx);
        self.read_item(cx, pending, item);
    }
    fn on_stream_error(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        pending: Pending,
        response: Response<'_>,
    ) {
        self.tell_ended(cx);
        let rejected = serde_json::from_str::<Envelope<'_>>(response.body)
            .ok()
            .and_then(|e| e.code)
            .and_then(|c| c.number())
            .is_some_and(|c| c != 0);
        if rejected || !(200..300).contains(&response.status) {
            self.response(cx, pending, response);
        } else {
            self.failed(
                cx,
                pending,
                trading::unknown("ApeX Omni response did not contain the expected list"),
            );
        }
    }
    fn on_request_failed(&mut self, cx: &mut Cx<'_, Pending>, pending: Pending, error: &str) {
        self.tell_ended(cx);
        self.transport_failed(cx, pending, error);
    }
    fn on_http_failed(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        pending: Pending,
        error: safe_cex_engine::VenueError,
    ) {
        self.tell_ended(cx);
        // The engine's typed cause is kept; only Network may spend a native retry.
        match read::split(pending) {
            Split::Read(read, native) => self.read_transport_failed(cx, *read, native, error),
            Split::Candles(pending) => self.candle_transport_failed(cx, pending, error),
            Split::Trade(request) => self.trading_failed(cx, request, error),
        }
    }
    fn on_http_preparation_failed(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        pending: Pending,
        _reason: safe_cex_engine::request_context::Error,
        error: safe_cex_engine::VenueError,
    ) {
        self.tell_ended(cx);
        cx.with_startup_request_failure(pending, error, |cx, pending, error| match pending {
            Pending::Candles(pending) => Self::candle_failed(cx, pending, error),
            Pending::Trade(request) => self.trading_failed(cx, request, error),
            pending => self.on_sign_error(cx, pending, error),
        });
    }
    fn on_timer(&mut self, cx: &mut Cx<'_, Pending>, timer: TimerId) {
        self.tell_ended(cx);
        if !self.public_timer(cx, timer) && !self.account_timer(cx, timer) {
            self.history_timer(cx, timer);
        }
    }
    fn on_command(&mut self, cx: &mut Cx<'_, Pending>, command: Command) {
        self.tell_ended(cx);
        if let Err(command) = self.public_command(cx, command)
            && let Err(command) = self.account_command(cx, command)
            && let Err(command) = self.trading_command(cx, command)
        {
            let _ = self.history_command(cx, command);
        }
    }
    fn book(&self, symbol: &str) -> Option<&Book> {
        self.public.book(symbol)
    }
    fn books(&self) -> Box<dyn Iterator<Item = (&str, &Book)> + '_> {
        self.public.books()
    }
}
