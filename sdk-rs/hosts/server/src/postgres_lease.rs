//! This box's lease in our own Postgres: one row and one small write every few seconds,
//! however many users are here. In shadow it decides nothing: no account, order or algo reads
//! it. Contract: `DESIGN.md`, "Box lease in Postgres"; the SQL is `sql/hosting.sql`.
use crate::accounts::Registry;
use crate::box_lease::Impact;
use crate::state::Log;
use axum::{
    Router,
    extract::{ConnectInfo, State as Extract},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
    routing::post,
};
use rustls::pki_types::{CertificateDer, pem::PemObject};
use serde::Serialize;
use std::collections::VecDeque;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;
use tokio_postgres::{Client, NoTls, config::SslMode};
use tokio_postgres_rustls::MakeRustlsConnect;

const RENEW_EVERY: Duration = Duration::from_secs(5);
const RETRY_AFTER: Duration = Duration::from_secs(1);
/// One connect, or one statement.
const ANSWER_WITHIN: Duration = Duration::from_secs(3);
/// Pauses kept with their detail; the total keeps counting.
const KEPT_PAUSES: usize = 32;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Standing {
    /// No lease yet in this process, or none since it was fenced.
    None,
    /// The lease runs: this box may send for its users.
    Acting,
    /// It ran out. Nobody has taken over as far as we know: send nothing, keep everything.
    Paused,
}

#[derive(Clone, Copy)]
struct Held {
    epoch: u64,
    until: Duration,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct Pause {
    epoch: u64,
    lasted_ms: u64,
    /// What an enforced lease would have paused, counted when the pause was noticed.
    impact: Option<Impact>,
    fenced: bool,
}

#[derive(Default)]
struct State {
    held: Option<Held>,
    /// The pause that goes on now, and what it found here.
    pausing: Option<Option<Impact>>,
    pauses: VecDeque<Pause>,
    paused: u64,
    fenced: u64,
    renewed: u64,
    failed: u64,
    last_failure: Option<&'static str>,
    slowest: Duration,
    least_left: Option<Duration>,
}

type Clock = fn() -> Duration;

/// Every end is counted on this machine's own steady clock from before the request was sent.
/// The database counts from when it ran, which is later, so it never ends a lease first. Two
/// machines' clocks are never compared, and a slow answer shortens the lease.
pub struct Lease {
    state: Mutex<State>,
    clock: Clock,
}

impl Default for Lease {
    fn default() -> Self {
        Self::with_clock(crate::steady_clock::now)
    }
}

impl Lease {
    fn with_clock(clock: Clock) -> Self {
        Self {
            state: Mutex::default(),
            clock,
        }
    }

    pub fn now(&self) -> Duration {
        (self.clock)()
    }

    pub fn standing(&self) -> Standing {
        match self.state.lock().unwrap().held {
            None => Standing::None,
            Some(held) if self.now() < held.until => Standing::Acting,
            Some(_) => Standing::Paused,
        }
    }

    /// Whether what was placed under `epoch` may be sent for now.
    pub fn acting(&self, epoch: u64) -> bool {
        self.state
            .lock()
            .unwrap()
            .held
            .is_some_and(|held| held.epoch == epoch && self.now() < held.until)
    }

    pub fn epoch(&self) -> Option<u64> {
        self.state.lock().unwrap().held.map(|held| held.epoch)
    }

    pub fn started(&self, epoch: u64, sent: Duration, window: Duration) {
        let mut state = self.state.lock().unwrap();
        // A late answer to an earlier start names an epoch that is already gone.
        if state.held.is_none_or(|held| held.epoch < epoch) {
            let until = sent + window;
            state.held = Some(Held { epoch, until });
        }
    }

    pub fn renewed(&self, epoch: u64, sent: Duration, window: Duration) {
        let now = self.now();
        let mut state = self.state.lock().unwrap();
        let Some(held) = state.held.filter(|held| held.epoch == epoch) else {
            return;
        };
        let left = held.until.saturating_sub(now);
        let until = held.until.max(sent + window);
        state.held = Some(Held { epoch, until });
        state.renewed += 1;
        state.slowest = state.slowest.max(now.saturating_sub(sent));
        state.least_left = Some(state.least_left.map_or(left, |least| least.min(left)));
        if left.is_zero() && now < until {
            Self::end_pause(&mut state, held, now, false);
        }
    }

