//! The router's list of ended grids (Strategy Bots contract, section 9; lead, 2027-01-01).
//!
//! A box remembers only in memory which grids ended, and which of their stops may still turn up. So
//! it reports both to the router, and asks for the list before it takes up a copy that a device
//! saved. What the list means is the strategy's (`safe_cex_algo_grid::factory::ended`); this is the
//! way there and back. Nothing here is logged but that it failed: a row has the trader's prices.
use safe_cex_algo_grid::factory::GridFactory;
use safe_cex_algo_grid::factory::ended::{EndedGrid, EndedStop};
use serde::Deserialize;
use serde_json::{Value, json};
use std::cell::Cell;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;
use tokio::time::Instant;

pub const URL_ENV: &str = "TEALSTREET_ENDED_GRIDS_URL";
pub const TOKEN_ENV: &str = "TEALSTREET_ENDED_GRIDS_TOKEN";
const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
const FIRST_WAIT: Duration = Duration::from_secs(1);
const MAX_WAIT: Duration = Duration::from_secs(60);
/// When a trader whose grid waits for the list hears why.
const LATE: Duration = Duration::from_secs(10);
/// How often the lease is looked at while there is nothing to do.
const IDLE: Duration = Duration::from_secs(1);
/// A page is at most 100 grids with about 400 stops.
const RESPONSE_MAX: usize = 512 * 1024;
/// The router's limits for one report: 20 grids and 16 KB, and a stop takes up to about 300 bytes.
const REPORT_GRIDS: usize = 20;
const REPORT_STOPS: usize = 40;
/// The router holds 1,000 grids, and a page has at least one.
const MAX_PAGES: usize = 1_000;
const MIN_TOKEN: usize = 32;

type Answer = Result<(u16, Vec<u8>), ()>;
/// Sends one body and returns the status and what came back.
pub(crate) type Transport =
    Arc<dyn Fn(Vec<u8>) -> Pin<Box<dyn Future<Output = Answer> + Send>> + Send + Sync>;

/// One account's way to the list.
pub(crate) struct Link {
    pub transport: Transport,
    pub user: String,
    /// `host_notify::Scope::account_digest`, the same on every box.
    pub account: String,
    pub box_id: String,
    /// The owner epoch this box holds now, if any.
    pub epoch: Box<dyn Fn() -> Option<u64> + Send + Sync>,
}

