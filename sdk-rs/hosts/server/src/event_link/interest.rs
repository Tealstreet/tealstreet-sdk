//! The box's side of interest (§8) and its unacked gaps (§7). Pure state, so
//! the link task and its tests drive it with their own clock.
use super::Observation;
use super::positions::Shape;
use std::collections::{HashMap, HashSet};
use std::time::Duration;
use tealstreet_events::v1::{AccountKind, AccountRef, BoxFrame, Interest, InterestTarget, LinkGap};
use tokio::time::Instant;

/// Distinct (owner, account, stream) leases one link keeps; more are refused.
pub(crate) const MAX_LEASES: usize = 16_384;
/// Epochs with an unacked gap; more are refused, never evicted.
pub(crate) const MAX_GAPS: usize = 4_096;

type LeaseKey = (String, Option<String>);

struct Terms {
    cadence: Duration,
    t1: bool,
    expires: Instant,
    /// Set when the lease is added; a renewal keeps it, a withdrawal and a
    /// new lease for the same key does not.
    generation: u64,
}

/// The leases covering one account, each with its generation: what a frame's
/// send history belongs to.
pub(crate) type Watch = Vec<(Option<String>, u64)>;

/// History written under `written` still paces `current` while every lease of
/// `current` was already part of it: coverage that only shrank keeps its
/// pacing, while a new lease generation (an added or renewed-after-lapse key)
/// starts afresh.
fn paces(written: &Watch, current: &Watch) -> bool {
    current.iter().all(|lease| written.contains(lease))
}

struct Sent {
    at: Instant,
    shape: Shape,
    epoch: String,
    t1: bool,
    /// The watch the frame was written under; history counts only while the
    /// account's watch is still this one.
    watch: Watch,
}

/// The leases the hub holds on this box, keyed by owner and account. Phase 1
/// serves `positions` only; other targets are ignored.
#[derive(Default)]
pub(crate) struct Leases {
    terms: HashMap<LeaseKey, Terms>,
    /// The last frame written per (owner, account digest), for cadence and
    /// change. Kept while a lease covers the account, whether or not its last
    /// read answered, so `slow` holds across a read timeout.
    sent: HashMap<(String, String), Sent>,
    /// `slow`: no stream goes faster than this on the current link.
    floor: Duration,
    /// The next lease's generation.
    generations: u64,
}

pub(crate) enum Applied {
    /// A new watch: no lease had this key, or it had lapsed.
    Added,
    /// The same watch, renewed (its terms may change).
    Renewed,
    Withdrawn,
    /// A stream this build does not serve yet, or the lease table is full.
    Ignored,
}

impl Leases {
    /// `received` is when the reader took the frame off the socket, so a lease
    /// queued behind a slow write is not lengthened.
    pub fn apply(&mut self, interest: &Interest, received: Instant) -> Applied {
        if interest.target != InterestTarget::Stream(AccountKind::Positions) {
            return Applied::Ignored;
        }
        // A lease that lapsed before this frame was read is gone, even if the
        // expiry pass has not run: renewing its key starts a new watch.
        self.expire(received);
        let key = (interest.owner.clone(), interest.account.clone());
        if interest.lease_ms == 0 {
            self.terms.remove(&key);
            self.forget_unwatched();
            return Applied::Withdrawn;
        }
        let (generation, applied) = match self.terms.get(&key) {
            Some(terms) => (terms.generation, Applied::Renewed),
            None if self.terms.len() >= MAX_LEASES => return Applied::Ignored,
            None => {
                self.generations += 1;
                (self.generations, Applied::Added)
            }
        };
        self.terms.insert(
            key,
            Terms {
                cadence: Duration::from_millis(interest.cadence_ms),
                t1: interest.t1,
                expires: received + Duration::from_millis(interest.lease_ms),
                generation,
            },
        );
        applied
    }

    pub fn slow(&mut self, floor_ms: u64) {
        self.floor = Duration::from_millis(floor_ms);
    }

    /// A new link keeps every lease (§8: one lapses only 2 minutes after its last
    /// renewal, so a link blip never blanks a widget; the hub re-sends or
    /// withdraws on `hello`). `slow` was the old link's, and every watched
    /// account sends at once.
    pub fn reconnected(&mut self) {
        self.floor = Duration::ZERO;
        self.sent.clear();
    }

    pub fn expire(&mut self, now: Instant) {
        let before = self.terms.len();
        self.terms.retain(|_, terms| terms.expires > now);
        if self.terms.len() != before {
            self.forget_unwatched();
        }
    }

