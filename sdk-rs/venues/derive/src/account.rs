//! Derive private account: subaccount selection, the `private/get_subaccount`
//! snapshot (positions, open orders and margin in one read) and the authenticated
//! `{subaccount}.orders|trades|balances` stream. A snapshot commits orders only
//! when no streamed order row landed while it was in flight.
use crate::venue::{Derive, Pending};
use safe_cex_engine::credential_selection::{SlotPolicy, Slots};
use safe_cex_engine::de::Number as N;
use safe_cex_engine::log::code;
use safe_cex_engine::model::*;
use safe_cex_engine::order_read_cover::{OrderReadMark, OrderReadScope};
use safe_cex_engine::request_context::{RetryPolicy, Scope};
use safe_cex_engine::selected_read::{
    AdmittedRead, ReadPolicy, ReadRequest, ReadRole, SelectedRead,
};
use safe_cex_engine::socket::Config;
use safe_cex_engine::socket_lifecycle::{
    AuthEvidence, AuthMode, AuthRecovery, Control, ControlPolicy, EncodedBatch, FeedId, FeedPolicy,
    Interest, Invalidation, LifecycleEvent, SocketError, TrafficPolicy,
};
use safe_cex_engine::startup::{MAX_RATE_LIMIT_PAUSE_MS, rate_limit_pause_ms};
use safe_cex_engine::store::MarketSetting;
use safe_cex_engine::{
    ControlFrame, Cx, ErrorKind, Fill, FillFinancials, Level, Method, Response, SocketChannel,
    SocketId, SocketSpec, TimerId, VenueError,
};
use serde::{Deserialize, Serialize};
use std::cell::Cell;
use std::collections::{HashSet, VecDeque};

const REFRESH_MS: f64 = 10_000.;
const SEEN_TRADES: usize = 4096;
/// `get_trigger_orders` and then `get_subaccount`'s open orders are the whole account. The lists
/// never overlap and an order only moves from the first to the second, by firing.
const ORDERS_READ: OrderReadScope<'static> = OrderReadScope::Account {
    key: "orders",
    account: &["orders"],
};

/// Derive gives every wallet one subaccount in this risk universe. It only holds deposits that
/// could not be applied and cannot trade.
/// https://docs.derive.xyz/trading/managers-and-risk-universes#the-fallback-universe
const FALLBACK_UNIVERSE: u64 = 0;

/// The snapshot's first list, waiting for the book orders.
pub struct TriggerRows {
    rows: Vec<Order>,
    /// Markets whose absences this list does not prove.
    unproven: Vec<String>,
    /// This list's release: the pair is as old as its first read.
    mark: Option<OrderReadMark>,
    orders_revision: u64,
}

#[derive(Default)]
pub(crate) struct Account {
    started: bool,
    pub(crate) subaccount: Option<u64>,
    pub(crate) feed: Option<FeedId>,
    socket: Option<SocketId>,
    authenticated: bool,
    rpc: Cell<u64>,
    snapshot_inflight: bool,
    snapshot_due: bool,
    /// Positions may have changed since the last subaccount read was asked for: asking for the
    /// next one withdraws the list's proof, and a read already in flight cannot restore it.
    pub(crate) positions_moved: bool,
    loaded: bool,
    refresh: Option<TimerId>,
    /// The venue rate-limited a read; `refresh` ends the wait it asked for.
    limited: bool,
    seen: HashSet<String>,
    seen_order: VecDeque<String>,
}

pub enum Request {
    Subaccounts {
        read: AdmittedRead,
    },
    /// Read only when the wallet lists several subaccounts, to leave out its fallback one.
    Portfolios {
        read: AdmittedRead,
        ids: Vec<u64>,
    },
    /// The snapshot's first read: untriggered trigger orders, which `open_orders` leaves out.
    Triggers {
        read: AdmittedRead,
        orders_revision: u64,
        startup: bool,
    },
    /// The snapshot's second read. The trigger orders wait here so both lists commit under one
    /// revision check; without them (`None`: that read failed) no orders commit.
    Snapshot {
        read: AdmittedRead,
        startup: bool,
        triggers: Option<TriggerRows>,
    },
}

impl Request {
    /// Native startup membership, sampled when the read was issued.
    pub(crate) fn startup(&self) -> bool {
        match self {
            Self::Subaccounts { .. } | Self::Portfolios { .. } => true,
            Self::Snapshot { startup, .. } | Self::Triggers { startup, .. } => *startup,
        }
    }
    fn read(&self) -> &AdmittedRead {
        match self {
            Self::Subaccounts { read }
            | Self::Portfolios { read, .. }
            | Self::Snapshot { read, .. }
            | Self::Triggers { read, .. } => read,
        }
    }
}