#[derive(Debug, PartialEq)]
enum Failed {
    /// This epoch is over for good: the user has another owner.
    Superseded,
    /// Anything else may pass. No answer never counts as "nothing has ended".
    Again,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Page {
    v: u8,
    grids: Vec<EndedGrid>,
    next: Option<String>,
    refuse_saved_until: f64,
}

/// The router's URL, the bearer and this box's ID. `None` when no URL is set.
pub type Config = Option<(reqwest::Url, String, String)>;

pub fn config_from_env() -> Result<Config, String> {
    let var = |name: &str| std::env::var(name).ok().filter(|value| !value.is_empty());
    parse_config(
        var(URL_ENV).as_deref(),
        var(TOKEN_ENV).as_deref(),
        var("TEALSTREET_ROUTER_BOX_ID").as_deref(),
    )
}

/// The errors never repeat a value.
fn parse_config(
    url: Option<&str>,
    token: Option<&str>,
    box_id: Option<&str>,
) -> Result<Config, String> {
    if url.is_none() {
        return Ok(None);
    }
    let (url, token) = crate::farthest_brackets::parse_config(url, token)
        .filter(|(_, token)| token.len() >= MIN_TOKEN)
        .ok_or_else(|| {
            format!("{URL_ENV} must be an https URL (http only for loopback), with a {TOKEN_ENV} of at least {MIN_TOKEN} visible ASCII characters")
        })?;
    let box_id =
        box_id.ok_or_else(|| format!("TEALSTREET_ROUTER_BOX_ID must be set with {URL_ENV}"))?;
    Ok(Some((url, token, box_id.to_owned())))
}

/// The transport and this box's ID. Startup has refused an invalid one by now.
pub(crate) fn configured() -> Option<(Transport, String)> {
    static CONFIGURED: std::sync::OnceLock<Option<(Transport, String)>> =
        std::sync::OnceLock::new();
    CONFIGURED
        .get_or_init(|| {
            let (url, token, box_id) = config_from_env().ok()??;
            Some((http_transport(url, &token)?, box_id))
        })
        .clone()
}

/// Its own client: venue egress, proxies and their pacing are never involved.
fn http_transport(url: reqwest::Url, token: &str) -> Option<Transport> {
    use reqwest::header::{AUTHORIZATION, CONTENT_TYPE, HeaderValue};
    let _ = rustls::crypto::ring::default_provider().install_default();
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .timeout(REQUEST_TIMEOUT)
        // Each account has its own runtime thread, and a kept connection belongs to one of them.
        .pool_max_idle_per_host(0)
        .build()
        .ok()?;
    let mut bearer = HeaderValue::from_str(&format!("Bearer {token}")).ok()?;
    bearer.set_sensitive(true);
    Some(Arc::new(move |body| {
        let request = client
            .post(url.clone())
            .header(AUTHORIZATION, bearer.clone())
            .header(CONTENT_TYPE, "application/json")
            .body(body);
        Box::pin(async move {
            let mut response = request.send().await.map_err(drop)?;
            let status = response.status().as_u16();
            let mut body = Vec::new();
            while let Some(chunk) = response.chunk().await.map_err(drop)? {
                if body.len() + chunk.len() > RESPONSE_MAX {
                    return Err(());
                }
                body.extend_from_slice(&chunk);
            }
            Ok((status, body))
        })
    }))
}

impl Link {
    async fn ask(&self, epoch: u64, fields: Value) -> Result<Vec<u8>, Failed> {
        let mut body = json!({
            "v": 1,
            "userId": self.user,
            "box": self.box_id,
            "bootId": crate::state::boot_id(),
            "ownerEpoch": epoch,
        });
        for (name, value) in fields.as_object().into_iter().flatten() {
            body[name] = value.clone();
        }
        let sent = (self.transport)(body.to_string().into_bytes()).await;
        let (status, answer) = sent.map_err(|()| Failed::Again)?;
        if status == 200 {
            return Ok(answer);
        }
        // An object on older code answers 409 too, without this word.
        let superseded = status == 409
            && serde_json::from_slice::<Value>(&answer)
                .is_ok_and(|answer| answer["error"] == "superseded");
        Err(if superseded {
            Failed::Superseded
        } else {
            Failed::Again
        })
    }

    /// The whole list, or nothing.
    async fn list(&self, epoch: u64) -> Result<(Vec<EndedGrid>, f64), Failed> {
        let mut grids = Vec::new();
        let (mut after, mut refuse_until) = (None::<String>, 0.0f64);
        for _ in 0..MAX_PAGES {
            let mut fields = json!({"account": self.account});
            if let Some(after) = &after {
                fields["after"] = json!(after);
            }
            let answer = self.ask(epoch, fields).await?;
            let page: Page = serde_json::from_slice(&answer).map_err(|_| Failed::Again)?;
            if page.v != 1 {
                return Err(Failed::Again);
            }
            grids.extend(page.grids);
            refuse_until = refuse_until.max(page.refuse_saved_until);
            if page.next.is_none() {
                return Ok((grids, refuse_until));
            }
            after = page.next;
        }
        Err(Failed::Again)
    }

    async fn report(&self, epoch: u64, grids: &[EndedGrid]) -> Result<(), Failed> {
        for part in parts(grids) {
            let rows: Vec<Value> = part.iter().map(|grid| self.row(grid)).collect();
            let answer = self.ask(epoch, json!({"ended": rows})).await?;
            let answer: Value = serde_json::from_slice(&answer).map_err(|_| Failed::Again)?;
            if answer["v"] != 1 || answer["stored"] != part.len() {
                return Err(Failed::Again);
            }
        }
        Ok(())
    }