    /// The fastest cadence and any T1 among the live leases covering an account.
    fn covering(&self, owner: &str, digest: &str) -> Option<(Duration, bool)> {
        self.terms
            .iter()
            .filter(|((o, account), _)| {
                o == owner && account.as_deref().is_none_or(|a| a == digest)
            })
            .map(|(_, terms)| (terms.cadence, terms.t1))
            .reduce(|(a, t), (b, u)| (a.min(b), t || u))
    }

    /// When the earliest watched account next falls due under the current
    /// terms and floor, so a send is not held to the next change-poll tick.
    /// Deadlines at or before `after` (the last poll, which already weighed
    /// them) are left to the change poll; with `None`, every deadline counts.
    pub fn next_due(&self, after: Option<Instant>) -> Option<Instant> {
        self.sent
            .iter()
            .filter_map(|((owner, digest), sent)| {
                let (cadence, _) = self.covering(owner, digest)?;
                // History from an earlier watch is due at once (`due`).
                paces(&sent.watch, &self.watch(owner, digest))
                    .then(|| sent.at + cadence.max(self.floor))
            })
            .filter(|due| after.is_none_or(|after| *due > after))
            .min()
    }

    /// Owners with a live lease, each once.
    pub fn owners(&self) -> Vec<String> {
        let owners: HashSet<&String> = self.terms.keys().map(|(owner, _)| owner).collect();
        owners.into_iter().cloned().collect()
    }

    /// The accounts `owner`'s leases name, or `None` when one covers them all,
    /// so the box reads only stores somebody watches.
    pub fn selection(&self, owner: &str) -> Option<Vec<String>> {
        let mut digests = Vec::new();
        for (o, account) in self.terms.keys() {
            if o == owner {
                digests.push(account.clone()?);
            }
        }
        Some(digests)
    }

    /// Which of `owner`'s observations to send now, and with T1 or not: at the
    /// fastest cadence any covering lease asks (never under `slow`), and at
    /// once on a new epoch, a change of side, size or `loaded`, or T1 turning
    /// on. Nothing is recorded until the frame is written (`record`).
    pub fn due(
        &self,
        owner: &str,
        observations: &[Observation],
        now: Instant,
    ) -> Vec<(usize, bool)> {
        let mut due = Vec::new();
        for (index, observation) in observations.iter().enumerate() {
            let digest = &observation.account.digest;
            let Some((cadence, t1)) = self.covering(owner, digest) else {
                continue;
            };
            let cadence = cadence.max(self.floor);
            let watch = self.watch(owner, digest);
            let send = self
                .sent
                .get(&(owner.to_owned(), digest.clone()))
                // A frame written under an earlier watch is no history for this one.
                .filter(|sent| paces(&sent.watch, &watch))
                .is_none_or(|sent| {
                    let elapsed = now.saturating_duration_since(sent.at);
                    elapsed >= cadence
                        || elapsed >= self.floor
                            && (sent.shape != observation.positions.shape
                                || sent.epoch != observation.epoch
                                || t1 && !sent.t1)
                });
            if send {
                due.push((index, t1));
            }
        }
        due
    }

    /// Until when a live lease covers this account (with T1, when `t1`): the
    /// latest expiry among them, since any one is enough.
    pub fn covered_until(&self, owner: &str, digest: &str, t1: bool) -> Option<Instant> {
        self.terms
            .iter()
            .filter(|((o, account), terms)| {
                o == owner && account.as_deref().is_none_or(|a| a == digest) && (!t1 || terms.t1)
            })
            .map(|(_, terms)| terms.expires)
            .max()
    }

    /// The leases covering this account now, by key and generation.
    pub fn watch(&self, owner: &str, digest: &str) -> Watch {
        let mut watch: Watch = self
            .terms
            .iter()
            .filter(|((o, account), _)| {
                o == owner && account.as_deref().is_none_or(|a| a == digest)
            })
            .map(|((_, account), terms)| (account.clone(), terms.generation))
            .collect();
        watch.sort();
        watch
    }

    /// A frame decided under `watch` was written for this account, with or
    /// without T1, at `at`. It is recorded only if the account's watch is
    /// unchanged: one withdrawn, or withdrawn and added again, while the frame
    /// was in flight keeps no history from it, so the new watch still gets its
    /// first frame at once. Other accounts' leases and `slow` do not matter.
    pub fn record(
        &mut self,
        owner: &str,
        observation: &Observation,
        t1: bool,
        at: Instant,
        watch: &Watch,
    ) {
        // No lease at all decided it, or the watch changed beyond a shrink.
        if watch.is_empty() || !paces(watch, &self.watch(owner, &observation.account.digest)) {
            return;
        }
        self.sent.insert(
            (owner.to_owned(), observation.account.digest.clone()),
            Sent {
                at,
                shape: observation.positions.shape.clone(),
                epoch: observation.epoch.clone(),
                t1,
                watch: watch.clone(),
            },
        );
    }