    /// The database no longer knows this epoch: every user here may act elsewhere.
    pub fn fenced(&self, epoch: u64) {
        let now = self.now();
        let mut state = self.state.lock().unwrap();
        if let Some(held) = state.held.take_if(|held| held.epoch == epoch) {
            state.fenced += 1;
            Self::end_pause(&mut state, held, now, true);
        }
    }

    fn end_pause(state: &mut State, held: Held, now: Duration, fenced: bool) {
        let noticed = state.pausing.take();
        if noticed.is_none() {
            state.paused += 1;
        }
        if state.pauses.len() == KEPT_PAUSES {
            state.pauses.pop_front();
        }
        state.pauses.push_back(Pause {
            epoch: held.epoch,
            lasted_ms: millis(now.saturating_sub(held.until)),
            impact: noticed.flatten(),
            fenced,
        });
    }

    fn failed(&self, why: &'static str) {
        let mut state = self.state.lock().unwrap();
        state.failed += 1;
        state.last_failure = Some(why);
    }

    /// Notices a pause when it begins. `impact` takes the caller's locks, never under this one.
    fn notice(&self, impact: impl FnOnce() -> Impact) {
        let now = self.now();
        let paused = |state: &State| state.held.is_some_and(|held| held.until <= now);
        {
            let mut state = self.state.lock().unwrap();
            if !paused(&state) || state.pausing.is_some() {
                return;
            }
            state.paused += 1;
            state.pausing = Some(None);
        }
        let impact = impact();
        if let Some(pausing) = &mut self.state.lock().unwrap().pausing {
            *pausing = Some(impact);
        }
        Log::warn(&format!(
            "postgres lease shadow: the lease ran out; enforced it would have paused accounts={} running_algos={}",
            impact.accounts, impact.running_algos
        ));
    }

    fn summary(&self) -> Summary {
        let standing = self.standing();
        let now = self.now();
        let state = self.state.lock().unwrap();
        Summary {
            mode: "shadow",
            boot_id: crate::state::boot_id(),
            standing,
            epoch: state.held.map(|held| held.epoch),
            left_ms: state
                .held
                .map(|held| millis(held.until.saturating_sub(now))),
            renewed: state.renewed,
            failed: state.failed,
            last_failure: state.last_failure,
            slowest_ms: millis(state.slowest),
            least_left_ms: state.least_left.map(millis),
            paused: state.paused,
            fenced: state.fenced,
            pauses: state.pauses.iter().cloned().collect(),
        }
    }
}

fn millis(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Summary {
    mode: &'static str,
    boot_id: &'static str,
    standing: Standing,
    epoch: Option<u64>,
    left_ms: Option<u64>,
    renewed: u64,
    failed: u64,
    last_failure: Option<&'static str>,
    slowest_ms: u64,
    /// The least that was left of the lease when a renewal arrived.
    least_left_ms: Option<u64>,
    paused: u64,
    fenced: u64,
    pauses: Vec<Pause>,
}

/// Where the lease lives. `Debug` shows nothing of the address or the login.
#[derive(Clone)]
pub struct Database {
    login: tokio_postgres::Config,
    /// The bundle of our own authority, read at each connect because it is rotated in place.
    /// Without one the server must be on this machine.
    authority: Option<PathBuf>,
    box_id: String,
}

impl std::fmt::Debug for Database {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Database")
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Placement {
    /// This box owns the user under the epoch it asked with.
    Here,
    /// Another box holds them.
    Elsewhere(String),
    /// The other box's lease ran out, but this box has not held its own for long enough.
    Wait,
    /// This box's own lease doesn't run.
    NoLease,
}

impl Database {
    /// Errors never repeat the login.
    pub fn parse(login: &str, authority: Option<&str>, box_id: &str) -> Result<Self, String> {
        let mut login: tokio_postgres::Config = login
            .parse()
            .map_err(|_| "TEALSTREET_LEASE_DATABASE_URL is not a Postgres address".to_owned())?;
        let local = login.get_hosts().iter().all(|host| match host {
            tokio_postgres::config::Host::Tcp(name) => {
                name == "localhost"
                    || name
                        .parse::<std::net::IpAddr>()
                        .is_ok_and(|address| address.is_loopback())
            }
            tokio_postgres::config::Host::Unix(_) => true,
        });
        if login.get_hosts().is_empty() {
            return Err("TEALSTREET_LEASE_DATABASE_URL names no host".into());
        }
        if authority.is_none() && !local {
            return Err(
                "TEALSTREET_LEASE_DATABASE_CA is required: the server's certificate must be checked"
                    .into(),
            );
        }
        login
            .application_name(format!("exchange-box-{box_id}"))
            .ssl_mode(if authority.is_some() {
                SslMode::Require
            } else {
                SslMode::Disable
            });
        Ok(Self {
            login,
            authority: authority.map(PathBuf::from),
            box_id: box_id.to_owned(),
        })
    }

    pub async fn connect(&self) -> Result<Session, &'static str> {
        tokio::time::timeout(ANSWER_WITHIN, self.open())
            .await
            .map_err(|_| "connect-timeout")?
    }

    async fn open(&self) -> Result<Session, &'static str> {
        let (client, serving) = match &self.authority {
            Some(path) => {
                let tls = MakeRustlsConnect::new(tls(path)?);
                let connected = self.login.connect(tls).await;
                let (client, connection) = connected.map_err(|_| "connect-failed")?;
                (client, tokio::spawn(async move { drop(connection.await) }))
            }
            None => {
                let connected = self.login.connect(NoTls).await;
                let (client, connection) = connected.map_err(|_| "connect-failed")?;
                (client, tokio::spawn(async move { drop(connection.await) }))
            }
        };
        Ok(Session {
            client,
            serving,
            box_id: self.box_id.clone(),
        })
    }
}

fn tls(authority: &PathBuf) -> Result<rustls::ClientConfig, &'static str> {
    let mut roots = rustls::RootCertStore::empty();
    for certificate in
        CertificateDer::pem_file_iter(authority).map_err(|_| "authority-unreadable")?
    {
        let certificate = certificate.map_err(|_| "authority-unreadable")?;
        roots.add(certificate).map_err(|_| "authority-unreadable")?;
    }
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    Ok(rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|_| "tls-unavailable")?
        .with_root_certificates(roots)
        .with_no_client_auth())
}

