//! The resident's farthest-bracket folds (REALTIME_EVENTS_v1 §14, TEAL-837).
//!
//! Before a governed opening the client host reads the trader's `enforced_risk_farthest_brackets`
//! record, folds the opening's stop into it and waits for the acknowledgement. The resident does
//! the same through the web app's box route: read or fold, never clear, under the per-box bearer
//! and the router-signed dispatch envelope it was handed, which the route verifies with the
//! router's public key and acts on for that envelope's owner only. The record is keyed by account
//! label, the envelope by digest, so the resident asks under every label the box knows for the
//! account, all in one request: one round trip, measured. Contract:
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
/// The route's answer is two small records per label.
const RESPONSE_MAX: usize = 128 * 1024;
/// The route's own bounds (`farthest-brackets/route.ts`, the table's checks), in characters. The
/// route counts UTF-16 units and stays the authority: an astral label it refuses refuses there.
const ACCOUNT_MAX: usize = 256;
const SYMBOL_MAX: usize = 128;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Side {
    Long,
    Short,
}

impl Side {
    pub fn opposite(self) -> Self {
        match self {
            Self::Long => Self::Short,
            Self::Short => Self::Long,
        }
    }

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

/// What a governed opening asks of the record: its market, the side it opens, and the farthest
/// stop its orders carry, if any. Without a stop the round trip only reads.
#[derive(Clone, Debug, PartialEq)]
pub struct Opening {
    pub symbol: String,
    pub side: Side,
    pub stop: Option<f64>,
}

/// Every label answered.
#[derive(Clone, Debug, PartialEq)]
pub struct Folded {
    pub symbol: String,
    pub side: Side,
    /// The farthest stop the record holds for the side across every label, `None` if none does.
    pub farthest: Option<f64>,
    /// The same for the other side, read and never folded: a decision may need both, as the web
    /// host's does.
    pub opposite: Option<f64>,
    pub labels: usize,
    pub round_trip: Duration,
}

/// Why the record was not acknowledged. Each refuses the opening.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Unacknowledged {
    /// No route URL or bearer on this box.
    Unconfigured,
    NoLabels,
    TooManyLabels,
    /// The envelope or its intent was already dead when the box would have asked.
    Expired,
    Timeout,
    Transport,
    Status(u16),
    /// The opening or the answer cannot be read as one record per label, in order.
    Malformed,
    /// A governed chase start: the route serves order openings only, so nothing can read for it.
    Unsupported,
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
            Self::Unsupported => "unsupported",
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

