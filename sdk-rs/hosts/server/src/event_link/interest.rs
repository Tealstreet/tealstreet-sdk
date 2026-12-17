//! The box's side of interest (§8) and its unacked gaps (§7). Pure state, so
//! the link task and its tests drive it with their own clock.
use super::Observation;
use super::positions::Shape;
use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};
use tealstreet_events::v1::{AccountKind, AccountRef, BoxFrame, Interest, InterestTarget, LinkGap};

/// Distinct (owner, account, stream) leases one link keeps; more are refused.
pub(crate) const MAX_LEASES: usize = 16_384;
/// Epochs with an unacked gap; more are refused, never evicted.
pub(crate) const MAX_GAPS: usize = 4_096;

type LeaseKey = (String, Option<String>);

struct Terms {
    cadence: Duration,
    t1: bool,
    expires: Instant,
}

struct Sent {
    at: Instant,
    cadence: Duration,
    shape: Shape,
    epoch: String,
    t1: bool,
}

/// The leases the hub holds on this box, keyed by owner and account. Phase 1
/// serves `positions` only; other targets are ignored.
#[derive(Default)]
pub(crate) struct Leases {
    terms: HashMap<LeaseKey, Terms>,
    /// The last frame sent per (owner, account digest), for cadence and change.
    sent: HashMap<(String, String), Sent>,
    /// `slow`: no stream goes faster than this on the current link.
    floor: Duration,
}

pub(crate) enum Applied {
    Leased,
    Withdrawn,
    /// A stream this build does not serve yet, or the lease table is full.
    Ignored,
}

