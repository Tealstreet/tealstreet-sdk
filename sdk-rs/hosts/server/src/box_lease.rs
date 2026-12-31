//! One lease for the whole box, in shadow: it records what it would have done
//! and has no authority. Nothing outside this module reads it, so it cannot
//! refuse, stop or allow anything. The per-user leases in `router_lease` decide.
//! Contract: `DESIGN.md`, "Box lease (shadow)".
use crate::accounts::Registry;
use crate::router_lease::CLOCK_SKEW_MS;
use axum::{
    Router,
    body::Bytes,
    extract::{ConnectInfo, DefaultBodyLimit, State as Extract},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
    routing::post,
};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet, VecDeque};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;
use tokio::time::Instant;

/// The longest time one renewal may cover.
pub const GRANT_MS: u64 = 120_000;
const MAX_SAFE_INTEGER: u64 = (1 << 53) - 1;
const MAX_PLACEMENTS: usize = 65_536;
/// Lapses kept with their detail; the total keeps counting.
const KEPT_LAPSES: usize = 32;
const BODY_MAX: usize = 4096;
const ARRIVAL: Duration = Duration::from_secs(60);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Mode {
    #[default]
    Off,
    Shadow,
}

impl Mode {
    /// Without the router's id for this box, every message would be refused.
    pub fn parse(value: Option<&str>, box_id: Option<&str>) -> Result<Self, String> {
        match value {
            None | Some("off") => Ok(Self::Off),
            Some("shadow") if box_id.is_none() => {
                Err("TEALSTREET_ROUTER_BOX_ID is required when TEALSTREET_BOX_LEASE=shadow".into())
            }
            Some("shadow") => Ok(Self::Shadow),
            _ => Err("TEALSTREET_BOX_LEASE must be off or shadow".into()),
        }
    }
}

/// The two independent senders. Either one alone keeps the lease.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Lane {
    Alarm,
    Cron,
}

/// `box` is the router's id for this box. A renewal or placement counts only for
/// the exact process and term it names.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Renewal {
    pub r#box: String,
    pub lane: Lane,
    pub boot_id: String,
    pub term: u64,
    pub sequence: u64,
    pub issued_at: u64,
    pub not_after: u64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Placement {
    pub r#box: String,
    pub user_id: String,
    pub boot_id: String,
    pub term: u64,
    pub owner_epoch: u64,
    pub sequence: u64,
    pub issued_at: u64,
}

/// `mode` and `enforcing` say that this answer proves nothing about ownership.
/// A refused message still names the current process and term.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Ack {
    pub mode: &'static str,
    pub enforcing: bool,
    pub accepted: bool,
    pub boot_id: &'static str,
    pub term: u64,
    pub lease_until: Option<u64>,
    pub checked_at: u64,
}

/// Time between accepted renewals, from one sender or from both together.
#[derive(Default)]
struct Pace {
    accepted: u64,
    last: Option<Instant>,
    longest: Duration,
}

impl Pace {
    fn accept(&mut self) {
        let now = Instant::now();
        if let Some(last) = self.last {
            self.longest = self.longest.max(now - last);
        }
        self.last = Some(now);
        self.accepted += 1;
    }
    fn summary(&self) -> PaceSummary {
        let since = self.last.map(|last| last.elapsed());
        PaceSummary {
            accepted: self.accepted,
            since_last_ms: since.map(millis),
            // A gap that is still open counts too.
            longest_gap_ms: millis(self.longest.max(since.unwrap_or_default())),
        }
    }
}