    fn row(&self, grid: &EndedGrid) -> Value {
        let mut row = json!(grid);
        row["account"] = json!(self.account);
        row
    }
}

/// What fits in one report each. A grid with many stops is in several.
fn parts(grids: &[EndedGrid]) -> Vec<Vec<EndedGrid>> {
    let mut parts: Vec<Vec<EndedGrid>> = Vec::new();
    let mut stops = 0;
    for grid in grids {
        let none: &[EndedStop] = &[];
        let pieces: Vec<&[EndedStop]> = match grid.stops.is_empty() {
            true => vec![none],
            false => grid.stops.chunks(REPORT_STOPS).collect(),
        };
        for piece in pieces {
            let fits = stops + piece.len() <= REPORT_STOPS;
            if !fits || parts.last().is_none_or(|part| part.len() == REPORT_GRIDS) {
                parts.push(Vec::new());
                stops = 0;
            }
            stops += piece.len();
            let piece = EndedGrid {
                stops: piece.to_vec(),
                ..grid.clone()
            };
            parts.last_mut().expect("one was pushed").push(piece);
        }
    }
    parts
}

/// The epoch that the router said is over.
#[derive(Default)]
struct Over(Option<u64>);

impl Over {
    /// The epoch to ask under. Only an account whose key is here (`signs`) has grids.
    fn may_ask(&self, link: &Link, signs: bool) -> Option<u64> {
        (link.epoch)().filter(|epoch| signs && self.0 != Some(*epoch))
    }

    fn failed(&mut self, epoch: u64, failed: &Failed) {
        if *failed == Failed::Superseded {
            self.0 = Some(epoch);
        }
    }
}

/// Keeps one account's grids and the router's list in step, for as long as the account is here.
pub(crate) struct Keeper {
    link: Arc<Link>,
    factory: GridFactory,
    /// The epoch under which the list was read.
    read: Cell<Option<u64>>,
}

impl Keeper {
    /// Before the first op, so that no copy is taken up without the list.
    pub(crate) fn new(link: Arc<Link>, factory: GridFactory) -> Self {
        factory.use_ended_list();
        Self {
            link,
            factory,
            read: Cell::new(None),
        }
    }

    /// Before each op: a list read under another epoch may miss grids that ended elsewhere since.
    pub(crate) fn check(&self) {
        if self.read.get().is_some() && self.read.get() != (self.link.epoch)() {
            self.read.set(None);
            self.factory.forget_ended_list();
        }
    }

    /// `signs`: whether the account's key is here now.
    pub(crate) async fn run(&self, signs: impl Fn() -> bool) {
        let mut wait = FIRST_WAIT;
        let mut over = Over::default();
        let mut since = Instant::now();
        loop {
            self.check();
            if self.read.get().is_some() {
                since = Instant::now();
            } else if since.elapsed() >= LATE {
                self.factory.ended_list_late();
            }
            let Some(epoch) = over.may_ask(&self.link, signs()) else {
                tokio::time::sleep(IDLE).await;
                continue;
            };
            let result = if self.read.get().is_none() {
                let list = self.link.list(epoch).await;
                list.map(|(grids, refuse_until)| {
                    if (self.link.epoch)() == Some(epoch) {
                        self.read.set(Some(epoch));
                        self.factory.ended_list(grids, refuse_until);
                    }
                })
            } else {
                let due = self.factory.ended_reports();
                if due.is_empty() {
                    let _ = tokio::time::timeout(IDLE, self.factory.ended_changed()).await;
                    continue;
                }
                let sent = self.link.report(epoch, &due).await;
                sent.map(|()| self.factory.ended_stored(&due))
            };
            match result {
                Ok(()) => wait = FIRST_WAIT,
                Err(failed @ Failed::Superseded) => {
                    over.failed(epoch, &failed);
                    self.factory.drop_ended_reports();
                }
                Err(Failed::Again) => {
                    if wait == MAX_WAIT {
                        crate::state::Log::warn("ended grids: the router doesn't take requests");
                    }
                    tokio::time::sleep(crate::event_link::jitter(wait)).await;
                    wait = (wait * 2).min(MAX_WAIT);
                }
            }
        }
    }
}

#[cfg(test)]
#[path = "ended_grids_tests.rs"]
mod tests;
