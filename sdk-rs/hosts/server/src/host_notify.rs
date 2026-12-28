//! DELEGATED residents' account transitions (AGT-37, REALTIME_EVENTS_v1 §6):
//! the account scope, the ids and the drafts the box's emit sites build. They
//! travel only on the event link, through its outbox (`event_link::Outbox`);
//! the v0 HTTP lane is gone. Every field is a typed v1 section or
//! shape-checked, so keys, tokens, order ids, labels and venue text cannot
//! reach an event, and amounts only in T1. See `DELEGATED_RETENTION.md`
//! "Host notification lane".
use safe_cex_engine::engine::Fill;
use safe_cex_engine::model::OrderSide;
use std::time::Duration;
use tealstreet_events::v1::{
    AccountBody, AccountEventV1, AccountKind, AccountRef, Correlation, EventClass, EventMeta,
    FillPush, ShutdownCause, ShutdownT0, Source, V1,
};

/// Drain/SIGTERM waits at most this long for queued transitions.
pub const RESTART_FLUSH: Duration = Duration::from_secs(3);
/// `delegated.shutdownWarning` fires this long before the retention deadline, once per lead.
pub const WARNING_LEADS: [Duration; 2] = [
    Duration::from_secs(12 * 60 * 60),
    Duration::from_secs(60 * 60),
];

const ACCOUNT_DOMAIN: &[u8] = b"tealstreet/host-notify/account/v1";
const FILL_DOMAIN: &[u8] = b"tealstreet/host-notify/fill/v1";
/// TEAL-160 per-fill push token; the mobile client hashes the same input.
pub const FILL_PUSH_DOMAIN: &[u8] = b"tealstreet/host-notify/fill-push/v2";
/// A burst with more fills than this sends no tokens, so the phone shows its push.
pub const MAX_FILL_TOKENS: usize = 16;
const MAX_LABEL: usize = 64;

/// Startup-only environment. An unset URL turns the whole lane off.
#[derive(Clone)]
pub struct Config {
    pub(crate) url: reqwest::Url,
    pub(crate) token: String,
    pub(crate) box_id: String,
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
    pub fn from_env() -> Result<Option<Self>, String> {
        let var = |name: &str| std::env::var(name).ok().filter(|value| !value.is_empty());
        Self::parse(
            var("TEALSTREET_HOST_NOTIFY_URL").as_deref(),
            var("TEALSTREET_HOST_NOTIFY_TOKEN").as_deref(),
            var("TEALSTREET_BOX").as_deref(),
            var("TEALSTREET_ROUTER_BOX_ID").as_deref(),
        )
    }

    pub fn parse(
        url: Option<&str>,
        token: Option<&str>,
        box_label: Option<&str>,
        router_box: Option<&str>,
    ) -> Result<Option<Self>, String> {
        let Some(url) = url else {
            return Ok(None);
        };
        let invalid_url = || {
            "TEALSTREET_HOST_NOTIFY_URL must be an https URL (http only for loopback)".to_owned()
        };
        let url = reqwest::Url::parse(url).map_err(|_| invalid_url())?;
        let loopback = matches!(url.host_str(), Some("127.0.0.1" | "localhost" | "[::1]"));
        if !(url.scheme() == "https" || url.scheme() == "http" && loopback)
            || !url.username().is_empty()
            || url.password().is_some()
            || url.fragment().is_some()
        {
            return Err(invalid_url());
        }
        let token = token
            .filter(|token| {
                token.len() <= 4096 && token.bytes().all(|byte| byte.is_ascii_graphic())
            })
            .ok_or("TEALSTREET_HOST_NOTIFY_TOKEN must be set to a visible-ASCII token when TEALSTREET_HOST_NOTIFY_URL is set")?;
        let box_id = box_label
            .or(router_box)
            .and_then(label)
            .ok_or("TEALSTREET_BOX or TEALSTREET_ROUTER_BOX_ID must name this box when TEALSTREET_HOST_NOTIFY_URL is set")?;
        Ok(Some(Self {
            url,
            token: token.to_owned(),
            box_id,
        }))
    }
}

/// Which account a notification is scoped to. The digest is opaque: the
/// gateway stores it for scoping and never pushes it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Scope {
    pub user: String,
    pub account_digest: String,
    pub venue: String,
    /// The venue account itself, the same for every user connected to it
    /// (`accounts::identity::venue_account`). Never sent; only `fill_key` uses it.
    pub venue_account: String,
    /// TEAL-160: the init's exchange and account names, which the phone that toasts the
    /// fill also knows. Without them a scope sends no fill push tokens.
    pub push_account: Option<PushAccount>,
}

