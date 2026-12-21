//! The resident's farthest-bracket folds (REALTIME_EVENTS_v1 §14, TEAL-837).
//!
//! Before a governed opening the client host folds each bracket into the trader's
//! `enforced_risk_farthest_brackets` record and waits for the acknowledgement. The resident does
//! the same through the web app's box route: fold only, never clear, under the per-box bearer and
//! the router-signed dispatch envelope it was handed, which the route verifies with the router's
//! public key and folds for that envelope's owner only. The record is keyed by account label, the
//! envelope by digest, so the resident folds under every label the box knows for the account, all
//! in one request: one round trip, measured. Contract:
//! `docs/plans/callers/teal-837-farthest-bracket-fold.md`.
use serde::Deserialize;
use serde_json::{Value, json};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, Instant};

pub const URL_ENV: &str = "TEALSTREET_FARTHEST_BRACKET_URL";
pub const TOKEN_ENV: &str = "TEALSTREET_FARTHEST_BRACKET_TOKEN";
/// The web host's own fold timeout (`enforcedRiskFarthestBrackets.ts` `TIMEOUT_MS`).
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
/// More labels than this refuses the opening rather than folding a subset.
pub const MAX_LABELS: usize = 32;
/// The route's answer is one small record per fold.
const RESPONSE_MAX: usize = 64 * 1024;
/// The route's own bounds (`farthest-brackets/route.ts`).
const ACCOUNT_MAX: usize = 256;
const SYMBOL_MAX: usize = 128;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Side {
    Long,
    Short,
}

impl Side {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Long => "long",
            Self::Short => "short",
        }
    }

    /// Whether `price` is at least as far from entry as `than` on this side.
    fn at_least_as_far(self, price: f64, than: f64) -> bool {
        match self {
            Self::Long => price <= than,
            Self::Short => price >= than,
        }
    }
}

/// One stop an opening carries, guarding the side it opens.
#[derive(Clone, Debug, PartialEq)]
pub struct Bracket {
    pub symbol: String,
    pub side: Side,
    pub price: f64,
}

/// The farthest stop the record now holds for one side, across every label folded.
#[derive(Clone, Debug, PartialEq)]
pub struct Farthest {
    pub symbol: String,
    pub side: Side,
    pub price: f64,
}

/// Every fold acknowledged.
#[derive(Clone, Debug, PartialEq)]
pub struct Folded {
    pub farthest: Vec<Farthest>,
    pub labels: usize,
    pub round_trip: Duration,
}

/// Why the folds were not all acknowledged. Each refuses the opening.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Unacknowledged {
    /// No route URL or bearer on this box.
    Unconfigured,
    NoLabels,
    TooManyLabels,
    /// The envelope expires before a fold could be acknowledged.
    Expired,
    Timeout,
    Transport,
    Status(u16),
    /// The answer is not one valid record per fold, in order.
    Malformed,
}

impl Unacknowledged {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Unconfigured => "unconfigured",
            Self::NoLabels => "noLabels",
            Self::TooManyLabels => "tooManyLabels",
            Self::Expired => "expired",
            Self::Timeout => "timeout",
            Self::Transport => "transport",
            Self::Status(_) => "status",
            Self::Malformed => "malformed",
        }
    }
}

/// `(status, body)` or a transport failure. The error never carries the URL.
pub type Transport = Arc<
    dyn Fn(Vec<u8>, Duration) -> Pin<Box<dyn Future<Output = Result<(u16, Vec<u8>), ()>> + Send>>
        + Send
        + Sync,
>;

pub struct Folder {
    transport: Transport,
}

impl Folder {
    pub fn new(transport: Transport) -> Self {
        Self { transport }
    }