    /// Drops the send history of every account no live lease covers any more.
    fn forget_unwatched(&mut self) {
        let terms = &self.terms;
        self.sent.retain(|(owner, digest), _| {
            terms
                .keys()
                .any(|(o, account)| o == owner && account.as_deref().is_none_or(|a| a == digest))
        });
    }
}

struct Pending {
    gap: LinkGap,
    sent: bool,
}

/// One gap per epoch, widened in place and resent until acked (§7).
#[derive(Default)]
pub(crate) struct Gaps {
    by_epoch: HashMap<(String, String, String), Pending>,
    /// Every new or widened gap takes the next revision, so its id never
    /// repeats one an earlier ack retired.
    revisions: u64,
}

impl Gaps {
    /// Records evicted transitions `from..=to`. False when the ledger is full
    /// or the gap would not pass `BoxFrame::validate`: nothing invalid is kept.
    pub fn report(
        &mut self,
        owner: &str,
        account: AccountRef,
        epoch: &str,
        from: u64,
        to: u64,
        reason: &str,
    ) -> bool {
        let key = (owner.to_owned(), account.digest.clone(), epoch.to_owned());
        if let Some(pending) = self.by_epoch.get_mut(&key) {
            let (low, high) = (pending.gap.from_seq.min(from), pending.gap.to_seq.max(to));
            if !valid(&LinkGap::new(
                owner,
                account.clone(),
                epoch,
                from,
                to,
                reason,
                0,
            )) {
                return false;
            }
            if (low, high) != (pending.gap.from_seq, pending.gap.to_seq) {
                self.revisions += 1;
                let reason = pending.gap.reason.clone();
                pending.gap =
                    LinkGap::new(owner, account, epoch, low, high, &reason, self.revisions);
                pending.sent = false;
            }
            return true;
        }
        let gap = LinkGap::new(owner, account, epoch, from, to, reason, self.revisions + 1);
        if self.by_epoch.len() >= MAX_GAPS || !valid(&gap) {
            return false;
        }
        self.revisions += 1;
        self.by_epoch.insert(key, Pending { gap, sent: false });
        true
    }

    /// Retires the gaps the hub acked or refused; an older revision's ack
    /// leaves the widened gap pending.
    pub fn ack<'a>(&mut self, ids: impl IntoIterator<Item = &'a String>) {
        let ids: HashSet<&String> = ids.into_iter().collect();
        self.by_epoch
            .retain(|_, pending| !ids.contains(&pending.gap.id));
    }

    /// Gaps not yet sent on this link, marked sent.
    pub fn unsent(&mut self) -> Vec<LinkGap> {
        self.by_epoch
            .values_mut()
            .filter(|pending| !pending.sent)
            .map(|pending| {
                pending.sent = true;
                pending.gap.clone()
            })
            .collect()
    }

    /// A new link sends every unacked gap again.
    pub fn reconnected(&mut self) {
        for pending in self.by_epoch.values_mut() {
            pending.sent = false;
        }
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.by_epoch.len()
    }
}