/// The account a fill push token is namespaced by, exactly as the client's init named it:
/// order and execution ids repeat across venues and accounts (Binance spot client ids and
/// USD-M order ids), so a token without it could pair one account's toast with another's push.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PushAccount {
    pub exchange: String,
    pub account: String,
}

impl Scope {
    /// `registry_name` is the identity digest or the label; only its hash leaves the box.
    pub fn new(user: &str, venue: &str, registry_name: &str, venue_account: &str) -> Self {
        Self {
            user: user.to_owned(),
            account_digest: hex(&length_prefixed(
                ACCOUNT_DOMAIN,
                &[user, venue, registry_name],
            )),
            venue: label(venue).unwrap_or_else(|| "unknown".to_owned()),
            venue_account: venue_account.to_owned(),
            push_account: None,
        }
    }

    /// Namespaces this scope's fill push tokens by the init's exchange and account names.
    pub fn with_push_account(mut self, exchange: &str, account: &str) -> Self {
        self.push_account = Some(PushAccount {
            exchange: exchange.to_owned(),
            account: account.to_owned(),
        });
        self
    }
}

/// What an emit site supplies: the v1 body (T1 where the producer has
/// amounts; the outbox keeps it only under T1 interest) and its id key. The
/// scope, presence, clock and stream are added on the way out.
pub struct Draft {
    pub body: AccountBody,
    /// Unique per event and stable across retries; hashed, never sent.
    pub natural_key: String,
    /// Opaque collapse suffix; `None` collapses per account, or not at all for `risk.*`.
    pub collapse: Option<String>,
    pub source: Source,
    /// The venue's time for it, when the venue reported one.
    pub occurred_at: Option<u64>,
    /// The algo job it is about (`correlation.jobId`).
    pub job: Option<String>,
    /// A fill's TEAL-160 tokens.
    pub push: Option<FillPush>,
}

impl Draft {
    /// A draft with no venue time, job or push section.
    pub fn new(body: AccountBody, natural_key: String, source: Source) -> Self {
        Self {
            body,
            natural_key,
            collapse: None,
            source,
            occurred_at: None,
            job: None,
            push: None,
        }
    }

    /// The v1 transition; the outbox adds its stream and decides its T1.
    pub fn build(self, scope: &Scope, client_present: bool, observed_at: u64) -> AccountEventV1 {
        let kind = self.body.kind().expect("drafts name a catalog kind");
        // `risk.*` collapses only if its draft says so: one side's failure must not
        // replace another's on the phone.
        let suffix = self
            .collapse
            .or_else(|| (!kind.is_risk()).then(|| scope.account_digest[..16].to_owned()));
        AccountEventV1 {
            owner: scope.user.clone(),
            meta: EventMeta {
                v: V1,
                id: notification_id(&scope.user, &scope.account_digest, kind, &self.natural_key),
                class: EventClass::Transition,
                account: Some(AccountRef {
                    digest: scope.account_digest.clone(),
                    venue: scope.venue.clone(),
                }),
                stream: None,
                occurred_at: self.occurred_at,
                observed_at,
                source: self.source,
                correlation: self
                    .job
                    .filter(|job| valid_job(job))
                    .map(|job| Correlation {
                        job_id: Some(job),
                        ..Correlation::default()
                    }),
                causation: None,
                replayed: false,
                client_present: (!kind.is_risk()).then_some(client_present),
                // `valid_id` has no `.`: `delegated.shutdown` collapses as `delegated-shutdown`.
                collapse_key: suffix
                    .map(|suffix| format!("{}:{suffix}", kind.id_spelling().replace('.', "-"))),
            },
            body: self.body,
            push: self.push,
        }
    }
}

/// A job id fit for `correlation.jobId`: an opaque id, never free text.
fn valid_job(job: &str) -> bool {
    !job.is_empty()
        && job.len() <= 128
        && job
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"-_:".contains(&byte))
}

/// Only a plain market name; anything else is omitted, never truncated.
pub fn plain_symbol(symbol: &str) -> Option<String> {
    tealstreet_events::v1::valid_symbol(symbol).then(|| symbol.to_owned())
}

fn shutdown(cause: ShutdownCause, deadline: Option<u64>) -> ShutdownT0 {
    ShutdownT0 {
        cause: Some(cause),
        deadline,
    }
}

fn retention_cause(proxy_expired: bool) -> ShutdownCause {
    if proxy_expired {
        ShutdownCause::ProxyTokenExpired
    } else {
        ShutdownCause::NoClient48h
    }
}

