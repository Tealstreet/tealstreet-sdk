//! Coinbase Advanced Trade: public INTX discovery and native account products.
mod account;
mod account_wire;
pub mod drb;
pub mod drb_auth;
mod drb_linkage;
mod fresh_read;
mod history;
#[cfg(test)]
#[path = "../tests/support/hosted_parity.rs"]
mod hosted_parity;
mod local_context;
mod private_drb;
mod public;
mod rest;
pub mod sign;
mod trading;
mod trading_drb;
mod unknown_outcome;
mod wire;

use safe_cex_engine::book::Book;
use safe_cex_engine::credential_selection::{CredentialRole, PrimaryReason, SlotPolicy, Slots};
use safe_cex_engine::{
    Command, Cx, ErrorKind, Level, Response, SocketId, TimerId, Venue, VenueError,
};
use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

const INTX_MOVED: &str =
    "Coinbase International moved to Coinbase's new derivatives API; an update is coming.";

fn unavailable(status: u16) -> bool {
    matches!(status, 404 | 408 | 410) || status >= 500
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Options {
    pub key: String,
    pub secret: String,
    pub public_data_only: bool,
    pub spot_only: bool,
    pub testnet: bool,
    /// A saved read-only key signs REST reads; writes and the user stream keep the primary key.
    pub read_credentials: Option<safe_cex_engine::ReadCredentials>,
}
safe_cex_crypto::redacted_debug!(Options);
impl safe_cex_crypto::secrets::EraseSecrets for Options {
    fn erase_secrets(&mut self) {
        safe_cex_crypto::secrets::erase(&mut self.key);
        safe_cex_crypto::secrets::erase(&mut self.secret);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProductKind {
    Intx,
    Cfm,
    Spot,
}
pub enum Pending {
    Public(public::Request),
    /// The flag records whether the read-only key signed the request.
    Account(account::Request, bool),
    Trading(trading::Request),
    TradingDrb(trading_drb::Request),
    History(history::Request),
    PrivateDrb(private_drb::Request),
}
pub struct Coinbase {
    /// Shared derivatives transport; stream modules opt in through this state.
    pub drb: drb::Transport,
    pub(crate) options: safe_cex_crypto::secrets::Sensitive<Options>,
    pub(crate) public: public::Public,
    pub(crate) signers: Slots<sign::Credentials>,
    // Keep the supplied-slot routing fact when a rejected read key is disabled.
    pub(crate) read_disabled: bool,
    rest: rest::Rest,
    pub(crate) account: account::Account,
    pub(crate) reads: fresh_read::Reads,
    pub(crate) trading: trading::Trading,
    pub(crate) trading_drb: trading_drb::Trading,
    pub(crate) history: history::History,
    pub(crate) private_drb: private_drb::Private,
    intx_startup_failed: bool,
}
impl Coinbase {
    pub fn with_signing(
        options: Options,
        primary: Option<(sign::Binding, safe_cex_engine::signing::Identity)>,
        secondary: Option<(sign::Binding, safe_cex_engine::signing::Identity)>,
    ) -> Result<Self, String> {
        let mut venue = Self::new(options)?;
        if !venue.options.public_data_only {
            let primary = primary
                .map(|(binding, identity)| sign::Credentials::external(binding, identity))
                .transpose()?;
            let secondary = secondary
                .map(|(binding, identity)| sign::Credentials::external(binding, identity))
                .transpose()?;
            venue.options.key = primary
                .as_ref()
                .map_or_else(String::new, |c| c.key().to_owned());
            venue.signers = Slots::new(primary, secondary, Self::slot_policy());
        }
        Ok(venue)
    }
    pub fn new(options: Options) -> Result<Self, String> {
        let mut options = safe_cex_crypto::secrets::Sensitive::new(options);
        let raw_key = Zeroizing::new(std::mem::take(&mut options.key));
        let secret = Zeroizing::new(std::mem::take(&mut options.secret));
        let credentials = if options.public_data_only || raw_key.is_empty() {
            None
        } else {
            Some(sign::Credentials::new(&raw_key, &secret)?)
        };
        let read = options.read_credentials.take();
        let read_credentials = match (&credentials, read) {
            (Some(_), Some(read)) => {
                read.validate()?;
                let key = Zeroizing::new(read.key);
                let secret = Zeroizing::new(read.secret);
                Some(sign::Credentials::new(&key, &secret)?)
            }
            _ => None,
        };
        options.key = credentials
            .as_ref()
            .map_or_else(String::new, |c| c.key().to_owned());
        Ok(Self {
            drb: drb::Transport::default(),
            options,
            public: public::Public::new(),
            signers: Slots::new(credentials, read_credentials, Self::slot_policy()),
            read_disabled: false,
            rest: rest::Rest::default(),
            account: account::Account::new(),
            reads: fresh_read::Reads::default(),
            trading: trading::Trading::default(),
            trading_drb: trading_drb::Trading::default(),
            history: history::History::default(),
            private_drb: private_drb::Private::default(),
            intx_startup_failed: false,
        })
    }

    fn slot_policy() -> SlotPolicy {
        SlotPolicy {
            secondary_requires_primary: true,
        }
    }

    pub(crate) fn has_read_key(&self) -> bool {
        self.signers.secondary_supplied() && !self.read_disabled
    }

    pub(crate) fn read_role(&self) -> CredentialRole {
        if self.read_disabled {
            CredentialRole::PrimaryRead {
                reason: PrimaryReason::DegradedRead,
                scope: None,
            }
        } else {
            CredentialRole::Read { scope: None }
        }
    }
}
impl Coinbase {
    fn is_intx_startup_read(&self, pending: &Pending) -> bool {
        match pending {
            Pending::Public(public::Request::Instruments { initial: true, .. })
            | Pending::Public(public::Request::Products {
                kind: ProductKind::Intx,
                ..
            }) => true,
            Pending::Account(account::Request::Probe { portfolios, index }, _) => {
                portfolios.get(*index).is_some_and(|p| p.kind == "INTX")
            }
            Pending::Account(
                account::Request::Balance
                | account::Request::Positions { .. }
                | account::Request::Orders(_),
                _,
            ) => self.account.is_intx(),
            _ => false,
        }
    }

    /// Only positively identified INTX bootstrap reads can report the migration.
    /// Spot/CFM, credentials, malformed 2xx replies and running feeds keep their handling.
    fn fail_moved_intx_startup(&mut self, cx: &mut Cx<'_, Pending>, intx: bool) -> bool {
        let loaded = cx.store.loaded();
        let ready = loaded.markets
            && if self.signers.has_primary() {
                loaded.balance && loaded.orders && loaded.positions
            } else {
                loaded.tickers
            };
        if self.options.spot_only || ready || self.drb_authenticated() {
            return false;
        }
        if !intx {
            return false;
        }
        if !std::mem::replace(&mut self.intx_startup_failed, true) {
            let error = VenueError::new(INTX_MOVED).kind(ErrorKind::Unsupported);
            cx.notice_error(
                Level::Error,
                safe_cex_engine::log::code::REQUEST_FAILED,
                &error,
            );
            cx.startup_failed(error);
        }
        true
    }

    /// The private portfolio discovered at startup is the account's identity.
    fn account_identity(&self) -> Result<String, String> {
        #[derive(Serialize)]
        #[serde(rename_all = "camelCase")]
        struct Identity<'a> {
            user_id: &'a str,
        }
        match self.account.portfolio_id.as_deref() {
            Some(id) if !self.options.public_data_only => {
                serde_json::to_string(&Identity { user_id: id }).map_err(|error| error.to_string())
            }
            _ => Err("Coinbase private portfolio ID is unavailable".into()),
        }
    }
}

impl Venue for Coinbase {
    fn display_name(&self) -> Option<&str> {
        Some("Coinbase")
    }
    // An INTX perp without `min_quantity` falls back to its dollar `min_notional_value`
    // (public.rs), which is no quantity: INTX is held to the step. CFM futures count contracts.
    fn order_minimum(
        &self,
        market: &safe_cex_engine::model::Market,
        _kind: safe_cex_engine::model::OrderType,
    ) -> safe_cex_engine::order_minimum::OrderMinimum {
        use safe_cex_engine::order_minimum::OrderMinimum;
        if market.symbol.ends_with("-INTX") {
            OrderMinimum {
                amount: 0.0,
                ..OrderMinimum::of_market(market)
            }
        } else if market.is_expiring == Some(true) {
            OrderMinimum::of_contract_market(market)
        } else {
            OrderMinimum::of_market(market)
        }
    }
    fn unknown_outcome_telemetry() -> Option<safe_cex_engine::UnknownOutcomeTelemetry> {
        Some(unknown_outcome::project)
    }

    fn http_plans() -> bool {
        false
    }
    fn capture_http_reconciliation(
        &self,
        pending: &Pending,
    ) -> Result<
        safe_cex_engine::request_context::ReconciliationData,
        safe_cex_engine::request_context::Error,
    > {
        match pending {
            Pending::TradingDrb(request) => self.drb_capture(request),
            _ => Err(safe_cex_engine::request_context::Error::Invalid),
        }
    }
    /// Advanced Trade names the orders of our own list; the derivatives gateway has its own request.
    fn symbol_cancel_needs_list(&self) -> bool {
        !self.private_drb.enabled
    }
    fn reconcile_uncertain(&mut self, cx: &mut Cx<'_, Pending>, _symbols: Option<&[String]>) {
        self.drb_reconcile(cx);
        self.private_read_orders_again(cx);
    }
    fn discard_unproven_http_command(&mut self, owner: safe_cex_engine::request_context::Owner) {
        self.drb_discard(owner);
    }
    fn on_venue_action(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        _command: safe_cex_engine::CommandId,
        action: safe_cex_engine::VenueAction,
    ) {
        match action {
            safe_cex_engine::VenueAction::CancelAccountOrders => self.drb_cancel_account(cx),
            safe_cex_engine::VenueAction::ReadPositions => self.read_positions(cx),
            _ => cx.refuse_command(
                safe_cex_engine::request_context::Operation::Read,
                "This action is not supported on Coinbase",
            ),
        }
    }
    fn on_http_preparation_failed(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        pending: Pending,
        _cause: safe_cex_engine::request_context::Error,
        error: safe_cex_engine::VenueError,
    ) {
        match pending {
            Pending::TradingDrb(request) => self.drb_trading_failed(cx, request, error),
            Pending::PrivateDrb(request) => self.drb_private_lost(
                cx,
                request,
                &error.message,
                error.kind.unwrap_or(safe_cex_engine::ErrorKind::Network),
            ),
            pending => self.on_sign_error(cx, pending, error),
        }
    }
    fn session_bearer(&self, generation: u64) -> safe_cex_engine::request_context::SessionBearer {
        self.private_drb.bearer(generation)
    }
    fn session_bearer_revision(&self, generation: u64) -> Option<u64> {
        self.private_drb.bearer_revision(generation)
    }
    fn read_root_retired(
        &mut self,
        owner: safe_cex_engine::request_context::Owner,
        pending: Vec<Pending>,
    ) {
        self.reads.retired(owner);
        self.drb_private_retired(pending);
    }
    fn guard_order_mutations(&self) -> bool {
        true
    }

    type Pending = Pending;
    fn http_write_command(&self, pending: &Pending) -> Option<safe_cex_engine::CommandId> {
        match pending {
            Pending::Trading(request) => Some(request.command()),
            _ => None,
        }
    }
    #[cfg(not(target_arch = "wasm32"))]
    fn http_budget_write_owned(&self, pending: &Pending) -> Option<bool> {
        Some(match pending {
            Pending::Trading(_) | Pending::TradingDrb(_) => true,
            Pending::PrivateDrb(request) => self.drb_authentication_request(request),
            _ => false,
        })
    }
    fn startup_reads(pending: &Pending) -> safe_cex_engine::startup::Sections {
        use safe_cex_engine::startup::Sections as S;
        match pending {
            Pending::Public(
                public::Request::Products { .. } | public::Request::Instruments { .. },
            ) => S::PUBLIC,
            Pending::Public(public::Request::Drb { startup: true, .. }) => S::PUBLIC,
            Pending::Account(request, _) => request.startup_sections(),
            Pending::PrivateDrb(request) => request.startup_sections(),
            _ => S::NONE,
        }
    }

    fn repair_subscription(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        topic: &safe_cex_engine::SubscriptionTopic,
    ) -> Option<Result<(), String>> {
        Some(self.public_repair(cx, topic))
    }
    fn cancels_whole_account(&self) -> bool {
        self.private_drb.enabled
    }
    fn lists_whole_account(&self) -> bool {
        !self.private_drb.enabled
    }
    fn capabilities(&self) -> safe_cex_engine::Capabilities {
        safe_cex_engine::Capabilities {
            fill_history_time: safe_cex_engine::FillHistoryTime::SecondsOrMilliseconds,
            finite_command_numbers: true,
            finite_history_bounds: true,
            reject_order_history_filters: true,
            quantity_units: safe_cex_engine::QuantityUnits::NativePlacement,
            income_history: false,
            account: safe_cex_engine::AccountLookup::AfterLoad,
            leverage_query: safe_cex_engine::LeverageQuery::OnRead,
            nuke_account_cancel: true,
            fresh_positions: !self.options.spot_only,
            ..safe_cex_engine::Capabilities::BASE
        }
    }
    fn start(&mut self, cx: &mut Cx<'_, Pending>) {
        if self.signers.has_primary() {
            self.private_start(cx);
        } else {
            self.public_start(cx);
        }
    }
    fn on_open(&mut self, cx: &mut Cx<'_, Pending>, socket: SocketId) {
        if !self.drb_private_open(cx, socket) && !self.public_open(cx, socket) {
            self.private_on_open(cx, socket);
        }
    }
    fn on_message(&mut self, cx: &mut Cx<'_, Pending>, socket: SocketId, text: &str) {
        if !self.drb_private_message(cx, socket, text) && !self.public_message(cx, socket, text) {
            self.private_on_message(cx, socket, text);
        }
    }
    fn on_close(&mut self, cx: &mut Cx<'_, Pending>, socket: SocketId, _code: u16) {
        if !self.drb_private_close(cx, socket) && !self.public_close(cx, socket) {
            self.private_on_close(cx, socket);
        }
    }
    fn on_response(&mut self, cx: &mut Cx<'_, Pending>, pending: Pending, response: Response<'_>) {
        // Instrument error arrays are decoded by public_response before classifying availability.
        let intx = self.is_intx_startup_read(&pending)
            && !matches!(
                pending,
                Pending::Public(public::Request::Instruments { .. })
            );
        if unavailable(response.status) && self.fail_moved_intx_startup(cx, intx) {
            self.on_request_failed(cx, pending, INTX_MOVED);
            return;
        }
        match pending {
            Pending::Public(p) => self.public_response(cx, p, response),
            Pending::Account(p, read) => self.private_on_response(cx, p, read, response),
            Pending::Trading(p) => self.trading_response(cx, p, response),
            Pending::TradingDrb(p) => self.drb_trading_response(cx, p, response),
            Pending::History(p) => self.history_response(cx, p, response),
            Pending::PrivateDrb(p) => self.drb_private_response(cx, p, response),
        }
    }
    fn on_item(&mut self, cx: &mut Cx<'_, Pending>, pending: &mut Pending, item: &str) {
        match pending {
            Pending::Public(p) => self.public_item(cx, p, item),
            Pending::Account(p, _) => self.private_on_item(cx, p, item),
            Pending::Trading(_) | Pending::TradingDrb(_) => {}
            Pending::History(p) => self.history_item(cx, p, item),
            Pending::PrivateDrb(_) => {}
        }
    }
    fn on_request_failed(&mut self, cx: &mut Cx<'_, Pending>, pending: Pending, error: &str) {
        match pending {
            Pending::Public(p) => self.public_failed(cx, p, error),
            Pending::Account(p, _) => self.private_failed(cx, p, error),
            Pending::Trading(p) => self.trading_failed(cx, p, error),
            Pending::TradingDrb(p) => {
                self.drb_trading_failed(cx, p, safe_cex_engine::VenueError::new(error))
            }
            Pending::History(p) => self.history_failed(cx, p, error),
            Pending::PrivateDrb(p) => self.drb_private_failed(cx, p, error),
        }
    }
    fn on_sign_error(&mut self, cx: &mut Cx<'_, Pending>, pending: Pending, error: VenueError) {
        cx.with_startup_request_failure(pending, error, |cx, pending, error| match pending {
            Pending::Public(request) => self.public_failed(cx, request, error),
            Pending::Trading(request) => self.trading_unsent(cx, request, error),
            Pending::History(request) => self.history_unsent(cx, request, error),
            pending => self.fail_unsent(cx, pending, &error.message),
        });
    }
    fn on_http_failed(&mut self, cx: &mut Cx<'_, Pending>, pending: Pending, error: VenueError) {
        if let Pending::PrivateDrb(pending) = pending {
            self.drb_private_lost(
                cx,
                pending,
                &error.message,
                error.kind.unwrap_or(ErrorKind::Network),
            );
            return;
        }
        let intx = self.is_intx_startup_read(&pending);
        if matches!(error.kind, Some(ErrorKind::Network | ErrorKind::Timeout))
            && self.fail_moved_intx_startup(cx, intx)
        {
            self.on_request_failed(cx, pending, INTX_MOVED);
            return;
        }
        self.on_request_failed(cx, pending, &error.message);
    }
    fn on_timer(&mut self, cx: &mut Cx<'_, Pending>, timer: TimerId) {
        if !self.drb_trading_timer(cx, timer)
            && !self.drb_private_timer(cx, timer)
            && !self.rest_timer(cx, timer)
            && !self.public_timer(cx, timer)
        {
            self.private_on_timer(cx, timer);
        }
    }
    fn refresh_uncovered_orders(&mut self, cx: &mut Cx<'_, Pending>) {
        self.private_refresh_orders(cx);
    }
    fn on_command(&mut self, cx: &mut Cx<'_, Pending>, command: Command) {
        if let Command::FetchAccount { .. } = command {
            local_context::complete(
                cx,
                safe_cex_engine::request_context::Operation::Read,
                self.account_identity()
                    .map_err(safe_cex_engine::VenueError::new),
            );
            return;
        }
        let Some(command) = self.drb_history_command(cx, command) else {
            return;
        };
        if let Some(Command::Query { command, query }) = self
            .public_command(cx, command)
            .and_then(|command| self.drb_trading_command(cx, command))
            .and_then(|command| self.trading_command(cx, command))
        {
            self.history_start(cx, command, query);
        }
    }

    fn book(&self, symbol: &str) -> Option<&Book> {
        self.public
            .books
            .get(symbol)
            .filter(|b| b.live)
            .map(|b| &b.book)
    }
    fn books(&self) -> Box<dyn Iterator<Item = (&str, &Book)> + '_> {
        Box::new(self.public.books.iter().map(|(s, b)| (s.as_str(), &b.book)))
    }
}

#[cfg(test)]
#[path = "../tests/support/legacy_intx_moved.rs"]
mod legacy_intx_moved_tests;