#[derive(Deserialize)]
struct Envelope<T> {
    result: Option<T>,
    error: Option<RpcError>,
}
#[derive(Deserialize)]
pub(crate) struct RpcError {
    #[serde(default)]
    pub(crate) code: i64,
    pub(crate) message: String,
}
#[derive(Deserialize)]
struct Subaccounts {
    subaccount_ids: Vec<u64>,
}
#[derive(Deserialize)]
struct Portfolio {
    subaccount_id: u64,
    risk_universe_id: u64,
    /// A placeholder row, whose universe is not the subaccount's.
    #[serde(default)]
    failed_to_fetch: bool,
}
#[derive(Deserialize)]
struct TriggerOrders {
    subaccount_id: u64,
    orders: Vec<WireOrder>,
}
#[derive(Deserialize)]
struct Subaccount {
    subaccount_id: u64,
    risk_universe_id: Option<u32>,
    subaccount_value: N,
    initial_margin: N,
    /// Derive could not build the portfolio: the lists are placeholders, not an empty account.
    #[serde(default)]
    failed_to_fetch: bool,
    positions: Vec<WirePosition>,
    open_orders: Vec<WireOrder>,
}
#[derive(Deserialize)]
struct WirePosition {
    instrument_name: String,
    instrument_type: String,
    amount: N,
    average_price: N,
    mark_value: N,
    unrealized_pnl: N,
    #[serde(default)]
    liquidation_price: Option<N>,
    #[serde(default)]
    leverage: Option<N>,
}
/// Begins the label of every reduce-only trigger this SDK sends. Derive's order rows never say
/// reduce-only but return the label, so any session can tell that stop closes (TEAL-1145).
pub(crate) const CLOSING_MARK: &str = "tsro:";
/// Whether the order closes, and the caller's own id in its label. Only triggers are sent marked:
/// on any other order the prefix is someone's own id, and that order can open a position.
pub(crate) fn read_label(label: &str, trigger: bool) -> (bool, Option<&str>) {
    let (closes, own) = match label.strip_prefix(CLOSING_MARK).filter(|_| trigger) {
        Some(own) => (true, own),
        None => (false, label),
    };
    (closes, Some(own).filter(|own| !own.is_empty()))
}
#[derive(Deserialize)]
pub(crate) struct WireOrder {
    pub(crate) order_id: String,
    pub(crate) instrument_name: String,
    direction: String,
    order_type: String,
    order_status: String,
    time_in_force: String,
    amount: N,
    filled_amount: N,
    limit_price: N,
    #[serde(default)]
    label: Option<String>,
    #[serde(default)]
    trigger_price: Option<N>,
    #[serde(default)]
    trigger_type: Option<String>,
    last_update_timestamp: N,
}
#[derive(Deserialize)]
struct WireTrade {
    trade_id: String,
    order_id: String,
    instrument_name: String,
    direction: String,
    trade_price: N,
    trade_amount: N,
    trade_fee: N,
    realized_pnl: N,
}
#[derive(Deserialize)]
struct Message<'a> {
    #[serde(default)]
    method: Option<&'a str>,
    #[serde(borrow, default)]
    params: Option<Params<'a>>,
    #[serde(default)]
    id: Option<IdRef<'a>>,
    #[serde(default)]
    error: Option<RpcError>,
}
#[derive(Deserialize)]
#[serde(untagged)]
enum IdRef<'a> {
    Number(#[allow(dead_code)] u64),
    Text(&'a str),
}
#[derive(Deserialize)]
struct Params<'a> {
    channel: &'a str,
    #[serde(borrow)]
    data: &'a serde_json::value::RawValue,
}
#[derive(Deserialize)]
struct LoginReply {
    #[serde(default)]
    result: Option<Vec<u64>>,
    #[serde(default)]
    error: Option<RpcError>,
}
#[derive(Serialize)]
struct Subscription<'a> {
    id: u64,
    method: &'a str,
    params: Channels<'a>,
}
#[derive(Serialize)]
struct Channels<'a> {
    channels: &'a [String],
}

fn private_policy() -> FeedPolicy {
    FeedPolicy {
        role: SocketChannel::Private,
        supervision: Config {
            connect_timeout_ms: 10_000.,
            auth_timeout_ms: Some(10_000.),
            idle_timeout_ms: 60_000.,
            ping_interval_ms: Some(30_000.),
            ..Config::default()
        },
        auth: AuthMode::Required,
        recovery: AuthRecovery::Reconnect,
        permanent_refusal_group: None,
        traffic: TrafficPolicy::AnyText,
        controls: ControlPolicy::Native,
        invalidation: Invalidation::None,
        subscription_interval_ms: 0.,
        close_floors: &[],
        data_silence: None,
    }
}

pub(crate) fn rpc_error(error: &RpcError, what: &str) -> VenueError {
    let kind = match error.code {
        // Authentication and session-key scope refusals.
        14_000..15_000 => ErrorKind::AuthInvalid,
        // A restricted region, or a disabled or blocked account: nothing about the key is wrong.
        16_000..17_000 => ErrorKind::Rejected,
        _ => ErrorKind::VenueUnavailable,
    };
    VenueError::new(format!("Derive {what} refused: {}", error.message))
        .kind(kind)
        .venue_code(error.code.to_string())
        .venue_message(error.message.clone())
}

/// The key, the account or the request itself was refused, so the same read cannot succeed.
/// -32700 and -32600 to -32602 are JSON-RPC's verdicts on the request as sent. They count only
/// at `startup`: a loaded account keeps its other reads.
pub(crate) fn refuses_account(error: &VenueError, startup: bool) -> bool {
    matches!(
        error.kind,
        Some(ErrorKind::AuthInvalid | ErrorKind::Rejected)
    ) || startup
        && matches!(
            error.venue_code.as_deref(),
            Some("-32700" | "-32600" | "-32601" | "-32602")
        )
}