    /// Folds the opening's stop, or reads the record when it has none, under every label in one
    /// request, and waits for each label's record.
    pub async fn fold(
        &self,
        envelope: &str,
        signature: &str,
        labels: &[String],
        opening: &Opening,
        expires_at_ms: u64,
        now_ms: u64,
    ) -> Result<Folded, Unacknowledged> {
        if labels.is_empty() {
            return Err(Unacknowledged::NoLabels);
        }
        if labels.len() > MAX_LABELS {
            return Err(Unacknowledged::TooManyLabels);
        }
        // A label or market the route's schema refuses would refuse the whole request there.
        let bounded = |text: &str, max: usize| !text.is_empty() && text.chars().count() <= max;
        if !labels.iter().all(|label| bounded(label, ACCOUNT_MAX))
            || !bounded(&opening.symbol, SYMBOL_MAX)
            || opening.stop.is_some_and(|stop| !valid_price(stop))
        {
            return Err(Unacknowledged::Malformed);
        }
        // The route acts only before the envelope expires, so waiting past it is pointless.
        let left = expires_at_ms.saturating_sub(now_ms);
        if left == 0 {
            return Err(Unacknowledged::Expired);
        }
        let timeout = REQUEST_TIMEOUT.min(Duration::from_millis(left));
        let body = json!({
            "envelope": envelope,
            "signature": signature,
            "symbol": opening.symbol,
            "side": opening.side.as_str(),
            "price": opening.stop,
            "labels": labels,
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
        // Per label, the opening's side (folded, or read) and then the other side (read).
        if records.len() != 2 * labels.len() {
            return Err(Unacknowledged::Malformed);
        }
        let other = Opening {
            symbol: opening.symbol.clone(),
            side: opening.side.opposite(),
            stop: None,
        };
        let (mut farthest, mut opposite) = (None, None);
        for (pair, label) in records.chunks(2).zip(labels) {
            for (record, asked, held) in [
                (&pair[0], opening, &mut farthest),
                (&pair[1], &other, &mut opposite),
            ] {
                let price = record
                    .answers(label, asked)
                    .ok_or(Unacknowledged::Malformed)?;
                if let Some(price) = price
                    && held.is_none_or(|known| asked.side.at_least_as_far(price, known))
                {
                    *held = Some(price);
                }
            }
        }
        Ok(Folded {
            symbol: opening.symbol.clone(),
            side: opening.side,
            farthest,
            opposite,
            labels: labels.len(),
            round_trip,
        })
    }
}

fn present<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Option<f64>, D::Error> {
    Option::deserialize(deserializer)
}

fn valid_price(price: f64) -> bool {
    price.is_finite() && price > 0.0
}

#[derive(Deserialize)]
struct Records {
    records: Vec<Record>,
}

/// One label's record, as `fn_fold_enforced_risk_farthest_bracket` (or the read) returns it,
/// with the identity it answers for.
#[derive(Deserialize)]
struct Record {
    account: String,
    symbol: String,
    side: Side,
    /// Present on every record, `null` when none is held: an omitted price is malformed.
    #[serde(deserialize_with = "present")]
    price: Option<f64>,
    version: String,
    generation: String,
}

impl Record {
    /// The record's price when it answers `label` for this opening. A fold only moves the record
    /// farther, so a folded record holds a price at least as far as the stop folded.
    fn answers(&self, label: &str, opening: &Opening) -> Option<Option<f64>> {
        let identity =
            self.account == label && self.symbol == opening.symbol && self.side == opening.side;
        let version = counter(&self.version)?;
        counter(&self.generation)?;
        if !identity || self.price.is_some_and(|price| !valid_price(price)) {
            return None;
        }
        match opening.stop {
            Some(stop) => {
                let price = self.price?;
                (version > 0 && opening.side.at_least_as_far(price, stop)).then_some(Some(price))
            }
            None => Some(self.price),
        }
    }
}

/// The record's text counters: a non-negative bigint as canonical decimal digits.
fn counter(text: &str) -> Option<i64> {
    let canonical = !text.is_empty()
        && text.bytes().all(|byte| byte.is_ascii_digit())
        && (text == "0" || !text.starts_with('0'));
    canonical.then(|| text.parse().ok()).flatten()
}

/// What a governed opening's work asks of the record: the orders (or chase) that are not
/// reduce-only must share one market and side, and every stop they carry must be readable, or
/// the opening is refused rather than sent unfolded. `None`: nothing opens.
pub fn opening(work: &[Value]) -> Result<Option<Opening>, Unacknowledged> {
    let mut found: Option<Opening> = None;
    for order in work {
        if order["reduceOnly"] == true {
            continue;
        }
        let side = match order["side"].as_str() {
            Some("buy") => Side::Long,
            Some("sell") => Side::Short,
            _ => return Err(Unacknowledged::Malformed),
        };
        let symbol = order["symbol"].as_str().ok_or(Unacknowledged::Malformed)?;
        let stop = match order.get("stopLoss") {
            None | Some(Value::Null) => None,
            Some(stop) => Some(
                stop.as_f64()
                    .filter(|stop| valid_price(*stop))
                    .ok_or(Unacknowledged::Malformed)?,
            ),
        };
        let known = found.get_or_insert_with(|| Opening {
            symbol: symbol.to_owned(),
            side,
            stop: None,
        });
        if known.symbol != symbol || known.side != side {
            return Err(Unacknowledged::Malformed);
        }
        if let Some(stop) = stop
            && known
                .stop
                .is_none_or(|held| side.at_least_as_far(stop, held))
        {
            known.stop = Some(stop);
        }
    }
    Ok(found)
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
                .and_then(|(url, token)| http_transport(url, &token, RESPONSE_MAX))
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
pub(crate) fn http_transport(
    url: reqwest::Url,
    token: &str,
    response_max: usize,
) -> Option<Transport> {
    use reqwest::header::{AUTHORIZATION, CONTENT_TYPE, HeaderValue};
    let _ = rustls::crypto::ring::default_provider().install_default();
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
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
            // The caller's own timeout bounds the call and names it; this one only backs it up.
            .timeout(timeout + Duration::from_millis(250))
            .body(body);
        Box::pin(async move {
            // The error is never logged: it can carry the URL.
            let mut response = request.send().await.map_err(|_| ())?;
            let status = response.status().as_u16();
            // Only an acknowledgement's body is read; any other status already refuses. A 429 says
            // instead when to come back: its `Retry-After`, as it was sent.
            if status != 200 {
                let after = response.headers().get(reqwest::header::RETRY_AFTER);
                let after = after.filter(|_| status == 429);
                return Ok((
                    status,
                    after
                        .map(|after| after.as_bytes().to_vec())
                        .unwrap_or_default(),
                ));
            }
            let mut body = Vec::new();
            while let Some(chunk) = response.chunk().await.map_err(|_| ())? {
                // An oversized answer is no answer: it reads as malformed, not a transport failure.
                if body.len() + chunk.len() > response_max {
                    return Ok((status, Vec::new()));
                }
                body.extend_from_slice(&chunk);
            }
            Ok((status, body))
        })
    }))
}

/// The step's own journal fields: whether it folded or only read, how many labels, its outcome
/// and measured round trip. They add no label, market or price. `elapsed` is the whole step, the
/// round trip plus building and checking it.
pub fn audit_fields(
    result: &Result<Folded, Unacknowledged>,
    folded: bool,
    labels: usize,
    elapsed: Duration,
) -> serde_json::Map<String, Value> {
    let micros = |duration: Duration| u64::try_from(duration.as_micros()).unwrap_or(u64::MAX);
    let mut fields = serde_json::Map::new();
    fields.insert("op".into(), "automation.bracketFold".into());
    fields.insert("fold".into(), folded.into());
    fields.insert("labels".into(), labels.into());
    match result {
        Ok(folded) => {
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