/// One connection. A call that fails or gets no answer in time leaves it unusable: drop it.
pub struct Session {
    client: Client,
    serving: tokio::task::JoinHandle<()>,
    box_id: String,
}

impl Drop for Session {
    fn drop(&mut self) {
        self.serving.abort();
    }
}

impl Session {
    async fn row(
        &self,
        statement: &str,
        values: &[(
            &(dyn tokio_postgres::types::ToSql + Sync),
            tokio_postgres::types::Type,
        )],
    ) -> Result<Option<tokio_postgres::Row>, &'static str> {
        let asked = self.client.query_typed(statement, values);
        let rows = tokio::time::timeout(ANSWER_WITHIN, asked)
            .await
            .map_err(|_| "no-answer")?
            .map_err(|error| match error.as_db_error() {
                Some(_) => "refused",
                None => "connection-lost",
            })?;
        Ok(rows.into_iter().next())
    }

    /// Takes the box's lease for this process. Every user this process held before is gone.
    pub async fn start(&self, lease: &Lease) -> Result<(), &'static str> {
        use tokio_postgres::types::Type;
        let sent = lease.now();
        let row = self
            .row(
                "SELECT epoch, window_ms FROM hosting.start_box($1, $2::text::uuid)",
                &[
                    (&self.box_id, Type::TEXT),
                    (&crate::state::boot_id(), Type::TEXT),
                ],
            )
            .await?
            .ok_or("malformed-answer")?;
        lease.started(whole(&row, 0)?, sent, window(&row, 1)?);
        Ok(())
    }

    pub async fn renew(&self, lease: &Lease, epoch: u64) -> Result<(), &'static str> {
        use tokio_postgres::types::Type;
        let held = i64::try_from(epoch).map_err(|_| "malformed-epoch")?;
        let sent = lease.now();
        let renewed = self
            .row(
                "SELECT window_ms FROM hosting.renew_box($1, $2::text::uuid, $3)",
                &[
                    (&self.box_id, Type::TEXT),
                    (&crate::state::boot_id(), Type::TEXT),
                    (&held, Type::INT8),
                ],
            )
            .await?;
        match renewed {
            Some(row) => lease.renewed(epoch, sent, window(&row, 0)?),
            None => lease.fenced(epoch),
        }
        Ok(())
    }

    /// `Here` holds only while `lease.acting(epoch)` does.
    pub async fn place(&self, epoch: u64, user: &str) -> Result<Placement, &'static str> {
        use tokio_postgres::types::Type;
        let epoch = i64::try_from(epoch).map_err(|_| "malformed-epoch")?;
        let row = self
            .row(
                "SELECT result, owner FROM hosting.place_user($1, $2::text::uuid, $3, $4)",
                &[
                    (&self.box_id, Type::TEXT),
                    (&crate::state::boot_id(), Type::TEXT),
                    (&epoch, Type::INT8),
                    (&user, Type::TEXT),
                ],
            )
            .await?
            .ok_or("malformed-answer")?;
        let text = |index| row.try_get::<_, Option<String>>(index).ok().flatten();
        match (text(0).as_deref(), text(1)) {
            (Some("here"), _) => Ok(Placement::Here),
            (Some("elsewhere"), Some(owner)) => Ok(Placement::Elsewhere(owner)),
            (Some("wait"), _) => Ok(Placement::Wait),
            (Some("no-lease"), _) => Ok(Placement::NoLease),
            _ => Err("malformed-answer"),
        }
    }
}