fn millis(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct PaceSummary {
    accepted: u64,
    since_last_ms: Option<u64>,
    longest_gap_ms: u64,
}

/// What an enforced lapse would have stopped.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Impact {
    pub accounts: usize,
    pub running_algos: usize,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct Lapse {
    term: u64,
    noticed_at: u64,
    placements: usize,
    /// Counted by the next tick, outside this module's lock.
    impact: Option<Impact>,
}

#[derive(Default)]
struct State {
    term: u64,
    until: Option<(u64, Instant)>,
    alarm: Pace,
    cron: Pace,
    both: Pace,
    alarm_sequence: u64,
    cron_sequence: u64,
    /// `(ownerEpoch, sequence)` and when it arrived.
    placements: HashMap<String, ((u64, u64), Instant)>,
    cleared: Option<Instant>,
    lapsed: u64,
    lapses: VecDeque<Lapse>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Summary {
    mode: &'static str,
    router_box_id: Option<String>,
    boot_id: &'static str,
    term: u64,
    lease_until: Option<u64>,
    alarm: PaceSummary,
    cron: PaceSummary,
    both: PaceSummary,
    placements: usize,
    /// Hosted users on this box that an enforced box lease would refuse now.
    live_users_without_placement: usize,
    lapsed: u64,
    lapses: Vec<Lapse>,
    checked_at: u64,
}

pub struct BoxLease {
    box_id: Option<String>,
    boot_id: &'static str,
    state: Mutex<State>,
    clock: Arc<dyn Fn() -> u64 + Send + Sync>,
}

impl BoxLease {
    pub fn new(box_id: Option<String>) -> Self {
        Self::with_clock(box_id, Arc::new(crate::accounts::now_ms))
    }

    fn with_clock(box_id: Option<String>, clock: Arc<dyn Fn() -> u64 + Send + Sync>) -> Self {
        Self {
            box_id,
            boot_id: crate::state::boot_id(),
            state: Mutex::new(State {
                term: 1,
                ..State::default()
            }),
            clock,
        }
    }

    /// Ends the term once its lease ran out by either clock. Runs under the lock
    /// before anything is accepted, so nothing can renew or join an ended term.
    fn observe(&self, state: &mut State) {
        let now = (self.clock)();
        if state
            .until
            .is_none_or(|(until, deadline)| now <= until && Instant::now() <= deadline)
        {
            return;
        }
        state.until = None;
        state.lapsed += 1;
        if state.lapses.len() == KEPT_LAPSES {
            state.lapses.pop_front();
        }
        state.lapses.push_back(Lapse {
            term: state.term,
            noticed_at: now,
            placements: state.placements.len(),
            impact: None,
        });
        state.placements.clear();
        state.term += 1;
    }

    fn ack(&self, state: &State, accepted: bool) -> Ack {
        Ack {
            mode: "shadow",
            enforcing: false,
            accepted,
            boot_id: self.boot_id,
            term: state.term,
            lease_until: state.until.map(|(until, _)| until),
            checked_at: (self.clock)(),
        }
    }

    fn addressed(&self, box_id: &str, issued_at: u64, numbers: &[u64]) -> bool {
        self.box_id.as_deref() == Some(box_id)
            && (self.clock)().abs_diff(issued_at) <= CLOCK_SKEW_MS
            && numbers
                .iter()
                .all(|number| (1..=MAX_SAFE_INTEGER).contains(number))
    }

    pub fn renew(&self, renewal: &Renewal) -> Result<Ack, &'static str> {
        let now = (self.clock)();
        if !self.addressed(
            &renewal.r#box,
            renewal.issued_at,
            &[renewal.term, renewal.sequence, renewal.not_after],
        ) || renewal.not_after <= now
            || renewal.not_after <= renewal.issued_at
            || renewal.not_after - renewal.issued_at > GRANT_MS
        {
            return Err("invalid box renewal");
        }
        let mut state = self.state.lock().unwrap();
        self.observe(&mut state);
        let last = match renewal.lane {
            Lane::Alarm => state.alarm_sequence,
            Lane::Cron => state.cron_sequence,
        };
        if renewal.boot_id != self.boot_id || renewal.term != state.term || renewal.sequence <= last
        {
            return Ok(self.ack(&state, false));
        }
        match renewal.lane {
            Lane::Alarm => {
                state.alarm_sequence = renewal.sequence;
                state.alarm.accept();
            }
            Lane::Cron => {
                state.cron_sequence = renewal.sequence;
                state.cron.accept();
            }
        }
        state.both.accept();
        let deadline = Instant::now() + Duration::from_millis(renewal.not_after - now);
        // The senders do not wait for each other: the later end counts.
        state.until = Some(
            state
                .until
                .map_or((renewal.not_after, deadline), |(until, held)| {
                    (until.max(renewal.not_after), held.max(deadline))
                }),
        );
        Ok(self.ack(&state, true))
    }

    pub fn place(&self, placement: &Placement) -> Result<Ack, &'static str> {
        let user = &placement.user_id;
        if !self.addressed(
            &placement.r#box,
            placement.issued_at,
            &[placement.term, placement.owner_epoch, placement.sequence],
        ) || user.is_empty()
            || user.len() > 512
            || user.chars().any(char::is_control)
        {
            return Err("invalid user placement");
        }
        let mut state = self.state.lock().unwrap();
        self.observe(&mut state);
        let incoming = (placement.owner_epoch, placement.sequence);
        let known = state.placements.get(user);
        let accepted = placement.boot_id == self.boot_id
            && placement.term == state.term
            && state.until.is_some()
            && known.is_none_or(|(held, _)| incoming > *held)
            && (known.is_some() || state.placements.len() < MAX_PLACEMENTS);
        if accepted {
            let placed = (incoming, Instant::now());
            state.placements.insert(user.clone(), placed);
        }
        Ok(self.ack(&state, accepted))
    }

    /// Notices a lapse without traffic and counts what it would have stopped.
    /// The caller's locks are taken in `impact`, never under this one.
    pub fn tick(&self, impact: impl FnOnce() -> Impact) {
        {
            let mut state = self.state.lock().unwrap();
            self.observe(&mut state);
            if state.lapses.iter().all(|lapse| lapse.impact.is_some()) {
                return;
            }
        }
        let impact = impact();
        let mut state = self.state.lock().unwrap();
        for lapse in state
            .lapses
            .iter_mut()
            .filter(|lapse| lapse.impact.is_none())
        {
            lapse.impact = Some(impact);
            crate::state::Log::warn(&format!(
                "box lease shadow: term {} ran out; enforced it would have stopped accounts={} running_algos={} placements={}",
                lapse.term, impact.accounts, impact.running_algos, lapse.placements
            ));
        }
    }

    /// Once a minute, forgets users who left, so that a long term does not fill up with them.
    /// A placement comes before its socket, so a new one stays for a minute; by then an old
    /// message for a forgotten user is too old to be accepted.
    pub fn forget_departed(&self, hosted: impl FnOnce() -> HashSet<String>) {
        {
            let mut state = self.state.lock().unwrap();
            if state.placements.is_empty() || state.cleared.is_some_and(|at| at.elapsed() < ARRIVAL)
            {
                return;
            }
            state.cleared = Some(Instant::now());
        }
        let hosted = hosted();
        self.state
            .lock()
            .unwrap()
            .placements
            .retain(|user, (_, placed)| hosted.contains(user) || placed.elapsed() < ARRIVAL);
    }

    fn summary(&self, live_users: &HashSet<String>) -> Summary {
        let mut state = self.state.lock().unwrap();
        self.observe(&mut state);
        Summary {
            mode: "shadow",
            router_box_id: self.box_id.clone(),
            boot_id: self.boot_id,
            term: state.term,
            lease_until: state.until.map(|(until, _)| until),
            alarm: state.alarm.summary(),
            cron: state.cron.summary(),
            both: state.both.summary(),
            placements: state.placements.len(),
            live_users_without_placement: live_users
                .iter()
                .filter(|user| !state.placements.contains_key(*user))
                .count(),
            lapsed: state.lapsed,
            lapses: state.lapses.iter().cloned().collect(),
            checked_at: (self.clock)(),
        }
    }
}