    /// Folds every bracket under every label in one request and waits for each record.
    pub async fn fold(
        &self,
        envelope: &str,
        signature: &str,
        labels: &[String],
        brackets: &[Bracket],
        expires_at_ms: u64,
        now_ms: u64,
    ) -> Result<Folded, Unacknowledged> {
        if labels.is_empty() {
            return Err(Unacknowledged::NoLabels);
        }
        if labels.len() > MAX_LABELS {
            return Err(Unacknowledged::TooManyLabels);
        }
        // A label or bracket the route's schema refuses would refuse the whole request there.
        if labels
            .iter()
            .any(|label| label.is_empty() || label.len() > ACCOUNT_MAX)
            || brackets.iter().any(|bracket| {
                bracket.symbol.is_empty()
                    || bracket.symbol.len() > SYMBOL_MAX
                    || !(bracket.price.is_finite() && bracket.price > 0.0)
            })
        {
            return Err(Unacknowledged::Malformed);
        }
        // The route folds only before the envelope expires, so waiting past it is pointless.
        let left = expires_at_ms.saturating_sub(now_ms);
        if left == 0 {
            return Err(Unacknowledged::Expired);
        }
        let timeout = REQUEST_TIMEOUT.min(Duration::from_millis(left));
        let folds: Vec<(&str, &Bracket)> = labels
            .iter()
            .flat_map(|label| {
                brackets
                    .iter()
                    .map(move |bracket| (label.as_str(), bracket))
            })
            .collect();
        let body = json!({
            "envelope": envelope,
            "signature": signature,
            "folds": folds
                .iter()
                .map(|(account, bracket)| json!({
                    "account": account,
                    "symbol": bracket.symbol,
                    "side": bracket.side.as_str(),
                    "price": bracket.price,
                }))
                .collect::<Vec<_>>(),
        });
        let started = Instant::now();
        let send = (self.transport)(body.to_string().into_bytes(), timeout);
        let answer = tokio::time::timeout(timeout, send).await;
        let round_trip = started.elapsed();
        let (status, body) = match answer {
            Err(_) => return Err(Unacknowledged::Timeout),
            Ok(Err(())) => return Err(Unacknowledged::Transport),
            Ok(Ok(answer)) => answer,
        };
        if status != 200 {
            return Err(Unacknowledged::Status(status));
        }
        let records = serde_json::from_slice::<Records>(&body)
            .map_err(|_| Unacknowledged::Malformed)?
            .records;
        if records.len() != folds.len() {
            return Err(Unacknowledged::Malformed);
        }
        let mut farthest: Vec<Farthest> = Vec::new();
        for (record, (account, bracket)) in records.iter().zip(&folds) {
            let price = record
                .acknowledges(account, bracket)
                .ok_or(Unacknowledged::Malformed)?;
            match farthest
                .iter_mut()
                .find(|known| known.symbol == bracket.symbol && known.side == bracket.side)
            {
                Some(known) => {
                    if bracket.side.at_least_as_far(price, known.price) {
                        known.price = price;
                    }
                }
                None => farthest.push(Farthest {
                    symbol: bracket.symbol.clone(),
                    side: bracket.side,
                    price,
                }),
            }
        }
        Ok(Folded {
            farthest,
            labels: labels.len(),
            round_trip,
        })
    }
}

#[derive(Deserialize)]
struct Records {
    records: Vec<Record>,
}

/// One fold's answer, as `fn_fold_enforced_risk_farthest_bracket` returns it, with its identity.
#[derive(Deserialize)]
struct Record {
    account: String,
    symbol: String,
    side: Side,
    price: Option<f64>,
    version: String,
    generation: String,
}

impl Record {
    /// The record's price when it answers this fold. A fold only moves the record farther, so
    /// its answer is at least as far as the price folded.
    fn acknowledges(&self, account: &str, bracket: &Bracket) -> Option<f64> {
        let price = self.price?;
        (self.account == account
            && self.symbol == bracket.symbol
            && self.side == bracket.side
            && price.is_finite()
            && price > 0.0
            && bracket.side.at_least_as_far(price, bracket.price)
            && counter(&self.version).is_some_and(|version| version > 0)
            && counter(&self.generation).is_some())
        .then_some(price)
    }
}

/// The record's text counters: a non-negative bigint as canonical decimal digits.
fn counter(text: &str) -> Option<i64> {
    let canonical = !text.is_empty()
        && text.bytes().all(|byte| byte.is_ascii_digit())
        && (text == "0" || !text.starts_with('0'));
    canonical.then(|| text.parse().ok()).flatten()
}

/// The stops a governed opening's orders carry: each non-reduce-only order's `stopLoss`.
pub fn brackets(orders: &[Value]) -> Vec<Bracket> {
    let mut brackets: Vec<Bracket> = Vec::new();
    for order in orders {
        if order["reduceOnly"] == true {
            continue;
        }
        let side = match order["side"].as_str() {
            Some("buy") => Side::Long,
            Some("sell") => Side::Short,
            _ => continue,
        };
        let (Some(symbol), Some(price)) = (order["symbol"].as_str(), order["stopLoss"].as_f64())
        else {
            continue;
        };
        let bracket = Bracket {
            symbol: symbol.to_owned(),
            side,
            price,
        };
        if price.is_finite() && price > 0.0 && !brackets.contains(&bracket) {
            brackets.push(bracket);
        }
    }
    brackets
}