/// The wait a rate-limited read asks for: Derive's error codes -32000 to -32099 with
/// `"data": "Retry after 3120 ms"`, or a plain HTTP 429.
/// https://docs.derive.xyz/reference/rate-limits
fn rate_limit(response: &Response<'_>) -> Option<f64> {
    let refusal = crate::trading::reply_error(response.body)
        .filter(|error| (-32_099..=-32_000).contains(&error.code));
    let Some(refusal) = refusal else {
        return Some(rate_limit_pause_ms(response, REFRESH_MS)).filter(|pause| *pause > 0.);
    };
    let asked = refusal.text().and_then(|data| {
        let ms = data.strip_prefix("Retry after ")?.strip_suffix(" ms")?;
        ms.parse::<f64>().ok()
    });
    Some(
        asked
            .filter(|ms| ms.is_finite() && *ms > 0.)
            .map_or(REFRESH_MS, |ms| ms.min(MAX_RATE_LIMIT_PAUSE_MS)),
    )
}

fn side(direction: &str) -> Option<OrderSide> {
    match direction {
        "buy" => Some(OrderSide::Buy),
        "sell" => Some(OrderSide::Sell),
        _ => None,
    }
}

impl Derive {
    pub(crate) fn private(&self) -> bool {
        !self.options.public_data_only
    }
    pub(crate) fn slots(&self) -> Slots<safe_cex_engine::signing::Identity> {
        Slots::new(
            self.options.credentials.clone(),
            None,
            SlotPolicy::default(),
        )
    }
    fn wallet(&self) -> String {
        self.options.wallet.clone().unwrap_or_default()
    }
    fn private_url(&self, method: &str) -> String {
        format!("{}/private/{method}", self.rest())
    }

    /// Queue one signed private read; refusal reports through the request path.
    fn private_read(&mut self, cx: &mut Cx<'_, Pending>, method: &str, body: String, kind: Kind) {
        let selected = SelectedRead::select(&self.slots(), ReadRole::Read { scope: None });
        let read = match SelectedRead::scoped(
            cx,
            selected,
            Scope::Background,
            ReadPolicy {
                timeout_ms: 20_000,
                pacing: None,
                retry: RetryPolicy::Never,
            },
        ) {
            Ok(read) => read,
            Err(_) => {
                // Nothing was queued, so no reply will clear the in-flight mark.
                if matches!(kind, Kind::Snapshot { .. } | Kind::Triggers) {
                    self.snapshot_ended(cx);
                }
                self.account_read_failed(cx, VenueError::new("Derive private read unavailable"));
                return;
            }
        };
        let url = self.private_url(method);
        let wallet = self.wallet();
        let current_revision = cx.store.orders_revision();
        let startup = !self.account.loaded;
        let request = ReadRequest {
            method: Method::Post,
            url: url.clone(),
            body: Some(body.clone()),
            stream: None,
        };
        let queued = read.queue(
            cx,
            request,
            |identity| {
                Box::new(crate::auth::Headers::new(
                    identity.clone(),
                    wallet,
                    url,
                    Some(body),
                ))
            },
            |read| {
                Pending::Account(match kind {
                    Kind::Subaccounts => Request::Subaccounts { read },
                    Kind::Portfolios { ids } => Request::Portfolios { read, ids },
                    Kind::Triggers => Request::Triggers {
                        read,
                        orders_revision: current_revision,
                        startup,
                    },
                    Kind::Snapshot { triggers } => Request::Snapshot {
                        read,
                        startup,
                        triggers,
                    },
                })
            },
        );
        if let Err((pending, error)) = queued {
            self.on_account_failed(cx, pending, &error.venue_error().message);
        }
    }

    pub(crate) fn account_start(&mut self, cx: &mut Cx<'_, Pending>) {
        if self.account.started || !self.private() {
            return;
        }
        self.account.started = true;
        cx.store.set_hedged(false);
        // A mistyped session key address would otherwise surface as a login refusal. An
        // unverified signing address (a host that started before setup settled) proves no mismatch.
        if let Some(claimed) = self.options.session_key.as_deref() {
            let own = cx
                .address_nonce_identities()
                .primary
                .as_ref()
                .and_then(|identity| identity.verified_signing_address().ok());
            if own.is_some_and(|own| Some(own) != crate::sign::parse_address(claimed).ok()) {
                cx.startup_failed(
                    VenueError::new("Derive session key address does not match the session key")
                        .kind(ErrorKind::InvalidInput),
                );
                return;
            }
        }
        match self.options.subaccount_id {
            Some(id) => self.account_subaccount(cx, id),
            None => self.wallet_read(cx, "get_subaccounts", Kind::Subaccounts),
        }
    }