/// Once per retention interval and lead. The lead is in the key only: the event's `deadline` says
/// how long is left, and a reader that knows one warning reads each of them.
pub fn shutdown_warning(proxy_expired: bool, deadline_ms: u64, lead: Duration) -> Draft {
    Draft::new(
        AccountBody::ShutdownWarning {
            t0: shutdown(retention_cause(proxy_expired), Some(deadline_ms)),
        },
        format!("{deadline_ms}:{}", lead.as_secs()),
        Source::System,
    )
}

/// Retention expiry, keyed by cause and the interval's deadline.
pub fn retention_shutdown(proxy_expired: bool, deadline_ms: u64) -> Draft {
    let name = if proxy_expired {
        "proxyTokenExpired"
    } else {
        "noClient48h"
    };
    Draft::new(
        AccountBody::Shutdown {
            t0: shutdown(retention_cause(proxy_expired), None),
        },
        format!("{name}:{deadline_ms}"),
        Source::System,
    )
}

/// Drain/SIGTERM disposal, keyed by this process incarnation.
pub fn restart_shutdown() -> Draft {
    Draft::new(
        AccountBody::Shutdown {
            t0: shutdown(ShutdownCause::ServerRestart, None),
        },
        format!("serverRestart:{}", crate::state::boot_id()),
        Source::System,
    )
}

/// A `risk.*` event (TEAL-984), keyed by this process incarnation and a counter: each is its own.
pub fn risk_event(source: Source, body: AccountBody) -> Draft {
    static EVENTS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let event = EVENTS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    Draft::new(body, format!("{}:{event}", crate::state::boot_id()), source)
}

/// `sha256(user \0 accountDigest \0 kind \0 naturalKey)` as 64 lowercase hex digits.
/// The events crate's `event_id`, the one construction the hub and router share.
pub fn notification_id(
    user: &str,
    account_digest: &str,
    kind: AccountKind,
    natural_key: &str,
) -> String {
    tealstreet_events::v1::event_id(user, account_digest, kind, natural_key)
}

/// One venue order's key, the same on every resident of that venue account and
/// no other: per-symbol order ids (Binance USDⓈ-M) and caller-chosen ids
/// (portfolio margin) repeat across accounts. The ids never leave the box.
pub fn fill_key(scope: &Scope, symbol: &str, order_id: &str) -> String {
    hex(&length_prefixed(
        FILL_DOMAIN,
        &[&scope.venue_account, &scope.venue, symbol, order_id],
    ))
}

/// One live fill exactly as its flush frame carries it, salted with the user and
/// namespaced by the account: `sha256(domain, user, exchange, account, symbol, order id,
/// event id, side, price bits, amount bits)`, first 16 bytes as hex. The phone derives the
/// same token from the fill it decoded on that account; the event id is the frame's
/// (`safe_cex_engine` `fill_output::event_id`).
pub fn fill_push_token(user: &str, account: &PushAccount, fill: &Fill) -> String {
    let event_id = fill.id.as_deref().unwrap_or(&fill.order_id);
    let side = match fill.side {
        OrderSide::Buy => "buy",
        OrderSide::Sell => "sell",
    };
    let mut input = FILL_PUSH_DOMAIN.to_vec();
    for part in [
        user,
        &account.exchange,
        &account.account,
        &fill.symbol,
        &fill.order_id,
        event_id,
        side,
    ] {
        input.extend_from_slice(&(part.len() as u64).to_be_bytes());
        input.extend_from_slice(part.as_bytes());
    }
    input.extend_from_slice(&fill.price.to_bits().to_be_bytes());
    input.extend_from_slice(&fill.amount.to_bits().to_be_bytes());
    hex(&safe_cex_crypto::sha256(&input)[..16])
}

/// An opaque 16-hex collapse/correlation key for a value that must never be sent.
pub fn opaque_key(account_digest: &str, value: &str) -> String {
    hex(&length_prefixed(ACCOUNT_DOMAIN, &[account_digest, value]))[..16].to_owned()
}

fn length_prefixed(domain: &[u8], parts: &[&str]) -> [u8; 32] {
    let mut input = domain.to_vec();
    for part in parts {
        input.extend_from_slice(&(part.len() as u64).to_be_bytes());
        input.extend_from_slice(part.as_bytes());
    }
    safe_cex_crypto::sha256(&input)
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn label(text: &str) -> Option<String> {
    (!text.is_empty()
        && text.len() <= MAX_LABEL
        && text
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte)))
    .then(|| text.to_owned())
}

#[cfg(test)]
#[path = "host_notify_tests.rs"]
mod tests;