/// The box's folder from `URL_ENV` and `TOKEN_ENV`, read once. `None` leaves every governed
/// opening unacknowledged.
pub fn folder() -> Option<&'static Folder> {
    static FOLDER: std::sync::OnceLock<Option<Folder>> = std::sync::OnceLock::new();
    FOLDER
        .get_or_init(|| {
            let var = |name: &str| std::env::var(name).ok().filter(|value| !value.is_empty());
            let url = var(URL_ENV);
            let folder = parse_config(url.as_deref(), var(TOKEN_ENV).as_deref())
                .and_then(|(url, token)| http_transport(url, &token))
                .map(Folder::new);
            if url.is_some() && folder.is_none() {
                eprintln!(
                    "{URL_ENV} is set but it or {TOKEN_ENV} is invalid: brackets will not fold"
                );
            }
            folder
        })
        .as_ref()
}

/// An https URL (http only for loopback) and a visible-ASCII bearer, or nothing.
pub fn parse_config(url: Option<&str>, token: Option<&str>) -> Option<(reqwest::Url, String)> {
    let url = reqwest::Url::parse(url?).ok()?;
    let loopback = matches!(url.host_str(), Some("127.0.0.1" | "localhost" | "[::1]"));
    let token = token?;
    ((url.scheme() == "https" || url.scheme() == "http" && loopback)
        && url.username().is_empty()
        && url.password().is_none()
        && url.fragment().is_none()
        && token.len() <= 4096
        && token.bytes().all(|byte| byte.is_ascii_graphic()))
    .then(|| (url, token.to_owned()))
}

/// Its own client: venue egress, proxies and their pacing are never involved.
fn http_transport(url: reqwest::Url, token: &str) -> Option<Transport> {
    use reqwest::header::{AUTHORIZATION, CONTENT_TYPE, HeaderValue};
    let _ = rustls::crypto::ring::default_provider().install_default();
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(REQUEST_TIMEOUT)
        .build()
        .ok()?;
    let mut authorization = HeaderValue::from_str(&format!("Bearer {token}")).ok()?;
    authorization.set_sensitive(true);
    Some(Arc::new(move |body, timeout| {
        let request = client
            .post(url.clone())
            .header(AUTHORIZATION, authorization.clone())
            .header(CONTENT_TYPE, "application/json")
            .timeout(timeout)
            .body(body);
        Box::pin(async move {
            // The error is never logged: it can carry the URL.
            let mut response = request.send().await.map_err(|_| ())?;
            let status = response.status().as_u16();
            let mut body = Vec::new();
            while let Some(chunk) = response.chunk().await.map_err(|_| ())? {
                if body.len() + chunk.len() > RESPONSE_MAX {
                    return Err(());
                }
                body.extend_from_slice(&chunk);
            }
            Ok((status, body))
        })
    }))
}

/// The fold's journal line: its outcome and measured round trip, never a label or a price.
/// `elapsed` is the whole step, the round trip plus building and checking it.
pub fn audit_fields(
    result: &Result<Folded, Unacknowledged>,
    folds: usize,
    elapsed: Duration,
) -> serde_json::Map<String, Value> {
    let micros = |duration: Duration| u64::try_from(duration.as_micros()).unwrap_or(u64::MAX);
    let mut fields = serde_json::Map::new();
    fields.insert("op".into(), "automation.bracketFold".into());
    fields.insert("folds".into(), folds.into());
    match result {
        Ok(folded) => {
            fields.insert("labels".into(), folded.labels.into());
            fields.insert("round_trip_us".into(), micros(folded.round_trip).into());
        }
        Err(cause) => {
            fields.insert("cause".into(), cause.as_str().into());
            if let Unacknowledged::Status(status) = cause {
                fields.insert("status".into(), (*status).into());
            }
        }
    }
    fields.insert("elapsed_us".into(), micros(elapsed).into());
    fields
}

#[cfg(test)]
#[path = "farthest_brackets_tests.rs"]
mod tests;