struct Routes {
    lease: Arc<BoxLease>,
    registry: Weak<Registry>,
    verifier: Arc<crate::access::Verifier>,
    /// Budgets of their own: shadow traffic takes nothing from heartbeats or proofs, and a
    /// burst of placements cannot hold back a renewal and look like a lapse.
    renewals: crate::access::Limiter,
    placements: crate::access::Limiter,
}

/// The shadow's routes and its tick; with the lease off there are none.
pub fn routes(
    lease: Arc<BoxLease>,
    registry: &Arc<Registry>,
    verifier: Arc<crate::access::Verifier>,
) -> Router {
    let weak = Arc::downgrade(registry);
    tokio::spawn({
        let (lease, registry) = (lease.clone(), weak.clone());
        async move {
            loop {
                tokio::time::sleep(Duration::from_millis(500)).await;
                let Some(registry) = registry.upgrade() else {
                    return;
                };
                lease.tick(|| registry.box_lease_impact());
                lease.forget_departed(|| registry.hosted_users());
            }
        }
    });
    Router::new()
        .route("/lease/box-renewal", post(box_renewal))
        .route("/lease/user-placement", post(user_placement))
        .route("/admin/box-lease/summary", post(box_lease_summary))
        .layer(DefaultBodyLimit::max(BODY_MAX))
        .with_state(Arc::new(Routes {
            lease,
            registry: weak,
            verifier,
            renewals: crate::access::Limiter::default(),
            placements: crate::access::Limiter::router_heartbeats(),
        }))
}