fn valid(gap: &LinkGap) -> bool {
    BoxFrame::Gap(gap.clone()).validate().is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event_link::positions::project;
    use safe_cex_engine::model::{Position, PositionSide};

    const OWNER: &str = "auth0|user";

    fn digest(c: char) -> String {
        c.to_string().repeat(64)
    }

    fn interest(account: Option<String>, cadence_ms: u64, t1: bool, lease_ms: u64) -> Interest {
        Interest {
            owner: OWNER.into(),
            account,
            target: InterestTarget::Stream(AccountKind::Positions),
            cadence_ms,
            t1,
            lease_ms,
        }
    }

    /// `due`, then a successful write of each frame it names.
    fn send(
        leases: &mut Leases,
        owner: &str,
        seen: &[Observation],
        now: Instant,
    ) -> Vec<(usize, bool)> {
        let due = leases.due(owner, seen, now);
        for (index, t1) in &due {
            let watch = leases.watch(owner, &seen[*index].account.digest);
            leases.record(owner, &seen[*index], *t1, now, &watch);
        }
        due
    }

    fn observation(c: char, contracts: f64, epoch: &str) -> Observation {
        let rows = [Position {
            id: "p".into(),
            symbol: "BTCUSDT".into(),
            side: PositionSide::Long,
            entry_price: 1.0,
            notional: 1.0,
            leverage: 1.0,
            margin_type: None,
            position_mode: None,
            unrealized_pnl: 0.0,
            realized_pnl: None,
            contracts,
            liquidation_price: 0.0,
            margin_size: None,
            last_update: None,
        }];
        Observation {
            account: AccountRef {
                digest: digest(c),
                venue: "bybit".into(),
            },
            epoch: epoch.into(),
            owner_epoch: 1,
            current: Box::new(|| true),
            commit: Box::new(|send: &mut dyn FnMut()| {
                send();
                true
            }),
            observed_at: 1,
            positions: project(&rows, true, |_| None, |_| None),
        }
    }

    #[test]
    fn a_lease_sends_at_once_then_at_cadence() {
        let start = Instant::now();
        let mut leases = Leases::default();
        leases.apply(&interest(None, 60_000, false, 120_000), start);
        let seen = [observation('a', 1.0, "e:1"), observation('b', 1.0, "e:2")];
        assert_eq!(
            send(&mut leases, OWNER, &seen, start),
            vec![(0, false), (1, false)]
        );
        assert!(
            leases
                .due(OWNER, &seen, start + Duration::from_secs(59))
                .is_empty()
        );
        assert_eq!(
            leases
                .due(OWNER, &seen, start + Duration::from_secs(60))
                .len(),
            2
        );
        assert!(send(&mut leases, "other", &seen, start).is_empty());
    }

    #[test]
    fn a_change_of_size_epoch_or_t1_sends_at_once() {
        let start = Instant::now();
        let mut leases = Leases::default();
        leases.apply(&interest(None, 60_000, false, 120_000), start);
        send(&mut leases, OWNER, &[observation('a', 1.0, "e:1")], start);
        let soon = start + Duration::from_secs(1);
        assert_eq!(
            send(&mut leases, OWNER, &[observation('a', 2.0, "e:1")], soon),
            vec![(0, false)]
        );
        assert_eq!(
            send(&mut leases, OWNER, &[observation('a', 2.0, "e:2")], soon),
            vec![(0, false)]
        );
        leases.apply(&interest(None, 60_000, true, 120_000), soon);
        assert_eq!(
            send(&mut leases, OWNER, &[observation('a', 2.0, "e:2")], soon),
            vec![(0, true)],
            "amounts asked for go at once"
        );
    }

    #[test]
    fn matching_leases_merge_to_the_fastest_cadence_and_any_t1() {
        let start = Instant::now();
        let mut leases = Leases::default();
        leases.apply(&interest(None, 60_000, false, 120_000), start);
        leases.apply(&interest(Some(digest('a')), 5_000, true, 120_000), start);
        let seen = [observation('a', 1.0, "e:1"), observation('b', 1.0, "e:1")];
        assert_eq!(
            send(&mut leases, OWNER, &seen, start),
            vec![(0, true), (1, false)]
        );
        assert_eq!(
            send(&mut leases, OWNER, &seen, start + Duration::from_secs(5)),
            vec![(0, true)]
        );
    }

    #[test]
    fn slow_widens_cadence_until_the_next_link() {
        let start = Instant::now();
        let mut leases = Leases::default();
        leases.apply(&interest(None, 5_000, false, 120_000), start);
        let seen = [observation('a', 1.0, "e:1")];
        send(&mut leases, OWNER, &seen, start);
        leases.slow(30_000);
        assert!(
            leases
                .due(OWNER, &seen, start + Duration::from_secs(5))
                .is_empty()
        );
        assert_eq!(
            leases
                .due(OWNER, &seen, start + Duration::from_secs(30))
                .len(),
            1
        );
        leases.reconnected();
        assert_eq!(
            leases
                .due(OWNER, &seen, start + Duration::from_secs(31))
                .len(),
            1,
            "a new link sends at once"
        );
        assert!(
            leases
                .due(OWNER, &seen, start + Duration::from_secs(36))
                .len()
                == 1
        );
    }

    #[test]
    fn a_lease_survives_a_reconnect_and_lapses_two_minutes_after_its_last_renewal() {
        let start = Instant::now();
        let mut leases = Leases::default();
        leases.apply(&interest(None, 60_000, true, 120_000), start);
        leases.reconnected();
        leases.expire(start + Duration::from_secs(119));
        assert_eq!(
            leases.owners(),
            vec![OWNER.to_owned()],
            "a link blip keeps it"
        );
        assert_eq!(
            leases.covering(OWNER, &digest('a')).map(|(_, t1)| t1),
            Some(true),
            "with its T1 terms"
        );
        leases.apply(
            &interest(None, 60_000, true, 120_000),
            start + Duration::from_secs(60),
        );
        leases.expire(start + Duration::from_secs(179));
        assert_eq!(leases.owners().len(), 1, "renewed at 60 s, good to 180 s");
        leases.expire(start + Duration::from_secs(180));
        assert!(
            leases.owners().is_empty(),
            "no renewal: gone after 2 minutes"
        );
    }

    #[test]
    fn leases_expire_or_are_withdrawn_and_other_streams_are_ignored() {
        let start = Instant::now();
        let mut leases = Leases::default();
        leases.apply(&interest(None, 5_000, false, 120_000), start);
        assert_eq!(leases.owners(), vec![OWNER.to_owned()]);
        leases.expire(start + Duration::from_secs(120));
        assert!(
            leases.owners().is_empty(),
            "a vanished hub leaves nothing streaming"
        );
        leases.apply(&interest(None, 5_000, false, 120_000), start);
        assert!(matches!(
            leases.apply(&interest(None, 5_000, false, 0), start),
            Applied::Withdrawn
        ));
        assert!(leases.owners().is_empty());
        let mut algos = interest(None, 5_000, false, 120_000);
        algos.target = InterestTarget::Stream(AccountKind::Algos);
        assert!(matches!(leases.apply(&algos, start), Applied::Ignored));
        assert!(leases.owners().is_empty());
    }

    #[test]
    fn the_lease_table_is_bounded() {
        let start = Instant::now();
        let mut leases = Leases::default();
        for n in 0..MAX_LEASES {
            let mut lease = interest(None, 5_000, false, 120_000);
            lease.owner = format!("u{n}");
            assert!(matches!(
                leases.apply(&lease, start),
                Applied::Added | Applied::Renewed
            ));
        }
        let mut lease = interest(None, 5_000, false, 120_000);
        lease.owner = "one-more".into();
        assert!(matches!(leases.apply(&lease, start), Applied::Ignored));
        lease.owner = "u0".into();
        assert!(
            matches!(
                leases.apply(&lease, start),
                Applied::Added | Applied::Renewed
            ),
            "renewal"
        );
    }

    #[test]
    fn a_gap_widens_in_place_and_stays_until_its_latest_revision_is_acked() {
        let account = AccountRef {
            digest: digest('a'),
            venue: "bybit".into(),
        };
        let mut gaps = Gaps::default();
        assert!(gaps.report(
            OWNER,
            account.clone(),
            "exchange-01:boot:1",
            3,
            5,
            "outboxEvicted"
        ));
        let first = gaps.unsent();
        assert_eq!(first.len(), 1);
        assert!(gaps.unsent().is_empty(), "sent once per link");
        gaps.report(
            OWNER,
            account.clone(),
            "exchange-01:boot:1",
            4,
            5,
            "outboxEvicted",
        );
        assert!(gaps.unsent().is_empty(), "inside the span: no new revision");
        gaps.report(
            OWNER,
            account.clone(),
            "exchange-01:boot:1",
            6,
            9,
            "outboxEvicted",
        );
        let widened = gaps.unsent();
        assert_eq!((widened[0].from_seq, widened[0].to_seq), (3, 9));
        assert_ne!(widened[0].id, first[0].id);
        gaps.ack(&[first[0].id.clone()]);
        assert_eq!(
            gaps.len(),
            1,
            "an older revision's ack keeps the widened gap"
        );
        gaps.reconnected();
        assert_eq!(gaps.unsent().len(), 1, "a new link resends it");
        gaps.ack(&[widened[0].id.clone()]);
        assert_eq!(gaps.len(), 0);
    }

    #[test]
    fn the_gap_ledger_is_bounded_and_never_evicts() {
        let mut gaps = Gaps::default();
        for n in 0..MAX_GAPS {
            let account = AccountRef {
                digest: digest('a'),
                venue: "bybit".into(),
            };
            assert!(gaps.report(
                OWNER,
                account,
                &format!("exchange-01:boot:{}", n + 1),
                1,
                1,
                "outboxEvicted"
            ));
        }
        let account = AccountRef {
            digest: digest('a'),
            venue: "bybit".into(),
        };
        assert!(!gaps.report(
            OWNER,
            account.clone(),
            "exchange-01:boot:99999",
            1,
            1,
            "outboxEvicted"
        ));
        assert!(gaps.report(OWNER, account, "exchange-01:boot:1", 1, 2, "outboxEvicted"));
        assert_eq!(gaps.len(), MAX_GAPS);
    }

    #[test]
    fn an_invalid_gap_never_enters_the_ledger() {
        let account = AccountRef {
            digest: digest('a'),
            venue: "bybit".into(),
        };
        let mut gaps = Gaps::default();
        for (epoch, from, to, reason) in [
            ("e:1", 1, 2, "outboxEvicted"),
            ("exchange-01:boot:1", 5, 2, "outboxEvicted"),
            ("exchange-01:boot:1", 0, 2, "outboxEvicted"),
            ("exchange-01:boot:1", 1, 2, "the outbox was full"),
        ] {
            assert!(!gaps.report(OWNER, account.clone(), epoch, from, to, reason));
        }
        assert_eq!(gaps.len(), 0);
        assert!(gaps.report(
            OWNER,
            account.clone(),
            "exchange-01:boot:1",
            1,
            2,
            "outboxEvicted"
        ));
        assert!(
            !gaps.report(OWNER, account, "exchange-01:boot:1", 4, 9, "free text"),
            "a widening must be valid too"
        );
        assert_eq!(gaps.unsent()[0].to_seq, 2);
    }

    #[test]
    fn the_next_send_is_due_at_its_cadence_not_the_next_poll() {
        let start = Instant::now();
        let mut leases = Leases::default();
        assert!(leases.next_due(Some(start)).is_none());
        leases.apply(&interest(None, 1_500, false, 120_000), start);
        send(&mut leases, OWNER, &[observation('a', 1.0, "e:1")], start);
        assert_eq!(
            leases.next_due(Some(start)),
            Some(start + Duration::from_millis(1_500))
        );
        leases.slow(4_000);
        let later = start + Duration::from_millis(1_500);
        assert!(
            leases
                .due(OWNER, &[observation('a', 1.0, "e:1")], later)
                .is_empty()
        );
        assert_eq!(
            leases.next_due(Some(start)),
            Some(start + Duration::from_millis(4_000)),
            "under slow the next send waits for the floor, never a past deadline"
        );
    }

    #[test]
    fn only_a_written_frame_is_recorded() {
        let start = Instant::now();
        let mut leases = Leases::default();
        leases.apply(&interest(None, 60_000, true, 120_000), start);
        let seen = [observation('a', 1.0, "e:1")];
        assert_eq!(leases.due(OWNER, &seen, start), vec![(0, true)]);
        assert_eq!(
            leases.due(OWNER, &seen, start),
            vec![(0, true)],
            "a skipped write leaves it due"
        );
        let watch = leases.watch(OWNER, &seen[0].account.digest);
        leases.record(OWNER, &seen[0], false, start, &watch);
        assert_eq!(
            leases.due(OWNER, &seen, start),
            vec![(0, true)],
            "sent without T1 while T1 is asked: due again at once"
        );
    }

    #[test]
    fn a_read_timeout_keeps_the_send_record_so_slow_holds() {
        let start = Instant::now();
        let mut leases = Leases::default();
        leases.apply(&interest(None, 1_000, false, 120_000), start);
        leases.slow(30_000);
        send(&mut leases, OWNER, &[observation('a', 1.0, "e:1")], start);
        assert!(
            send(&mut leases, OWNER, &[], start + Duration::from_secs(2)).is_empty(),
            "the read timed out"
        );
        assert!(
            send(
                &mut leases,
                OWNER,
                &[observation('a', 2.0, "e:1")],
                start + Duration::from_secs(3)
            )
            .is_empty(),
            "even a change waits for the floor"
        );
        assert_eq!(
            send(
                &mut leases,
                OWNER,
                &[observation('a', 2.0, "e:1")],
                start + Duration::from_secs(30)
            )
            .len(),
            1
        );
    }

    #[test]
    fn the_next_wake_follows_the_current_terms() {
        let start = Instant::now();
        let mut leases = Leases::default();
        leases.apply(&interest(None, 1_500, false, 120_000), start);
        send(&mut leases, OWNER, &[observation('a', 1.0, "e:1")], start);
        leases.apply(&interest(None, 60_000, false, 120_000), start);
        assert_eq!(
            leases.next_due(Some(start)),
            Some(start + Duration::from_secs(60)),
            "a renewal at a slower cadence moves the wake, no busy poll"
        );
        leases.slow(90_000);
        assert_eq!(
            leases.next_due(Some(start)),
            Some(start + Duration::from_secs(90))
        );
        leases.slow(0);
        assert_eq!(
            leases.next_due(Some(start)),
            Some(start + Duration::from_secs(60))
        );
    }

    #[test]
    fn losing_its_last_lease_clears_an_accounts_history() {
        let start = Instant::now();
        let mut leases = Leases::default();
        leases.apply(&interest(Some(digest('a')), 60_000, false, 120_000), start);
        leases.apply(&interest(Some(digest('b')), 60_000, false, 120_000), start);
        let seen = [observation('a', 1.0, "e:1"), observation('b', 1.0, "e:1")];
        send(&mut leases, OWNER, &seen, start);
        leases.apply(&interest(Some(digest('a')), 60_000, false, 0), start);
        leases.apply(&interest(Some(digest('a')), 60_000, false, 120_000), start);
        assert_eq!(
            send(&mut leases, OWNER, &seen, start + Duration::from_secs(1)),
            vec![(0, false)],
            "a re-added watch sends at once; B, still watched, waits"
        );
    }

    #[test]
    fn a_read_names_only_the_watched_accounts() {
        let start = Instant::now();
        let mut leases = Leases::default();
        leases.apply(&interest(Some(digest('a')), 60_000, false, 120_000), start);
        assert_eq!(leases.selection(OWNER), Some(vec![digest('a')]));
        leases.apply(&interest(None, 60_000, false, 120_000), start);
        assert_eq!(leases.selection(OWNER), None, "a wildcard reads them all");
    }

    #[test]
    fn a_gap_id_is_never_reused_after_an_ack() {
        let account = AccountRef {
            digest: digest('a'),
            venue: "bybit".into(),
        };
        let mut gaps = Gaps::default();
        gaps.report(
            OWNER,
            account.clone(),
            "exchange-01:boot:1",
            4,
            6,
            "outboxEvicted",
        );
        let first = gaps.unsent().remove(0);
        gaps.ack(std::slice::from_ref(&first.id));
        gaps.report(OWNER, account, "exchange-01:boot:1", 4, 7, "outboxEvicted");
        let second = gaps.unsent().remove(0);
        assert_ne!(second.id, first.id);
        gaps.ack(&[first.id]);
        assert_eq!(
            gaps.len(),
            1,
            "a repeated old ack cannot retire the new gap"
        );
    }

    #[test]
    fn a_lease_runs_from_when_its_frame_was_received() {
        let received = Instant::now();
        let mut leases = Leases::default();
        leases.apply(&interest(None, 60_000, false, 1_000), received);
        leases.expire(received + Duration::from_millis(1_000));
        assert!(
            leases.owners().is_empty(),
            "applied late, it still lapses on time"
        );
    }

    #[test]
    fn a_deadline_the_last_poll_already_weighed_never_spins() {
        let start = Instant::now();
        let mut leases = Leases::default();
        leases.apply(&interest(None, 1_000, false, 120_000), start);
        send(&mut leases, OWNER, &[observation('a', 1.0, "e:1")], start);
        let polled = start + Duration::from_secs(2);
        assert!(
            send(&mut leases, OWNER, &[], polled).is_empty(),
            "the resident left: its read is missing"
        );
        assert_eq!(
            leases.next_due(Some(polled)),
            None,
            "its past deadline waits for the change poll"
        );
    }

    #[test]
    fn only_the_accounts_own_watch_change_drops_its_history() {
        let start = Instant::now();
        let mut leases = Leases::default();
        leases.apply(&interest(Some(digest('a')), 60_000, false, 120_000), start);
        leases.apply(&interest(Some(digest('b')), 60_000, false, 120_000), start);
        let a = [observation('a', 1.0, "e:1")];
        let decided = leases.watch(OWNER, &digest('a'));
        // Unrelated churn and backpressure while A's frame is in flight.
        leases.apply(&interest(Some(digest('b')), 60_000, false, 0), start);
        leases.apply(&interest(Some(digest('c')), 60_000, false, 120_000), start);
        leases.slow(5_000);
        leases.apply(&interest(Some(digest('a')), 60_000, false, 120_000), start);
        leases.record(OWNER, &a[0], false, start, &decided);
        assert!(
            leases.due(OWNER, &a, start).is_empty(),
            "A's renewed watch keeps the history of its written frame"
        );
        let decided = leases.watch(OWNER, &digest('a'));
        leases.apply(&interest(Some(digest('a')), 60_000, false, 0), start);
        leases.apply(&interest(Some(digest('a')), 60_000, false, 120_000), start);
        leases.record(OWNER, &a[0], false, start, &decided);
        assert_eq!(
            leases.due(OWNER, &a, start),
            vec![(0, false)],
            "withdrawn and re-added in flight: the new watch gets its first frame at once"
        );
    }

    #[test]
    fn renewing_a_lease_that_already_lapsed_is_a_new_watch() {
        let start = Instant::now();
        let mut leases = Leases::default();
        leases.apply(&interest(None, 60_000, false, 120_000), start);
        let seen = [observation('a', 1.0, "e:1")];
        send(&mut leases, OWNER, &seen, start);
        let late = start + Duration::from_secs(121);
        // No expiry pass ran between the lapse and the renewal.
        leases.apply(&interest(None, 60_000, false, 120_000), late);
        assert_eq!(
            leases.due(OWNER, &seen, late),
            vec![(0, false)],
            "the renewed key is a new watch: its first frame goes at once"
        );
    }

    #[test]
    fn history_belongs_to_the_watch_it_was_written_under() {
        let start = Instant::now();
        let mut leases = Leases::default();
        // A long-lived wildcard and a short exact lease on A, both slow.
        leases.apply(&interest(None, 60_000, false, 120_000), start);
        leases.apply(&interest(Some(digest('a')), 60_000, false, 1_000), start);
        let seen = [observation('a', 1.0, "e:1")];
        send(&mut leases, OWNER, &seen, start);
        // The exact lease lapses while the wildcard keeps A covered; renewing
        // it starts a new watch, and the old frame is no history for it.
        let later = start + Duration::from_secs(2);
        leases.expire(later);
        leases.apply(&interest(Some(digest('a')), 60_000, false, 120_000), later);
        assert_eq!(
            leases.due(OWNER, &seen, later),
            vec![(0, false)],
            "the old cadence no longer suppresses the new watch's first frame"
        );
        assert_eq!(
            leases.next_due(Some(start)),
            None,
            "and no stale deadline is armed for it"
        );
    }

    #[test]
    fn when_overlapping_watches_shrink_their_pacing_holds() {
        let start = Instant::now();
        let mut leases = Leases::default();
        leases.apply(&interest(None, 60_000, false, 120_000), start);
        leases.apply(&interest(Some(digest('a')), 1_000, false, 2_000), start);
        let seen = [observation('a', 1.0, "e:1")];
        assert_eq!(send(&mut leases, OWNER, &seen, start).len(), 1);
        let fast = start + Duration::from_secs(1);
        assert_eq!(
            send(&mut leases, OWNER, &seen, fast).len(),
            1,
            "1 s while both cover A"
        );
        let shrunk = start + Duration::from_secs(3);
        leases.expire(shrunk);
        for later in [3, 10, 30, 60] {
            assert!(
                send(
                    &mut leases,
                    OWNER,
                    &seen,
                    start + Duration::from_secs(later)
                )
                .is_empty(),
                "coverage only shrank: the last frame still paces, now at 60 s ({later} s)"
            );
        }
        assert_eq!(leases.next_due(None), Some(fast + Duration::from_secs(60)));
        assert_eq!(
            send(&mut leases, OWNER, &seen, fast + Duration::from_secs(60)).len(),
            1
        );
    }

    #[test]
    fn an_elapsed_deadline_counts_again_after_a_terms_change() {
        let start = Instant::now();
        let mut leases = Leases::default();
        leases.apply(&interest(None, 1_000, false, 120_000), start);
        leases.slow(300_000);
        send(&mut leases, OWNER, &[observation('a', 1.0, "e:1")], start);
        leases.slow(0);
        let polled = start + Duration::from_secs(5);
        assert_eq!(
            leases.next_due(Some(polled)),
            None,
            "weighed: left to the change poll"
        );
        assert_eq!(
            leases.next_due(None),
            Some(start + Duration::from_secs(1)),
            "after the change it counts at once"
        );
    }

    #[test]
    fn coverage_runs_until_the_latest_covering_lease_with_t1_where_asked() {
        let start = Instant::now();
        let mut leases = Leases::default();
        leases.apply(&interest(None, 60_000, false, 120_000), start);
        leases.apply(&interest(Some(digest('a')), 60_000, true, 30_000), start);
        assert_eq!(
            leases.covered_until(OWNER, &digest('a'), false),
            Some(start + Duration::from_secs(120))
        );
        assert_eq!(
            leases.covered_until(OWNER, &digest('a'), true),
            Some(start + Duration::from_secs(30)),
            "amounts only as long as a T1 lease"
        );
        assert_eq!(leases.covered_until(OWNER, &digest('b'), true), None);
    }

    #[test]
    fn a_frame_decided_under_no_lease_keeps_no_history() {
        let mut leases = Leases::default();
        let seen = observation('a', 1.0, "e:1");
        leases.record(OWNER, &seen, false, Instant::now(), &Watch::new());
        assert!(leases.sent.is_empty());
    }
}