fn whole(row: &tokio_postgres::Row, index: usize) -> Result<u64, &'static str> {
    row.try_get::<_, i64>(index)
        .ok()
        .and_then(|value| u64::try_from(value).ok())
        .ok_or("malformed-answer")
}

fn window(row: &tokio_postgres::Row, index: usize) -> Result<Duration, &'static str> {
    whole(row, index).map(Duration::from_millis)
}

/// Keeps the lease for as long as it runs. Every failure closes the connection, so an answer
/// that comes after its time is never read.
pub async fn keep(database: Database, lease: Arc<Lease>, every: Duration) {
    let mut session: Option<Session> = None;
    loop {
        let asked = async {
            if session.is_none() {
                session = Some(database.connect().await?);
            }
            let open = session.as_ref().ok_or("connect-failed")?;
            match lease.epoch() {
                Some(epoch) => open.renew(&lease, epoch).await,
                None => open.start(&lease).await,
            }
        }
        .await;
        match asked {
            // Fenced: take a new epoch at once.
            Ok(()) if lease.epoch().is_none() => {}
            Ok(()) => tokio::time::sleep(every).await,
            Err(why) => {
                session = None;
                lease.failed(why);
                tokio::time::sleep(RETRY_AFTER.min(every)).await;
            }
        }
    }
}

/// `TEALSTREET_POSTGRES_LEASE` is `off` (default) or `shadow`.
pub fn config(
    mode: Option<&str>,
    login: Option<&str>,
    authority: Option<&str>,
    box_id: Option<&str>,
) -> Result<Option<Database>, String> {
    match mode {
        None | Some("off") => Ok(None),
        Some("shadow") => {
            let box_id = box_id.ok_or(
                "TEALSTREET_ROUTER_BOX_ID is required when TEALSTREET_POSTGRES_LEASE=shadow",
            )?;
            let login = login.ok_or(
                "TEALSTREET_LEASE_DATABASE_URL is required when TEALSTREET_POSTGRES_LEASE=shadow",
            )?;
            Database::parse(login, authority, box_id).map(Some)
        }
        _ => Err("TEALSTREET_POSTGRES_LEASE must be off or shadow".into()),
    }
}

struct Routes {
    lease: Arc<Lease>,
    registry: Weak<Registry>,
}

/// The shadow's heartbeat and its on-box summary; with the lease off there are none.
pub fn routes(database: Database, registry: &Arc<Registry>) -> Router {
    let lease = Arc::new(Lease::default());
    let weak = Arc::downgrade(registry);
    let keeping = tokio::spawn(keep(database, lease.clone(), RENEW_EVERY));
    tokio::spawn({
        let (lease, registry) = (lease.clone(), weak.clone());
        async move {
            loop {
                tokio::time::sleep(Duration::from_millis(500)).await;
                let Some(registry) = registry.upgrade() else {
                    keeping.abort();
                    return;
                };
                lease.notice(|| registry.box_lease_impact());
            }
        }
    });
    Router::new()
        .route("/admin/postgres-lease/summary", post(summary))
        .with_state(Arc::new(Routes {
            lease,
            registry: weak,
        }))
}

