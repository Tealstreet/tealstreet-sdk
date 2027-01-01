//! Which accounts' stops this box's residents place now, told to the hub as
//! `writers` frames (TEAL-1248). A page on another device that never attaches
//! to this box reads it there and leaves those stops to the server.
//!
//! Nothing here decides who writes on this box: a link that is down says
//! nothing, the hub's copy lapses, and that page places stops of its own.
//!
//! A resident that cannot place some of its stops leaves those out and `asks`:
//! the hub answers with what the page holding the account's lease places.
use super::Outbox;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tealstreet_events::v1::{
    BoxFrame, MAX_WRITERS, StopCover, StopPage, StopWriter, WRITERS_REPEAT_MS,
};
use tokio::time::Instant;

/// The owner and the account's lease key.
type Key = (String, String);

struct Said {
    /// The resident that said it: a predecessor's end does not end its successor's.
    by: u64,
    covers: Vec<StopCover>,
    /// It cannot place the others now, and asks what a page places.
    asks: bool,
    /// The hub's last answer, and when it came.
    heard: Option<(StopPage, Instant)>,
}

/// What the hub last said of the page holding an account's lease.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Page {
    /// Nothing lately: the link is down, or the hub does not answer.
    Unheard,
    /// No page says it places the stops asked about.
    Free,
    /// One does, for this long unless it renews its lease.
    Places(Duration),
}

/// How long an answer that no page places stops is believed.
const FREE_FOR: Duration = Duration::from_millis(WRITERS_REPEAT_MS * 2);

#[derive(Default)]
struct State {
    said: BTreeMap<Key, Said>,
    /// Changed since the last frame, ends included.
    news: BTreeSet<Key>,
    /// When every account was last sent on this link.
    repeated_at: Option<Instant>,
}

#[derive(Default)]
pub(super) struct Writers(Mutex<State>);

impl Writers {
    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// `None` ends what `by` said.
    fn say(&self, by: u64, key: Key, says: Option<(Vec<StopCover>, bool)>) {
        let mut state = self.state();
        if let Some((covers, asks)) = says {
            let before = state.said.remove(&key);
            // an answer still stands while it goes on asking, whatever else it covers meanwhile
            let heard = before
                .filter(|said| asks && said.asks && said.by == by)
                .and_then(|said| said.heard);
            let said = Said {
                by,
                covers,
                asks,
                heard,
            };
            state.said.insert(key.clone(), said);
        } else if state.said.get(&key).is_some_and(|said| said.by == by) {
            state.said.remove(&key);
        } else {
            return;
        }
        state.news.insert(key);
    }

    pub(super) fn hear(&self, pages: Vec<StopPage>, now: Instant) {
        let mut state = self.state();
        for page in pages {
            let key = (page.owner.clone(), page.lease.clone());
            if let Some(said) = state.said.get_mut(&key).filter(|s| s.asks) {
                said.heard = Some((page, now));
            }
        }
    }

    fn page(&self, by: u64, key: &Key, kind: StopCover, now: Instant) -> Page {
        let state = self.state();
        let said = state.said.get(key).filter(|said| said.by == by);
        let Some((page, at)) = said.and_then(|said| said.heard.as_ref()) else {
            return Page::Unheard;
        };
        let age = now.duration_since(*at);
        let left = Duration::from_millis(page.expires_in_ms).saturating_sub(age);
        if page.covers.contains(&kind) {
            if left.is_zero() {
                Page::Unheard
            } else {
                Page::Places(left)
            }
        } else if age < FREE_FOR {
            Page::Free
        } else {
            Page::Unheard
        }
    }

    #[cfg(test)]
    pub(super) fn asked(&self) -> Vec<String> {
        let state = self.state();
        let asked = state.said.iter().filter(|(_, said)| said.asks);
        asked.map(|((_, lease), _)| lease.clone()).collect()
    }