impl Leases {
    pub fn apply(&mut self, interest: &Interest, now: Instant) -> Applied {
        if interest.target != InterestTarget::Stream(AccountKind::Positions) {
            return Applied::Ignored;
        }
        let key = (interest.owner.clone(), interest.account.clone());
        if interest.lease_ms == 0 {
            self.terms.remove(&key);
            self.forget_unwatched();
            return Applied::Withdrawn;
        }
        if !self.terms.contains_key(&key) && self.terms.len() >= MAX_LEASES {
            return Applied::Ignored;
        }
        self.terms.insert(
            key,
            Terms {
                cadence: Duration::from_millis(interest.cadence_ms),
                t1: interest.t1,
                expires: now + Duration::from_millis(interest.lease_ms),
            },
        );
        Applied::Leased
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

    /// When the earliest sent account's cadence next falls due, so a send is
    /// not held to the next change-poll tick.
    pub fn next_due(&self) -> Option<Instant> {
        self.sent
            .values()
            .map(|sent| sent.at + sent.cadence.max(self.floor))
            .min()
    }

    /// Whether a live lease still covers this account, and with T1 or not.
    pub fn eligible(&self, owner: &str, digest: &str) -> Option<bool> {
        self.terms
            .iter()
            .filter(|((o, account), _)| {
                o == owner && account.as_deref().is_none_or(|a| a == digest)
            })
            .map(|(_, terms)| terms.t1)
            .reduce(|a, b| a || b)
    }

    /// Owners with a live lease, each once.
    pub fn owners(&self) -> Vec<String> {
        let owners: HashSet<&String> = self.terms.keys().map(|(owner, _)| owner).collect();
        owners.into_iter().cloned().collect()
    }

    /// Which of `owner`'s observations to send now, and with T1 or not: at the
    /// fastest cadence any matching lease asks (never under `slow`), and at
    /// once on a new epoch, a change of side, size or `loaded`, or T1 turning on.
    pub fn due(
        &mut self,
        owner: &str,
        observations: &[Observation],
        now: Instant,
    ) -> Vec<(usize, bool)> {
        let mut due = Vec::new();
        for (index, observation) in observations.iter().enumerate() {
            let digest = &observation.account.digest;
            let matching = self.terms.iter().filter(|((o, account), _)| {
                o == owner && account.as_ref().is_none_or(|a| a == digest)
            });
            let (mut cadence, mut t1, mut any) = (Duration::MAX, false, false);
            for (_, terms) in matching {
                cadence = cadence.min(terms.cadence);
                t1 |= terms.t1;
                any = true;
            }
            if !any {
                self.sent.remove(&(owner.to_owned(), digest.clone()));
                continue;
            }
            let cadence = cadence.max(self.floor);
            let shape = observation.positions.shape.clone();
            let key = (owner.to_owned(), digest.clone());
            let send = self.sent.get(&key).is_none_or(|sent| {
                now.saturating_duration_since(sent.at) >= cadence
                    || sent.shape != shape
                    || sent.epoch != observation.epoch
                    || t1 && !sent.t1
            });
            if send {
                self.sent.insert(
                    key,
                    Sent {
                        at: now,
                        cadence,
                        shape,
                        epoch: observation.epoch.clone(),
                        t1,
                    },
                );
                due.push((index, t1));
            }
        }
        let held: HashSet<&String> = observations.iter().map(|o| &o.account.digest).collect();
        self.sent
            .retain(|(o, digest), _| o != owner || held.contains(digest));
        due
    }

    fn forget_unwatched(&mut self) {
        let owners: HashSet<&String> = self.terms.keys().map(|(owner, _)| owner).collect();
        self.sent.retain(|(owner, _), _| owners.contains(owner));
    }
}

struct Pending {
    gap: LinkGap,
    revision: u64,
    sent: bool,
}

/// One gap per epoch, widened in place and resent until acked (§7).
#[derive(Default)]
pub(crate) struct Gaps {
    by_epoch: HashMap<(String, String, String), Pending>,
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
                pending.revision += 1;
                let reason = pending.gap.reason.clone();
                pending.gap =
                    LinkGap::new(owner, account, epoch, low, high, &reason, pending.revision);
                pending.sent = false;
            }
            return true;
        }
        let gap = LinkGap::new(owner, account, epoch, from, to, reason, 0);
        if self.by_epoch.len() >= MAX_GAPS || !valid(&gap) {
            return false;
        }
        self.by_epoch.insert(
            key,
            Pending {
                gap,
                revision: 0,
                sent: false,
            },
        );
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
            leases.due(OWNER, &seen, start),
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
        assert!(leases.due("other", &seen, start).is_empty());
    }

    #[test]
    fn a_change_of_size_epoch_or_t1_sends_at_once() {
        let start = Instant::now();
        let mut leases = Leases::default();
        leases.apply(&interest(None, 60_000, false, 120_000), start);
        leases.due(OWNER, &[observation('a', 1.0, "e:1")], start);
        let soon = start + Duration::from_secs(1);
        assert_eq!(
            leases.due(OWNER, &[observation('a', 2.0, "e:1")], soon),
            vec![(0, false)]
        );
        assert_eq!(
            leases.due(OWNER, &[observation('a', 2.0, "e:2")], soon),
            vec![(0, false)]
        );
        leases.apply(&interest(None, 60_000, true, 120_000), soon);
        assert_eq!(
            leases.due(OWNER, &[observation('a', 2.0, "e:2")], soon),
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
        assert_eq!(leases.due(OWNER, &seen, start), vec![(0, true), (1, false)]);
        assert_eq!(
            leases.due(OWNER, &seen, start + Duration::from_secs(5)),
            vec![(0, true)]
        );
    }

    #[test]
    fn slow_widens_cadence_until_the_next_link() {
        let start = Instant::now();
        let mut leases = Leases::default();
        leases.apply(&interest(None, 5_000, false, 120_000), start);
        let seen = [observation('a', 1.0, "e:1")];
        leases.due(OWNER, &seen, start);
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
            leases.eligible(OWNER, &digest('a')),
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
            assert!(matches!(leases.apply(&lease, start), Applied::Leased));
        }
        let mut lease = interest(None, 5_000, false, 120_000);
        lease.owner = "one-more".into();
        assert!(matches!(leases.apply(&lease, start), Applied::Ignored));
        lease.owner = "u0".into();
        assert!(
            matches!(leases.apply(&lease, start), Applied::Leased),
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
        assert!(leases.next_due().is_none());
        leases.apply(&interest(None, 1_500, false, 120_000), start);
        leases.due(OWNER, &[observation('a', 1.0, "e:1")], start);
        assert_eq!(
            leases.next_due(),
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
            leases.next_due(),
            Some(start + Duration::from_millis(4_000)),
            "under slow the next send waits for the floor, never a past deadline"
        );
    }
}