/// Counts and times only: no user, account or address.
async fn summary(
    Extract(routes): Extract<Arc<Routes>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
) -> Response {
    if !crate::http::admin_peer(&headers, peer) {
        return StatusCode::FORBIDDEN.into_response();
    }
    if routes.registry.strong_count() == 0 {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    }
    let mut response = axum::Json(routes.lease.summary()).into_response();
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    thread_local!(static NOW: Cell<u64> = const { Cell::new(0) });
    const WINDOW: Duration = Duration::from_secs(60);

    fn at(seconds: u64) -> Duration {
        NOW.set(seconds);
        Duration::from_secs(seconds)
    }
    fn lease() -> Lease {
        let lease = Lease::with_clock(|| Duration::from_secs(NOW.get()));
        lease.started(7, at(100), WINDOW);
        lease
    }

    #[test]
    fn a_lease_counts_from_before_the_request_and_ends_exactly_then() {
        let lease = lease();
        at(159);
        assert!(lease.acting(7));
        at(160);
        assert!(!lease.acting(7));
        assert_eq!(lease.standing(), Standing::Paused);
    }

    #[test]
    fn a_slow_answer_shortens_the_lease_and_one_too_late_gives_none() {
        let lease = lease();
        at(150);
        lease.renewed(7, Duration::from_secs(105), WINDOW);
        at(164);
        assert!(lease.acting(7));
        at(165);
        assert!(!lease.acting(7));
        at(300);
        lease.renewed(7, Duration::from_secs(200), WINDOW);
        assert_eq!(lease.standing(), Standing::Paused);
        // An older answer never takes back what a newer one gave.
        lease.renewed(7, Duration::from_secs(290), WINDOW);
        lease.renewed(7, Duration::from_secs(250), WINDOW);
        at(349);
        assert!(lease.acting(7));
    }

    #[test]
    fn a_pause_keeps_the_epoch_and_a_renewal_ends_it() {
        let lease = lease();
        at(170);
        let impact = Impact {
            accounts: 3,
            running_algos: 1,
        };
        lease.notice(|| impact);
        lease.notice(|| unreachable!("counted once"));
        lease.renewed(7, at(180), WINDOW);
        assert!(lease.acting(7));
        let summary = lease.summary();
        assert_eq!((summary.paused, summary.fenced), (1, 0));
        let pause = &summary.pauses[0];
        assert_eq!((pause.lasted_ms, pause.fenced), (20_000, false));
        assert_eq!(pause.impact, Some(impact));
        assert_eq!(summary.least_left_ms, Some(0));
    }

    #[test]
    fn a_fence_ends_every_user_of_that_epoch_for_good() {
        let lease = lease();
        lease.fenced(6);
        assert!(lease.acting(7), "an older epoch's fence says nothing now");
        at(200);
        lease.fenced(7);
        assert_eq!(lease.standing(), Standing::None);
        lease.renewed(7, at(201), WINDOW);
        assert!(!lease.acting(7), "a late renewal brings nothing back");
        lease.started(9, at(202), WINDOW);
        lease.started(8, at(203), WINDOW);
        assert!(lease.acting(9) && !lease.acting(8) && !lease.acting(7));
    }

    #[test]
    fn it_is_off_unless_asked_for_and_never_leaves_the_machine_unchecked() {
        let local = Some("postgres://exchange_box:secret-word@127.0.0.1/postgres");
        let remote = Some("postgres://exchange_box:secret-word@192.0.2.7/postgres");
        let named = Some("01");
        assert!(config(None, None, None, None).unwrap().is_none());
        assert!(config(Some("off"), remote, None, named).unwrap().is_none());
        assert!(
            config(Some("shadow"), local, None, named)
                .unwrap()
                .is_some()
        );
        let checked = config(Some("shadow"), remote, Some("/ca.crt"), named).unwrap();
        assert_eq!(format!("{checked:?}"), "Some(Database)");
        let mixed = Some("postgres://exchange_box:secret-word@127.0.0.1,192.0.2.7/postgres");
        for (mode, login, name) in [
            (Some("on"), local, named),
            (Some("shadow"), None, named),
            (Some("shadow"), local, None),
            (Some("shadow"), remote, named),
            (Some("shadow"), mixed, named),
            (Some("shadow"), Some("secret-word"), named),
        ] {
            let error = config(mode, login, None, name).unwrap_err();
            assert!(!error.contains("secret-word"), "{error}");
        }
    }
}