    #[cfg(test)]
    pub(super) fn said(&self) -> Vec<(String, Vec<StopCover>)> {
        let state = self.state();
        let said = state.said.iter();
        said.filter(|(_, said)| !said.covers.is_empty())
            .map(|((_, lease), said)| (lease.clone(), said.covers.clone()))
            .collect()
    }

    pub(super) fn reconnected(&self) {
        self.state().repeated_at = None;
    }

    /// What changed, or everything once a repeat is due.
    pub(super) fn due(&self, now: Instant) -> Vec<BoxFrame> {
        // the link looks every second, so a little early keeps the repeat at two looks
        const REPEAT: Duration = Duration::from_millis(WRITERS_REPEAT_MS * 3 / 4);
        let mut state = self.state();
        let mut keys = std::mem::take(&mut state.news);
        if state
            .repeated_at
            .is_none_or(|at| now.duration_since(at) >= REPEAT)
        {
            keys.extend(state.said.keys().cloned());
            state.repeated_at = Some(now);
        }
        let writers: Vec<StopWriter> = keys
            .into_iter()
            .map(|key| {
                let said = state.said.get(&key);
                StopWriter {
                    covers: said.map(|said| said.covers.clone()).unwrap_or_default(),
                    asks: said.is_some_and(|said| said.asks),
                    owner: key.0,
                    lease: key.1,
                }
            })
            .collect();
        writers
            .chunks(MAX_WRITERS)
            .map(|writers| BoxFrame::Writers {
                writers: writers.to_vec(),
            })
            .collect()
    }
}

#[derive(Clone, PartialEq, Eq)]
struct Saying {
    leases: Vec<String>,
    covers: Vec<StopCover>,
    asks: bool,
}

/// One resident's own word on the stops it places. Dropping it ends what it said.
pub(crate) struct CoverTeller {
    outbox: Arc<Outbox>,
    owner: String,
    /// The key every page works out for the account, beside the one a client named: that one hashes its own
    /// saved account, which another device may have saved a little differently (TEAL-1563).
    own: Option<String>,
    by: u64,
    said: Option<Saying>,
    /// What it asks about: a page that places these is left to it.
    asked: StopCover,
}

impl CoverTeller {
    pub(crate) fn new(outbox: Arc<Outbox>, owner: &str) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        Self {
            outbox,
            owner: owner.to_owned(),
            own: None,
            by: NEXT.fetch_add(1, Ordering::Relaxed),
            said: None,
            asked: StopCover::AutoStop,
        }
    }

    /// Says everything under `own` too.
    pub(crate) fn also_under(mut self, own: Option<String>) -> Self {
        self.own = own;
        self
    }

    /// Says which stops the resident places for the account its pages know as `lease`. True when
    /// it names one it did not until now: a page that could not see the resident may have been writing.
    pub(crate) fn says(&mut self, lease: Option<&str>, covers: &[StopCover]) -> bool {
        let lease = lease.filter(|_| !covers.is_empty());
        self.tell(lease, covers, false)
    }

    /// Says the resident cannot place `kind` now but still places `covers`, and asks whether a page
    /// places `kind`.
    pub(crate) fn asks(&mut self, lease: Option<&str>, kind: StopCover, covers: &[StopCover]) {
        self.asked = kind;
        self.tell(lease, covers, true);
    }

    /// Whether it says it places its stops, with none left out.
    pub(crate) fn covers_all(&self) -> bool {
        self.said.as_ref().is_some_and(|said| !said.asks)
    }

    /// What the hub answered since it asks.
    pub(crate) fn page(&self) -> Page {
        self.page_for(self.asked)
    }

    /// The same about `kind` alone.
    pub(crate) fn page_for(&self, kind: StopCover) -> Page {
        let Some(said) = &self.said else {
            return Page::Unheard;
        };
        let now = Instant::now();
        let pages = said.leases.iter().map(|lease| {
            let key = (self.owner.clone(), lease.clone());
            self.outbox.writers.page(self.by, &key, kind, now)
        });
        pages
            .reduce(|one, other| match (one, other) {
                (Page::Places(a), Page::Places(b)) => Page::Places(a.max(b)),
                (Page::Places(left), _) | (_, Page::Places(left)) => Page::Places(left),
                (Page::Free, Page::Free) => Page::Free,
                _ => Page::Unheard,
            })
            .unwrap_or(Page::Unheard)
    }

    fn tell(&mut self, lease: Option<&str>, covers: &[StopCover], asks: bool) -> bool {
        let says = lease.map(|lease| {
            let own = self.own.iter().filter(|own| own.as_str() != lease).cloned();
            Saying {
                leases: std::iter::once(lease.to_owned()).chain(own).collect(),
                covers: covers.to_vec(),
                asks,
            }
        });
        if says == self.said {
            return false;
        }
        let named = |said: &Option<Saying>| {
            said.as_ref()
                .map(|said| said.covers.clone())
                .unwrap_or_default()
        };
        let before = named(&self.said);
        let was = std::mem::replace(&mut self.said, says.clone());
        let key = |lease: String| (self.owner.clone(), lease);
        let kept = |lease: &String| says.as_ref().is_some_and(|now| now.leases.contains(lease));
        for lease in was.into_iter().flat_map(|was| was.leases) {
            if !kept(&lease) {
                self.outbox.writers.say(self.by, key(lease), None);
            }
        }
        if let Some(says) = says {
            for lease in says.leases {
                let covers = Some((says.covers.clone(), says.asks));
                self.outbox.writers.say(self.by, key(lease), covers);
            }
        }
        self.outbox.wake.notify_one();
        named(&self.said).iter().any(|kind| !before.contains(kind))
    }
}