    fn wallet_read(&mut self, cx: &mut Cx<'_, Pending>, method: &str, kind: Kind) {
        #[derive(Serialize)]
        struct Body<'a> {
            wallet: &'a str,
        }
        let wallet = self.wallet();
        let body = serde_json::to_string(&Body { wallet: &wallet }).expect("wallet body");
        self.private_read(cx, method, body, kind);
    }

    /// Several subaccounts could trade, so the user names one.
    fn ambiguous_subaccount(&self, cx: &mut Cx<'_, Pending>, ids: &[u64]) {
        let ids: Vec<String> = ids.iter().map(u64::to_string).collect();
        cx.startup_failed(
            VenueError::new(format!(
                "Derive wallet has several subaccounts ({}); enter one in the account's Subaccount field",
                ids.join(", ")
            ))
            .kind(ErrorKind::InvalidInput),
        );
    }

    fn account_subaccount(&mut self, cx: &mut Cx<'_, Pending>, id: u64) {
        self.account.subaccount = Some(id);
        if let Err(error) = self.connect_private(cx) {
            cx.notice(
                Level::Warn,
                code::STREAM_UNAVAILABLE,
                format!("Derive private socket unavailable: {error:?}"),
            );
        }
        self.request_snapshot(cx);
        self.account.refresh = Some(cx.set_poll_timer(REFRESH_MS));
    }

    pub(crate) fn request_snapshot(&mut self, cx: &mut Cx<'_, Pending>) {
        let Some(id) = self.account.subaccount else {
            return;
        };
        if self.account.positions_moved {
            cx.store.invalidate_positions();
        }
        if self.account.snapshot_inflight || self.account.limited {
            self.account.snapshot_due = true;
            return;
        }
        self.account.snapshot_inflight = true;
        self.account.snapshot_due = false;
        self.private_read(
            cx,
            "get_trigger_orders",
            format!(r#"{{"subaccount_id":{id}}}"#),
            Kind::Triggers,
        );
    }

    /// The snapshot's second read, sent after a failed first one too: positions and balance
    /// do not wait for the trigger list.
    fn read_subaccount(&mut self, cx: &mut Cx<'_, Pending>, triggers: Option<TriggerRows>) {
        let id = self.account.subaccount.unwrap_or_default();
        self.account.positions_moved = false;
        self.private_read(
            cx,
            "get_subaccount",
            format!(r#"{{"subaccount_id":{id}}}"#),
            Kind::Snapshot { triggers },
        );
    }

    /// The snapshot is over. Until one commits its positions, a missing row proves nothing.
    fn snapshot_ended(&mut self, cx: &mut Cx<'_, Pending>) {
        self.account.snapshot_inflight = false;
        cx.store.invalidate_positions();
    }

    fn connect_private(&mut self, cx: &mut Cx<'_, Pending>) -> Result<(), SocketError> {
        let feed = match self.account.feed {
            Some(feed) => feed,
            None => {
                let feed = cx.register_socket_feed(private_policy())?;
                self.account.feed = Some(feed);
                feed
            }
        };
        if cx.socket_epoch(feed).is_some() {
            return Ok(());
        }
        self.account.authenticated = false;
        let epoch = cx.connect_socket(feed, SocketSpec::new(self.ws()))?;
        self.account.socket = Some(epoch.socket());
        cx.set_socket_interests(feed, self.private_interests())?;
        Ok(())
    }

    fn private_interests(&self) -> Vec<Interest> {
        let Some(id) = self.account.subaccount else {
            return vec![];
        };
        ["orders", "trades", "balances"]
            .into_iter()
            .map(|channel| Interest::from_wire_args(format!("{id}.{channel}")))
            .collect()
    }

    pub(crate) fn is_private_feed(&self, feed: FeedId) -> bool {
        self.account.feed == Some(feed)
    }
    pub(crate) fn is_private_socket(&self, socket: SocketId) -> bool {
        self.account.socket == Some(socket)
    }

    pub(crate) fn private_control(&self, text: &str) -> Control {
        if text == "pong" {
            return Control::Pong;
        }
        let Ok(message) = serde_json::from_str::<Message<'_>>(text) else {
            return Control::Other;
        };
        if !matches!(message.id, Some(IdRef::Text(crate::auth::LOGIN_ID))) {
            return Control::Other;
        }
        let Ok(reply) = serde_json::from_str::<LoginReply>(text) else {
            return Control::Auth(AuthEvidence::Malformed);
        };
        Control::Auth(match (reply.result, reply.error) {
            (_, Some(error)) => AuthEvidence::Rejected(rpc_error(&error, "login")),
            (Some(ids), None)
                if self
                    .account
                    .subaccount
                    .is_some_and(|id| ids.is_empty() || ids.contains(&id)) =>
            {
                AuthEvidence::Accepted
            }
            (Some(_), None) => AuthEvidence::Rejected(
                VenueError::new("Derive session key is not authorized for this subaccount")
                    .kind(ErrorKind::AuthInvalid),
            ),
            (None, None) => AuthEvidence::Malformed,
        })
    }

    pub(crate) fn private_socket_event(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        event: LifecycleEvent,
    ) -> Result<(), SocketError> {
        match event {
            LifecycleEvent::Opened(epoch) => {
                self.account.socket = Some(epoch.socket());
                self.account.authenticated = false;
                self.account.rpc.set(0);
                let Some(identity) = self.options.credentials.clone() else {
                    cx.close(epoch.socket());
                    return Ok(());
                };
                cx.send_signed(
                    epoch.socket(),
                    ControlFrame::authentication(String::new()),
                    Box::new(crate::auth::WsLogin::new(
                        identity,
                        self.wallet(),
                        self.ws_host(),
                    )),
                );
            }
            LifecycleEvent::Authenticated { .. } => {
                self.account.authenticated = true;
                // The stream may have missed rows while disconnected.
                self.request_snapshot(cx);
            }
            LifecycleEvent::AuthFailure {
                evidence, terminal, ..
            } => {
                let error = match evidence {
                    AuthEvidence::Rejected(error) => error,
                    _ => VenueError::new("Derive malformed login acknowledgement"),
                };
                cx.notice(
                    Level::Error,
                    code::for_startup_error(&error),
                    &error.message,
                );
                if terminal && !self.account.loaded {
                    cx.startup_failed(error);
                }
            }
            LifecycleEvent::Ping(epoch) => cx.send(epoch.socket(), ControlFrame::heartbeat("ping")),
            LifecycleEvent::Reconnect(_) => self.connect_private(cx)?,
            LifecycleEvent::Retired { .. } => {
                self.account.socket = None;
                self.account.authenticated = false;
            }
            _ => {}
        }
        Ok(())
    }

    pub(crate) fn encode_private_interests(
        &self,
        subscribe: bool,
        interests: &[Interest],
        emit: &mut dyn FnMut(EncodedBatch) -> Result<(), SocketError>,
    ) -> Result<(), SocketError> {
        if interests.is_empty() {
            return Ok(());
        }
        let id = self
            .account
            .rpc
            .get()
            .checked_add(1)
            .ok_or(SocketError::Capacity)?;
        let channels: Vec<String> = interests.iter().map(|i| i.wire_args.to_string()).collect();
        let text = serde_json::to_string(&Subscription {
            id,
            method: if subscribe {
                "subscribe"
            } else {
                "unsubscribe"
            },
            params: Channels {
                channels: &channels,
            },
        })
        .map_err(|_| SocketError::InvalidInterest)?;
        emit(EncodedBatch {
            text,
            covered_keys: interests.iter().map(|i| i.key.clone()).collect(),
        })?;
        self.account.rpc.set(id);
        Ok(())
    }

    pub(crate) fn private_message(&mut self, cx: &mut Cx<'_, Pending>, text: &str) {
        if text == "pong" {
            return;
        }
        let Ok(message) = serde_json::from_str::<Message<'_>>(text) else {
            #[derive(Deserialize)]
            struct Topic<'a> {
                #[serde(borrow)]
                params: Channel<'a>,
            }
            #[derive(Deserialize)]
            struct Channel<'a> {
                channel: &'a str,
            }
            // The update is lost, so the list proves nothing until it is read again.
            if serde_json::from_str::<Topic<'_>>(text).is_ok_and(|event| {
                event.params.channel.ends_with(".balances")
                    || event.params.channel.ends_with(".trades")
            }) {
                self.account.positions_moved = true;
                self.request_snapshot(cx);
            }
            return;
        };
        if message.id.is_some() {
            if let Some(error) = message.error {
                cx.notice(
                    Level::Warn,
                    code::SUBSCRIPTION_REJECTED,
                    format!("Derive private subscription rejected: {}", error.message),
                );
            }
            return;
        }
        let (Some("subscription"), Some(params), Some(id)) =
            (message.method, message.params, self.account.subaccount)
        else {
            return;
        };
        let Some(channel) = params
            .channel
            .strip_prefix(id.to_string().as_str())
            .and_then(|rest| rest.strip_prefix('.'))
        else {
            return;
        };
        match channel {
            "orders" => self.stream_orders(cx, params.data.get()),
            "trades" => self.stream_trades(cx, params.data.get()),
            // Despite its name this channel also reports position changes, such as a liquidation.
            "balances" => {
                self.account.positions_moved = true;
                self.request_snapshot(cx);
            }
            _ => {}
        }
    }

    fn stream_orders(&mut self, cx: &mut Cx<'_, Pending>, data: &str) {
        let Ok(rows) = serde_json::from_str::<Vec<WireOrder>>(data) else {
            cx.notice(
                Level::Warn,
                code::SNAPSHOT_DISCARDED,
                "Malformed Derive order update",
            );
            self.request_snapshot(cx);
            return;
        };
        for row in rows {
            let Some(order) = self.order_row(cx, &row) else {
                continue;
            };
            match order.status {
                OrderStatus::Open => cx.store.upsert_order(order),
                _ => {
                    cx.store.remove_orders(&[order.id.as_str()]);
                    cx.order_ended(&order.id);
                }
            }
        }
    }

    fn stream_trades(&mut self, cx: &mut Cx<'_, Pending>, data: &str) {
        self.account.positions_moved = true;
        let Ok(rows) = serde_json::from_str::<Vec<WireTrade>>(data) else {
            cx.notice(
                Level::Warn,
                code::SNAPSHOT_DISCARDED,
                "Malformed Derive trade update",
            );
            self.request_snapshot(cx);
            return;
        };
        for row in rows {
            let (Some(market), Some(side)) = (
                cx.store
                    .market_by_id(&row.instrument_name)
                    .filter(|market| market.is_read_only != Some(true)),
                side(&row.direction),
            ) else {
                continue;
            };
            if !self.account.seen.insert(row.trade_id.clone()) {
                continue;
            }
            self.account.seen_order.push_back(row.trade_id.clone());
            if self.account.seen_order.len() > SEEN_TRADES
                && let Some(old) = self.account.seen_order.pop_front()
            {
                self.account.seen.remove(&old);
            }
            let symbol = market.symbol.clone();
            cx.fill_with_financials(
                Fill {
                    id: Some(row.trade_id),
                    order_id: row.order_id,
                    symbol,
                    side,
                    price: row.trade_price.0,
                    amount: row.trade_amount.0,
                },
                FillFinancials {
                    realized_pnl: Some(row.realized_pnl.0),
                    fee: Some(row.trade_fee.0),
                },
            );
        }
        self.request_snapshot(cx);
    }

    pub(crate) fn order_row(&self, cx: &Cx<'_, Pending>, row: &WireOrder) -> Option<Order> {
        let market = cx
            .store
            .market_by_id(&row.instrument_name)
            .filter(|market| market.is_read_only != Some(true))?;
        let side = side(&row.direction)?;
        let status = match row.order_status.as_str() {
            "open" | "untriggered" => OrderStatus::Open,
            "filled" => OrderStatus::Closed,
            "cancelled" | "rejected" | "expired" => OrderStatus::Canceled,
            _ => return None,
        };
        let trigger = row.trigger_price.map(|n| n.0).filter(|p| *p > 0.);
        let kind = match (row.trigger_type.as_deref(), trigger) {
            (Some("stoploss"), Some(_)) => OrderType::StopLoss,
            (Some("takeprofit"), Some(_)) => OrderType::TakeProfit,
            (Some(_), Some(_)) => OrderType::Conditional,
            _ if row.order_type == "market" => OrderType::Market,
            _ => OrderType::Limit,
        };
        let time_in_force = match row.time_in_force.as_str() {
            "gtc" => Some(TimeInForce::GoodTillCancel),
            "post_only" => Some(TimeInForce::PostOnly),
            "ioc" => Some(TimeInForce::ImmediateOrCancel),
            "fok" => Some(TimeInForce::FillOrKill),
            _ => None,
        };
        let (closes, own_id) = read_label(
            row.label.as_deref().unwrap_or_default(),
            row.trigger_type.as_deref().is_some_and(|t| !t.is_empty()),
        );
        Some(Order {
            id: row.order_id.clone(),
            parent_id: None,
            status,
            symbol: market.symbol.clone(),
            kind,
            side,
            price: trigger.unwrap_or(row.limit_price.0),
            amount: row.amount.0,
            filled: row.filled_amount.0,
            remaining: (row.amount.0 - row.filled_amount.0).max(0.),
            reduce_only: closes,
            close: None,
            client_order_id: own_id.map(str::to_owned),
            time_in_force,
            last_update: row.last_update_timestamp.0,
            trigger_type: None,
            take_profit: None,
            stop_loss: None,
            extra: None,
        })
    }

    fn position_row(&self, cx: &Cx<'_, Pending>, row: &WirePosition) -> Option<Position> {
        if row.instrument_type != "perp" || row.amount.0 == 0. {
            return None;
        }
        let market = cx.store.market_by_id(&row.instrument_name)?;
        Some(Position {
            id: market.symbol.clone(),
            symbol: market.symbol.clone(),
            side: if row.amount.0 > 0. {
                PositionSide::Long
            } else {
                PositionSide::Short
            },
            entry_price: row.average_price.0,
            notional: row.mark_value.0.abs(),
            leverage: row.leverage.map(|n| n.0).filter(|l| *l > 0.).unwrap_or(1.),
            margin_type: Some(MarginType::Cross),
            position_mode: Some(PositionMode::Oneway),
            unrealized_pnl: row.unrealized_pnl.0,
            realized_pnl: None,
            contracts: row.amount.0.abs(),
            liquidation_price: row.liquidation_price.map_or(0., |n| n.0.max(0.)),
            margin_size: None,
            last_update: None,
        })
    }

    pub(crate) fn account_response(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        job: Request,
        response: Response<'_>,
    ) {
        if cx.validate_http_context(job.read().context()).is_err() {
            match job {
                Request::Snapshot { .. } | Request::Triggers { .. } => self.snapshot_ended(cx),
                Request::Subaccounts { .. } | Request::Portfolios { .. } => {
                    self.retry_selection(cx)
                }
            }
            return;
        }
        let _ = cx.finish_http_context(job.read().context());
        if let Some(pause) = rate_limit(&response) {
            return self.account_limited(cx, pause);
        }
        match job {
            Request::Subaccounts { .. } => {
                let parsed = serde_json::from_str::<Envelope<Subaccounts>>(response.body);
                let ids = match parsed {
                    Ok(Envelope {
                        error: Some(error), ..
                    }) => {
                        return self.account_read_failed(cx, rpc_error(&error, "subaccount read"));
                    }
                    Ok(Envelope {
                        result: Some(result),
                        ..
                    }) if (200..300).contains(&response.status) => result.subaccount_ids,
                    _ => {
                        return self.account_read_failed(
                            cx,
                            VenueError::new(format!(
                                "Derive subaccount read failed (HTTP {})",
                                response.status
                            )),
                        );
                    }
                };
                match ids.as_slice() {
                    [id] => self.account_subaccount(cx, *id),
                    [] => cx.startup_failed(
                        VenueError::new("Derive wallet has no subaccount; deposit on Derive first")
                            .kind(ErrorKind::InvalidInput),
                    ),
                    _ => self.wallet_read(cx, "get_all_portfolios", Kind::Portfolios { ids }),
                }
            }
            Request::Portfolios { mut ids, .. } => {
                match serde_json::from_str::<Envelope<Vec<Portfolio>>>(response.body) {
                    Ok(Envelope {
                        result: Some(rows), ..
                    }) if (200..300).contains(&response.status) => ids.retain(|id| {
                        !rows.iter().any(|row| {
                            row.subaccount_id == *id
                                && row.risk_universe_id == FALLBACK_UNIVERSE
                                && !row.failed_to_fetch
                        })
                    }),
                    // Refused, so the fallback cannot be told apart: the user names one.
                    Ok(Envelope { error: Some(_), .. }) => {}
                    _ => {
                        return self.account_read_failed(
                            cx,
                            VenueError::new(format!(
                                "Derive subaccount read failed (HTTP {})",
                                response.status
                            )),
                        );
                    }
                }
                match ids.as_slice() {
                    [id] => self.account_subaccount(cx, *id),
                    ids => self.ambiguous_subaccount(cx, ids),
                }
            }
            Request::Triggers {
                orders_revision, ..
            } => {
                let parsed = serde_json::from_str::<Envelope<TriggerOrders>>(response.body);
                let triggers = match parsed {
                    Ok(Envelope {
                        result: Some(row), ..
                    }) if (200..300).contains(&response.status)
                        && Some(row.subaccount_id) == self.account.subaccount =>
                    {
                        let mut unproven = vec![];
                        Some(TriggerRows {
                            rows: self.open_rows(cx, &row.orders, &mut unproven),
                            unproven,
                            mark: cx.order_read_mark(),
                            orders_revision,
                        })
                    }
                    Ok(Envelope {
                        error: Some(error), ..
                    }) => {
                        let error = rpc_error(&error, "trigger order read");
                        let refused = refuses_account(&error, !self.account.loaded);
                        self.account_read_failed(cx, error);
                        if refused {
                            self.snapshot_ended(cx);
                            return;
                        }
                        None
                    }
                    _ => {
                        self.account_read_failed(
                            cx,
                            VenueError::new(format!(
                                "Derive trigger order read failed (HTTP {})",
                                response.status
                            )),
                        );
                        None
                    }
                };
                self.read_subaccount(cx, triggers);
            }
            Request::Snapshot { triggers, .. } => {
                self.snapshot_ended(cx);
                let parsed = serde_json::from_str::<Envelope<Subaccount>>(response.body);
                match parsed {
                    Ok(Envelope {
                        result: Some(row), ..
                    }) if (200..300).contains(&response.status)
                        && !row.failed_to_fetch
                        && Some(row.subaccount_id) == self.account.subaccount =>
                    {
                        self.option_markets.universe = row.risk_universe_id;
                        self.load_option_catalogue(cx);
                        self.commit_snapshot(cx, &row);
                        if let Some(triggers) = triggers {
                            self.commit_orders(cx, &row.open_orders, triggers);
                            self.account.loaded = true;
                        }
                    }
                    Ok(Envelope {
                        error: Some(error), ..
                    }) => self.account_read_failed(cx, rpc_error(&error, "account read")),
                    _ => self.account_read_failed(
                        cx,
                        VenueError::new(format!(
                            "Derive account read failed (HTTP {})",
                            response.status
                        )),
                    ),
                }
                if self.account.snapshot_due {
                    self.request_snapshot(cx);
                }
            }
        }
    }

    /// Publishes both order lists with the cover they prove, or reads again when overtaken.
    fn commit_orders(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        book: &[WireOrder],
        triggers: TriggerRows,
    ) {
        if cx.store.orders_revision() != triggers.orders_revision {
            // A streamed row is newer than this read; read again for a clean list.
            self.account.snapshot_due = true;
            return;
        }
        let mut unproven = triggers.unproven;
        let mut rows = self.open_rows(cx, book, &mut unproven);
        // A trigger that fired between the reads is in both lists; its book row is the newer.
        for trigger in triggers.rows {
            if !rows.iter().any(|row| row.id == trigger.id) {
                rows.push(trigger);
            }
        }
        // A write answered while the pair was out may have added an order neither lists; it
        // asked for the read that follows.
        if self.account.snapshot_due {
            unproven.push(String::new());
        }
        let clean = triggers
            .mark
            .and_then(|mark| {
                cx.commit_orders_read_from(mark, ORDERS_READ, |_| true, rows, &unproven)
            })
            .is_some_and(|refused| refused.is_empty());
        self.account.snapshot_due |= !clean;
        cx.store.set_orders_loaded();
    }

    /// Commits positions, balance and settings.
    fn commit_snapshot(&mut self, cx: &mut Cx<'_, Pending>, row: &Subaccount) {
        let positions: Vec<Position> = row
            .positions
            .iter()
            .filter_map(|p| self.position_row(cx, p))
            .collect();
        // Leverage is per position on Derive; a closed market keeps its last setting.
        let settings: Vec<(u32, MarketSetting)> = cx
            .store
            .markets()
            .iter()
            .enumerate()
            .filter_map(|(index, market)| {
                positions
                    .iter()
                    .find(|p| p.symbol == market.symbol)
                    .map(|p| MarketSetting {
                        leverage: p.leverage,
                        margin_type: Some(MarginType::Cross),
                        ..MarketSetting::default()
                    })
                    .or_else(|| cx.store.setting(&market.symbol))
                    .map(|setting| (index as u32, setting))
            })
            .collect();
        if settings.iter().any(|(index, setting)| {
            cx.store
                .setting(&cx.store.markets()[*index as usize].symbol)
                != Some(*setting)
        }) {
            cx.store.set_settings(settings);
        }
        let upnl = positions.iter().map(|p| p.unrealized_pnl).sum::<f64>();
        let total = row.subaccount_value.0;
        let free = row.initial_margin.0.max(0.);
        // An unported instrument, an unlisted market or a zero size that still carries value is
        // exposure the table does not show.
        let mut unreadable = Vec::new();
        let missing: Vec<String> = row
            .positions
            .iter()
            .filter_map(|p| {
                let listed = cx.store.market_by_id(&p.instrument_name).is_some();
                let shown = if p.amount.0 == 0. {
                    p.mark_value.0 == 0.
                } else {
                    p.instrument_type == "perp" && listed
                };
                (!shown).then(|| match listed {
                    true => {
                        unreadable.push(p.instrument_name.to_string());
                        String::new()
                    }
                    false => p.instrument_name.to_string(),
                })
            })
            .collect();
        for name in unreadable {
            cx.position_unreadable(&name);
        }
        cx.store.set_positions(positions);
        cx.store
            .reconcile_positions_except(!self.account.positions_moved, &missing);
        cx.store.set_balance(Balance {
            used: (total - free).max(0.),
            free,
            total,
            upnl,
        });
    }

    /// The open orders of one list; a carried row that is not one leaves its market unproven.
    fn open_rows(
        &self,
        cx: &Cx<'_, Pending>,
        rows: &[WireOrder],
        unproven: &mut Vec<String>,
    ) -> Vec<Order> {
        rows.iter()
            .filter_map(|row| {
                let order = self
                    .order_row(cx, row)
                    .filter(|order| order.status == OrderStatus::Open);
                if order.is_none() {
                    // The cover never speaks for a market this client does not carry, such as
                    // an option; a row naming no market might be on a carried one.
                    match cx.store.market_by_id(&row.instrument_name) {
                        Some(market) if market.is_read_only == Some(true) => {}
                        Some(market) => unproven.push(market.symbol.clone()),
                        None if row.instrument_name.is_empty() => unproven.push(String::new()),
                        None => {}
                    }
                }
                order
            })
            .collect()
    }

    pub(crate) fn on_account_failed(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        pending: Pending,
        error: &str,
    ) {
        let Pending::Account(job) = pending else {
            return;
        };
        let _ = cx.finish_http_context(job.read().context());
        if matches!(job, Request::Snapshot { .. }) {
            self.snapshot_ended(cx);
        }
        self.account_read_failed(
            cx,
            VenueError::new(format!("Derive account read failed: {error}")),
        );
        if matches!(job, Request::Triggers { .. }) {
            self.read_subaccount(cx, None);
            return;
        }
        // A read asked for meanwhile is still owed; asking clears it, so this cannot repeat.
        if self.account.snapshot_due {
            self.request_snapshot(cx);
        }
    }

    /// The notice carries the venue's own words: without them a refusal reads as a slow load.
    fn account_read_failed(&mut self, cx: &mut Cx<'_, Pending>, error: VenueError) {
        cx.notice(Level::Warn, code::REQUEST_FAILED, &error.message);
        if !self.account.loaded && refuses_account(&error, true) {
            cx.startup_failed(error);
            return;
        }
        self.retry_selection(cx);
    }

    /// No account read goes out until the wait is over. The refresh timer then reads the whole
    /// pair again, which also answers anything asked for meanwhile.
    fn account_limited(&mut self, cx: &mut Cx<'_, Pending>, pause: f64) {
        cx.notice(
            Level::Warn,
            code::RATE_LIMITED,
            format!("Derive rate-limited an account read; reading again in {pause} ms"),
        );
        self.snapshot_ended(cx);
        self.account.limited = true;
        if self.account.subaccount.is_none() {
            self.account.started = false;
        }
        if let Some(timer) = self.account.refresh.take() {
            cx.clear_timer(timer);
        }
        self.account.refresh = Some(cx.set_timer(pause));
    }

    /// Selection ended without a subaccount; the next refresh tick retries it.
    fn retry_selection(&mut self, cx: &mut Cx<'_, Pending>) {
        if self.account.subaccount.is_none() {
            self.account.started = false;
            self.account.refresh = Some(cx.set_poll_timer(REFRESH_MS));
        }
    }

    pub(crate) fn account_timer(&mut self, cx: &mut Cx<'_, Pending>, timer: TimerId) -> bool {
        if self.account.refresh != Some(timer) {
            return false;
        }
        self.account.limited = false;
        if self.account.subaccount.is_none() {
            self.account.refresh = None;
            self.account_start(cx);
        } else {
            self.account.refresh = Some(cx.set_poll_timer(REFRESH_MS));
            self.request_snapshot(cx);
        }
        true
    }
}

enum Kind {
    Subaccounts,
    Portfolios { ids: Vec<u64> },
    Triggers,
    Snapshot { triggers: Option<TriggerRows> },
}