fn answer(body: impl Serialize) -> Response {
    let mut response = axum::Json(body).into_response();
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

impl Routes {
    /// The same Access identity as `/lease/router-heartbeat`.
    async fn read<T: for<'de> Deserialize<'de>>(
        &self,
        limiter: &crate::access::Limiter,
        peer: SocketAddr,
        headers: &HeaderMap,
        body: &Bytes,
    ) -> Result<T, StatusCode> {
        if !limiter.allow(peer.ip()) {
            return Err(StatusCode::TOO_MANY_REQUESTS);
        }
        let token = headers
            .get("Cf-Access-Jwt-Assertion")
            .and_then(|token| token.to_str().ok())
            .ok_or(StatusCode::FORBIDDEN)?;
        if !self.verifier.verify(token).await {
            return Err(StatusCode::FORBIDDEN);
        }
        serde_json::from_slice(body).map_err(|_| StatusCode::BAD_REQUEST)
    }
}

async fn box_renewal(
    Extract(routes): Extract<Arc<Routes>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let read = routes.read::<Renewal>(&routes.renewals, peer, &headers, &body);
    match read.await {
        Ok(renewal) => routes.lease.renew(&renewal).map_or_else(
            |_| StatusCode::BAD_REQUEST.into_response(),
            |ack| answer(&ack),
        ),
        Err(status) => status.into_response(),
    }
}

async fn user_placement(
    Extract(routes): Extract<Arc<Routes>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let read = routes.read::<Placement>(&routes.placements, peer, &headers, &body);
    match read.await {
        Ok(placement) => routes.lease.place(&placement).map_or_else(
            |_| StatusCode::BAD_REQUEST.into_response(),
            |ack| answer(&ack),
        ),
        Err(status) => status.into_response(),
    }
}

/// Counts and times only: no user, account or address.
async fn box_lease_summary(
    Extract(routes): Extract<Arc<Routes>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
) -> Response {
    if !crate::http::admin_peer(&headers, peer) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let Some(registry) = routes.registry.upgrade() else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    answer(routes.lease.summary(&registry.hosted_users()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn setup() -> (BoxLease, Arc<AtomicU64>) {
        let now = Arc::new(AtomicU64::new(1_000_000));
        let clock = now.clone();
        (
            BoxLease::with_clock(
                Some("01".into()),
                Arc::new(move || clock.load(Ordering::Relaxed)),
            ),
            now,
        )
    }

    async fn advance(now: &AtomicU64, ms: u64) {
        now.fetch_add(ms, Ordering::Relaxed);
        tokio::time::advance(Duration::from_millis(ms)).await;
    }

    fn renewal(now: &AtomicU64, lane: Lane, term: u64, sequence: u64) -> Renewal {
        let issued_at = now.load(Ordering::Relaxed);
        Renewal {
            r#box: "01".into(),
            lane,
            boot_id: crate::state::boot_id().into(),
            term,
            sequence,
            issued_at,
            not_after: issued_at + GRANT_MS,
        }
    }

    fn placement(now: &AtomicU64, user: &str, term: u64, tuple: (u64, u64)) -> Placement {
        Placement {
            r#box: "01".into(),
            user_id: user.into(),
            boot_id: crate::state::boot_id().into(),
            term,
            owner_epoch: tuple.0,
            sequence: tuple.1,
            issued_at: now.load(Ordering::Relaxed),
        }
    }

    #[test]
    fn it_is_off_unless_asked_for_and_cannot_be_enforced() {
        let named = Some("01");
        assert_eq!(Mode::parse(None, None).unwrap(), Mode::Off);
        assert_eq!(Mode::parse(Some("off"), None).unwrap(), Mode::Off);
        assert_eq!(Mode::parse(Some("shadow"), named).unwrap(), Mode::Shadow);
        assert!(Mode::parse(Some("shadow"), None).is_err());
        for value in ["on", "enforce", "1", ""] {
            assert!(Mode::parse(Some(value), named).is_err());
        }
    }

    #[tokio::test(start_paused = true)]
    async fn either_sender_alone_keeps_the_term() {
        for lane in [Lane::Alarm, Lane::Cron] {
            let (lease, now) = setup();
            for sequence in 1..=5 {
                let ack = lease.renew(&renewal(&now, lane, 1, sequence)).unwrap();
                assert!(ack.accepted && ack.term == 1);
                assert!(!ack.enforcing && ack.mode == "shadow");
                advance(&now, GRANT_MS - 1).await;
            }
            assert_eq!(lease.summary(&HashSet::new()).lapsed, 0);
        }
    }

    /// What a sender running the first version of the protocol puts on the wire. Changing a
    /// field here means that a sender still on older code can no longer renew.
    fn first_version(now: &AtomicU64, lane: &str, boot: &str, term: u64, sequence: u64) -> Renewal {
        let issued_at = now.load(Ordering::Relaxed);
        serde_json::from_value(serde_json::json!({
            "box": "01", "lane": lane, "bootId": boot, "term": term, "sequence": sequence,
            "issuedAt": issued_at, "notAfter": issued_at + 120_000,
        }))
        .unwrap()
    }

    #[tokio::test(start_paused = true)]
    async fn the_lease_holds_while_either_sender_renews_and_never_for_an_earlier_process() {
        const STEP_MS: u64 = 10_000;
        const PAUSE: std::ops::Range<u64> = 60..90; // five minutes
        let boot = crate::state::boot_id();
        for (paused, period) in [("alarm", 1), ("cron", 6)] {
            let (lease, now) = setup();
            let (mut alarm, mut cron, mut foreign) = (0, 0, 1_000);
            let mut held = 0;
            for step in 0..150 {
                let running = |lane: &str| lane != paused || !PAUSE.contains(&step);
                // Every sixth step both renew in the same moment, in either order.
                let mut due = Vec::new();
                if running("alarm") {
                    alarm += 1;
                    due.push(("alarm", alarm));
                }
                if step % 6 == 0 && running("cron") {
                    cron += 1;
                    due.push(("cron", cron));
                }
                if step % 12 == 0 {
                    due.reverse();
                }
                for (lane, sequence) in due {
                    let renewal = first_version(&now, lane, boot, 1, sequence);
                    assert!(lease.renew(&renewal).unwrap().accepted, "{lane} {step}");
                }
                let ack = lease
                    .place(&placement(&now, "u", 1, (1, step + 1)))
                    .unwrap();
                assert!(ack.accepted, "the lease ended at step {step}");
                let until = ack.lease_until.unwrap();
                assert!(until >= held, "a renewal never shortens the lease");
                held = until;
                // A sender left over from the process before this one: a valid term and always
                // the newest sequence, yet it extends nothing and uses up no sequence.
                for lane in ["alarm", "cron"] {
                    foreign += 1;
                    let stale = first_version(&now, lane, "an-earlier-process", 1, foreign);
                    let ack = lease.renew(&stale).unwrap();
                    assert!(!ack.accepted);
                    assert_eq!((ack.boot_id, ack.lease_until), (boot, Some(held)));
                }
                advance(&now, STEP_MS).await;
            }
            let summary = lease.summary(&HashSet::new());
            assert_eq!((summary.term, summary.lapsed), (1, 0));
            let pace = if paused == "alarm" {
                &summary.alarm
            } else {
                &summary.cron
            };
            assert_eq!(pace.longest_gap_ms, (30 + period) * STEP_MS, "{paused}");
            // Once both are silent the earlier process still cannot keep the lease alive.
            for _ in 0..13 {
                foreign += 1;
                let stale = first_version(&now, "alarm", "an-earlier-process", 1, foreign);
                assert!(!lease.renew(&stale).unwrap().accepted);
                advance(&now, STEP_MS).await;
            }
            assert_eq!(lease.summary(&HashSet::new()).lapsed, 1);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_lapse_ends_the_term_and_every_placement_for_good() {
        let (lease, now) = setup();
        lease.renew(&renewal(&now, Lane::Alarm, 1, 1)).unwrap();
        assert!(
            lease
                .place(&placement(&now, "u", 1, (1, 1)))
                .unwrap()
                .accepted
        );
        advance(&now, GRANT_MS + 1).await;
        // The renewal itself finds the lapse: it can neither revive nor extend the term.
        let late = lease.renew(&renewal(&now, Lane::Alarm, 1, 2)).unwrap();
        assert!(!late.accepted);
        assert_eq!((late.term, late.lease_until), (2, None));
        assert!(
            !lease
                .place(&placement(&now, "u", 1, (1, 2)))
                .unwrap()
                .accepted
        );
        assert!(
            !lease
                .place(&placement(&now, "u", 2, (1, 3)))
                .unwrap()
                .accepted,
            "the new term has no lease yet"
        );
        assert!(
            lease
                .renew(&renewal(&now, Lane::Cron, 2, 1))
                .unwrap()
                .accepted
        );
        let users = HashSet::from(["u".to_owned()]);
        assert_eq!(lease.summary(&users).live_users_without_placement, 1);
        assert!(
            lease
                .place(&placement(&now, "u", 2, (1, 4)))
                .unwrap()
                .accepted
        );
        assert_eq!(lease.summary(&users).live_users_without_placement, 0);
    }

    #[tokio::test(start_paused = true)]
    async fn the_monotonic_clock_ends_a_lease_the_wall_clock_would_keep() {
        let (lease, now) = setup();
        lease.renew(&renewal(&now, Lane::Alarm, 1, 1)).unwrap();
        tokio::time::advance(Duration::from_millis(GRANT_MS + 1)).await;
        now.fetch_sub(60_000, Ordering::Relaxed);
        assert_eq!(lease.summary(&HashSet::new()).term, 2);
    }

    #[tokio::test(start_paused = true)]
    async fn an_older_shorter_or_foreign_renewal_never_changes_the_lease() {
        let (lease, now) = setup();
        let until = lease
            .renew(&renewal(&now, Lane::Alarm, 1, 5))
            .unwrap()
            .lease_until;
        for sequence in [4, 5] {
            assert!(
                !lease
                    .renew(&renewal(&now, Lane::Alarm, 1, sequence))
                    .unwrap()
                    .accepted
            );
        }
        let short = Renewal {
            not_after: now.load(Ordering::Relaxed) + 1_000,
            ..renewal(&now, Lane::Cron, 1, 1)
        };
        let ack = lease.renew(&short).unwrap();
        assert!(ack.accepted);
        assert_eq!(ack.lease_until, until, "the later end counts");
        let other_process = Renewal {
            boot_id: "another".into(),
            ..renewal(&now, Lane::Alarm, 1, 6)
        };
        let ack = lease.renew(&other_process).unwrap();
        assert!(!ack.accepted);
        assert_eq!(ack.boot_id, crate::state::boot_id());
    }

    #[tokio::test(start_paused = true)]
    async fn malformed_messages_are_refused() {
        let (lease, now) = setup();
        let at = now.load(Ordering::Relaxed);
        let base = || renewal(&now, Lane::Alarm, 1, 1);
        for bad in [
            Renewal {
                r#box: "02".into(),
                ..base()
            },
            Renewal {
                sequence: 0,
                ..base()
            },
            Renewal {
                issued_at: at - CLOCK_SKEW_MS - 1,
                ..base()
            },
            Renewal {
                not_after: at + GRANT_MS + 1,
                ..base()
            },
            Renewal {
                not_after: at,
                ..base()
            },
        ] {
            assert!(lease.renew(&bad).is_err());
        }
        lease.renew(&base()).unwrap();
        for bad in [
            placement(&now, "", 1, (1, 1)),
            placement(&now, "a\nb", 1, (1, 1)),
            placement(&now, "u", 1, (0, 1)),
        ] {
            assert!(lease.place(&bad).is_err());
        }
        assert!(
            BoxLease::new(None).renew(&base()).is_err(),
            "an unnamed box"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn an_older_placement_never_replaces_a_newer_one() {
        let (lease, now) = setup();
        lease.renew(&renewal(&now, Lane::Alarm, 1, 1)).unwrap();
        for (tuple, accepted) in [
            ((2, 3), true),
            ((2, 3), false),
            ((1, 9), false),
            ((3, 1), true),
        ] {
            assert_eq!(
                lease
                    .place(&placement(&now, "u", 1, tuple))
                    .unwrap()
                    .accepted,
                accepted
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn users_who_left_are_forgotten_but_one_on_the_way_is_not() {
        let (lease, now) = setup();
        lease.renew(&renewal(&now, Lane::Alarm, 1, 1)).unwrap();
        for user in ["stays", "left"] {
            lease.place(&placement(&now, user, 1, (1, 1))).unwrap();
        }
        let hosted = || HashSet::from(["stays".to_owned()]);
        lease.forget_departed(hosted);
        assert_eq!(lease.summary(&hosted()).placements, 2, "too early to tell");
        advance(&now, 61_000).await;
        lease.place(&placement(&now, "arrives", 1, (1, 1))).unwrap();
        lease.forget_departed(|| {
            assert!(
                lease.state.try_lock().is_ok(),
                "the caller takes its own locks"
            );
            hosted()
        });
        let summary = lease.summary(&hosted());
        assert_eq!(summary.placements, 2);
        assert_eq!(summary.live_users_without_placement, 0);
        assert_eq!(
            lease
                .summary(&HashSet::from(["left".to_owned()]))
                .live_users_without_placement,
            1
        );
        lease.forget_departed(|| panic!("at most once a minute"));
        let again = lease.place(&placement(&now, "left", 1, (1, 2))).unwrap();
        assert!(again.accepted, "a user who comes back is placed again");
    }

    #[tokio::test(start_paused = true)]
    async fn gaps_and_the_effect_of_a_lapse_are_recorded() {
        let (lease, now) = setup();
        lease.tick(|| panic!("nothing to count"));
        lease.renew(&renewal(&now, Lane::Alarm, 1, 1)).unwrap();
        advance(&now, 40_000).await;
        lease.renew(&renewal(&now, Lane::Cron, 1, 1)).unwrap();
        advance(&now, 30_000).await;
        lease.renew(&renewal(&now, Lane::Alarm, 1, 2)).unwrap();
        let summary = lease.summary(&HashSet::new());
        assert_eq!(summary.alarm.longest_gap_ms, 70_000);
        assert_eq!(summary.both.longest_gap_ms, 40_000);
        assert_eq!(summary.cron.accepted, 1);
        advance(&now, GRANT_MS + 1).await;
        let impact = Impact {
            accounts: 3,
            running_algos: 2,
        };
        // Counting takes the caller's locks, so it must not run under this one.
        lease.tick(|| {
            assert!(lease.state.try_lock().is_ok());
            impact
        });
        lease.tick(|| panic!("a lapse is counted once"));
        let summary = lease.summary(&HashSet::new());
        assert_eq!(summary.lapsed, 1);
        assert_eq!(summary.lapses[0].impact, Some(impact));
        assert_eq!(
            summary.both.longest_gap_ms,
            GRANT_MS + 1,
            "an open gap counts"
        );
    }

    #[tokio::test]
    async fn the_routes_need_the_access_identity_and_change_no_real_lease() {
        let registry = crate::accounts::tests::registry();
        let lease = Arc::new(BoxLease::new(Some("01".into())));
        let verifier = Arc::new(crate::access::tests::verifier().await);
        let router = routes(lease, &registry, verifier);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(
                listener,
                router.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
            .unwrap();
        });
        let client = reqwest::Client::new();
        let token = crate::access::tests::token(serde_json::json!({}), "test");
        let now = crate::accounts::now_ms();
        let boot = crate::state::boot_id();
        let renewal = serde_json::json!({"box":"01","lane":"cron","bootId":boot,"term":1,
            "sequence":1,"issuedAt":now,"notAfter":now + GRANT_MS});
        let placement = serde_json::json!({"box":"01","userId":"u","bootId":boot,"term":1,
            "ownerEpoch":1,"sequence":1,"issuedAt":now});
        let post = |path: &str, body: &serde_json::Value, token: Option<&str>| {
            let mut call = client
                .post(format!("http://{address}{path}"))
                .body(body.to_string());
            if let Some(token) = token {
                call = call.header("Cf-Access-Jwt-Assertion", token);
            }
            call.send()
        };
        for (path, body) in [
            ("/lease/box-renewal", &renewal),
            ("/lease/user-placement", &placement),
        ] {
            for bad in [None, Some("forged")] {
                let refused = post(path, body, bad).await.unwrap();
                assert_eq!(refused.status(), StatusCode::FORBIDDEN);
            }
            let mut unknown = body.clone();
            unknown["extra"] = true.into();
            let refused = post(path, &unknown, Some(&token)).await.unwrap();
            assert_eq!(refused.status(), StatusCode::BAD_REQUEST);
            let taken = post(path, body, Some(&token)).await.unwrap();
            assert_eq!(taken.status(), StatusCode::OK);
            assert_eq!(taken.headers()[header::CACHE_CONTROL], "no-store");
            let ack: serde_json::Value =
                serde_json::from_slice(&taken.bytes().await.unwrap()).unwrap();
            assert_eq!(ack["accepted"], true, "{path}");
            assert_eq!(ack["mode"], "shadow");
            assert_eq!(ack["enforcing"], false);
        }
        assert!(
            registry.router_leases.lookup("u").is_none(),
            "a shadow placement is no lease"
        );
        let summary = post("/admin/box-lease/summary", &serde_json::json!({}), None)
            .await
            .unwrap();
        let summary = summary.bytes().await.unwrap();
        let summary: serde_json::Value = serde_json::from_slice(&summary).unwrap();
        assert_eq!(summary["placements"], 1);
        assert_eq!(summary["cron"]["accepted"], 1);
        server.abort();
    }

    #[tokio::test(start_paused = true)]
    async fn kept_lapses_are_bounded() {
        let (lease, now) = setup();
        for term in 1..=40 {
            lease
                .renew(&renewal(&now, Lane::Alarm, term, term))
                .unwrap();
            advance(&now, GRANT_MS + 1).await;
        }
        let summary = lease.summary(&HashSet::new());
        assert_eq!((summary.lapsed, summary.lapses.len()), (40, KEPT_LAPSES));
    }
}