impl Drop for CoverTeller {
    fn drop(&mut self) {
        self.says(None, &[]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use StopCover::{AutoStop, FilledPart};

    const OWNER: &str = "auth0|someone";

    /// The accounts a poll at `now` names, with what each covers.
    fn told(outbox: &Outbox, now: Instant) -> Vec<(String, Vec<StopCover>)> {
        outbox
            .writers_due(now)
            .into_iter()
            .flat_map(|frame| {
                frame.validate().expect("a frame the hub accepts");
                let BoxFrame::Writers { writers } = frame else {
                    panic!("only writers frames");
                };
                writers
            })
            .map(|writer| {
                assert_eq!(writer.owner, OWNER);
                (writer.lease, writer.covers)
            })
            .collect()
    }

    fn named(lease: &str, covers: &[StopCover]) -> (String, Vec<StopCover>) {
        (lease.to_owned(), covers.to_vec())
    }

    #[test]
    fn what_changed_goes_at_once_and_everything_is_repeated() {
        let outbox = Outbox::new("box-1");
        let t0 = Instant::now();
        assert!(told(&outbox, t0).is_empty());
        let mut one = CoverTeller::new(outbox.clone(), OWNER);
        let mut two = CoverTeller::new(outbox.clone(), OWNER);
        assert!(one.says(Some("one"), &[AutoStop]), "it starts");
        assert!(!one.says(Some("one"), &[AutoStop]), "and says it once");
        assert_eq!(told(&outbox, t0), [named("one", &[AutoStop])]);
        assert!(two.says(Some("two"), &[AutoStop]));
        assert_eq!(told(&outbox, t0), [named("two", &[AutoStop])]);
        assert!(told(&outbox, t0).is_empty());
        let later = t0 + Duration::from_millis(WRITERS_REPEAT_MS);
        let both = [named("one", &[AutoStop]), named("two", &[AutoStop])];
        assert_eq!(told(&outbox, later), both);
        // a new link hears everything
        outbox.reconnected();
        assert_eq!(told(&outbox, later), both);
        assert!(
            one.says(Some("one"), &[AutoStop, FilledPart]),
            "a page may have been writing the added kind"
        );
        assert_eq!(
            told(&outbox, later),
            [named("one", &[AutoStop, FilledPart])]
        );
    }

    #[test]
    fn an_end_is_told_once_and_a_dropped_resident_ends_its_own() {
        let outbox = Outbox::new("box-1");
        let t0 = Instant::now();
        let mut old = CoverTeller::new(outbox.clone(), OWNER);
        old.says(Some("one"), &[AutoStop]);
        told(&outbox, t0);
        old.says(Some("one"), &[]);
        assert_eq!(told(&outbox, t0), [named("one", &[])]);
        let later = t0 + Duration::from_millis(WRITERS_REPEAT_MS);
        assert!(told(&outbox, later).is_empty());

        // a rebuilt account's resident says it before the old one goes
        assert!(old.says(Some("one"), &[AutoStop]));
        let mut new = CoverTeller::new(outbox.clone(), OWNER);
        assert!(new.says(Some("one"), &[AutoStop]));
        drop(old);
        assert_eq!(told(&outbox, later), [named("one", &[AutoStop])]);
        drop(new);
        assert_eq!(told(&outbox, later), [named("one", &[])]);
    }

    #[test]
    fn one_that_asks_hears_what_the_page_places_until_it_covers_again() {
        let outbox = Outbox::new("box-1");
        let mut teller = CoverTeller::new(outbox.clone(), OWNER);
        let page = |covers: &[StopCover], expires_in_ms| {
            let page = StopPage {
                owner: OWNER.to_owned(),
                lease: "one".to_owned(),
                covers: covers.to_vec(),
                expires_in_ms,
            };
            outbox.hear_pages(vec![page], Instant::now());
        };
        teller.says(Some("one"), &[AutoStop]);
        page(&[AutoStop], 8_000);
        assert_eq!(teller.page(), Page::Unheard, "it did not ask");
        teller.asks(Some("one"), AutoStop, &[]);
        assert!(!teller.covers_all());
        let frames = outbox.writers_due(Instant::now());
        let [BoxFrame::Writers { writers }] = frames.as_slice() else {
            panic!("one frame");
        };
        assert!(writers[0].asks && writers[0].covers.is_empty());
        assert_eq!(teller.page(), Page::Unheard);
        page(&[], 0);
        assert_eq!(teller.page(), Page::Free);
        page(&[FilledPart], 8_000);
        assert_eq!(teller.page(), Page::Free, "not the stops asked about");
        page(&[AutoStop], 8_000);
        assert!(matches!(teller.page(), Page::Places(left) if left <= Duration::from_secs(8)));
        page(&[AutoStop], 0);
        assert_eq!(teller.page(), Page::Unheard, "its hold ran out");
        page(&[AutoStop], 8_000);
        assert!(teller.says(Some("one"), &[AutoStop]), "it starts again");
        teller.asks(Some("one"), AutoStop, &[]);
        assert_eq!(teller.page(), Page::Unheard, "an old answer is not kept");
        teller.says(None, &[]);
        assert_eq!(told(&outbox, Instant::now()), [named("one", &[])]);
        assert!(outbox.asked_pages().is_empty());
    }

    /// With Auto SL off a resident places filled parts' stops alone, and so may a page.
    #[test]
    fn one_that_places_filled_parts_alone_asks_about_those() {
        let outbox = Outbox::new("box-1");
        let mut teller = CoverTeller::new(outbox.clone(), OWNER);
        assert!(teller.says(Some("one"), &[FilledPart]));
        teller.asks(Some("one"), FilledPart, &[]);
        let page = StopPage {
            owner: OWNER.to_owned(),
            lease: "one".to_owned(),
            covers: vec![FilledPart],
            expires_in_ms: 8_000,
        };
        outbox.hear_pages(vec![page], Instant::now());
        assert!(matches!(teller.page(), Page::Places(_)));
        assert!(teller.says(Some("one"), &[AutoStop, FilledPart]));
        teller.asks(Some("one"), AutoStop, &[]);
        assert_eq!(teller.page(), Page::Unheard, "an old answer is not kept");
    }

    /// TEAL-1563: one that cannot place Auto SL's stops may still place the filled parts'.
    #[test]
    fn one_kind_is_covered_while_it_asks_about_the_other() {
        let outbox = Outbox::new("box-1");
        let mut teller = CoverTeller::new(outbox.clone(), OWNER);
        teller.says(Some("one"), &[AutoStop, FilledPart]);
        teller.asks(Some("one"), AutoStop, &[FilledPart]);
        assert!(!teller.covers_all());
        let frames = outbox.writers_due(Instant::now());
        let [frame @ BoxFrame::Writers { writers }] = frames.as_slice() else {
            panic!("one frame");
        };
        frame.validate().expect("a frame the hub accepts");
        assert!(writers[0].asks && writers[0].covers == [FilledPart]);
        let page = StopPage {
            owner: OWNER.to_owned(),
            lease: "one".to_owned(),
            covers: vec![AutoStop],
            expires_in_ms: 8_000,
        };
        outbox.hear_pages(vec![page], Instant::now());
        assert!(matches!(teller.page(), Page::Places(_)));
        assert_eq!(teller.page_for(FilledPart), Page::Free);
        teller.asks(Some("one"), AutoStop, &[]);
        assert!(matches!(teller.page(), Page::Places(_)), "it still asks");
    }

    #[test]
    fn without_a_key_nothing_is_said_and_a_changed_key_moves() {
        let outbox = Outbox::new("box-1");
        let t0 = Instant::now();
        let mut teller = CoverTeller::new(outbox.clone(), OWNER);
        assert!(!teller.says(None, &[AutoStop]));
        assert!(told(&outbox, t0).is_empty());
        teller.says(Some("one"), &[AutoStop]);
        told(&outbox, t0);
        assert!(!teller.says(Some("two"), &[AutoStop]));
        assert_eq!(
            told(&outbox, t0),
            [named("one", &[]), named("two", &[AutoStop])]
        );
    }

    /// TEAL-1563: a page on another device may know the account by the key it works out alone.
    #[test]
    fn everything_is_said_and_asked_under_the_accounts_own_key_too() {
        let outbox = Outbox::new("box-1");
        let t0 = Instant::now();
        let teller = CoverTeller::new(outbox.clone(), OWNER);
        let mut teller = teller.also_under(Some("own".to_owned()));
        assert!(teller.says(Some("own"), &[FilledPart]));
        assert_eq!(told(&outbox, t0), [named("own", &[FilledPart])]);
        // a client names another: a page may still know only the first
        assert!(!teller.says(Some("named"), &[FilledPart]));
        let both = [named("named", &[FilledPart]), named("own", &[FilledPart])];
        assert_eq!(told(&outbox, t0), both);

        teller.asks(Some("named"), AutoStop, &[FilledPart]);
        let page = |lease: &str, covers: &[StopCover]| {
            let page = StopPage {
                owner: OWNER.to_owned(),
                lease: lease.to_owned(),
                covers: covers.to_vec(),
                expires_in_ms: 8_000,
            };
            outbox.hear_pages(vec![page], Instant::now());
        };
        page("named", &[]);
        assert_eq!(teller.page(), Page::Unheard, "the other is not answered");
        page("own", &[]);
        assert_eq!(teller.page(), Page::Free);
        page("own", &[AutoStop]);
        assert!(matches!(teller.page(), Page::Places(_)));

        told(&outbox, t0);
        drop(teller);
        assert_eq!(told(&outbox, t0), [named("named", &[]), named("own", &[])]);
    }

    #[test]
    fn many_accounts_go_over_several_frames() {
        let outbox = Outbox::new("box-1");
        let tellers: Vec<_> = (0..=MAX_WRITERS)
            .map(|n| {
                let mut teller = CoverTeller::new(outbox.clone(), OWNER);
                teller.says(Some(&format!("lease-{n}")), &[AutoStop]);
                teller
            })
            .collect();
        let frames = outbox.writers_due(Instant::now());
        assert_eq!(frames.len(), 2);
        assert!(frames.iter().all(|frame| frame.validate().is_ok()));
        drop(tellers);
    }
}
