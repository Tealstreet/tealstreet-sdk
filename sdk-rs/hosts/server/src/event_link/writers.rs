//! Which accounts' stops this box's residents place now, told to the hub as
//! `writers` frames (TEAL-1248). A page on another device that never attaches
//! to this box reads it there and leaves those stops to the server.
//!
//! Nothing here decides who writes on this box: a link that is down says
//! nothing, the hub's copy lapses, and that page places stops of its own.
use super::Outbox;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tealstreet_events::v1::{BoxFrame, MAX_WRITERS, StopCover, StopWriter, WRITERS_REPEAT_MS};
use tokio::time::Instant;

/// The owner and the account's lease key.
type Key = (String, String);

struct Said {
    /// The resident that said it: a predecessor's end does not end its successor's.
    by: u64,
    covers: Vec<StopCover>,
}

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

    fn say(&self, by: u64, key: Key, covers: Vec<StopCover>) {
        let mut state = self.state();
        if covers.is_empty() {
            if state.said.get(&key).is_none_or(|said| said.by != by) {
                return;
            }
            state.said.remove(&key);
        } else {
            state.said.insert(key.clone(), Said { by, covers });
        }
        state.news.insert(key);
    }

    #[cfg(test)]
    pub(super) fn said(&self) -> Vec<(String, Vec<StopCover>)> {
        let state = self.state();
        let said = state.said.iter();
        said.map(|((_, lease), said)| (lease.clone(), said.covers.clone()))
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
            .map(|key| StopWriter {
                covers: state
                    .said
                    .get(&key)
                    .map(|said| said.covers.clone())
                    .unwrap_or_default(),
                owner: key.0,
                lease: key.1,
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

/// One resident's own word on the stops it places. Dropping it ends what it said.
pub(crate) struct CoverTeller {
    outbox: Arc<Outbox>,
    owner: String,
    by: u64,
    said: Option<(String, Vec<StopCover>)>,
}

impl CoverTeller {
    pub(crate) fn new(outbox: Arc<Outbox>, owner: &str) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        Self {
            outbox,
            owner: owner.to_owned(),
            by: NEXT.fetch_add(1, Ordering::Relaxed),
            said: None,
        }
    }

    /// Says which stops the resident places for the account its pages know as `lease`. True when
    /// it said none until now: a page that could not see the resident may have been writing.
    pub(crate) fn says(&mut self, lease: Option<&str>, covers: &[StopCover]) -> bool {
        let says = lease
            .filter(|_| !covers.is_empty())
            .map(|lease| (lease.to_owned(), covers.to_vec()));
        if says == self.said {
            return false;
        }
        let was = std::mem::replace(&mut self.said, says.clone());
        let key = |lease: String| (self.owner.clone(), lease);
        let moved = |lease: &String| says.as_ref().is_none_or(|(now, _)| now != lease);
        if let Some((lease, _)) = was.clone().filter(|(lease, _)| moved(lease)) {
            self.outbox.writers.say(self.by, key(lease), Vec::new());
        }
        let starts = was.is_none() && says.is_some();
        if let Some((lease, covers)) = says {
            self.outbox.writers.say(self.by, key(lease), covers);
        }
        self.outbox.wake.notify_one();
        starts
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
        assert!(!one.says(Some("one"), &[AutoStop, FilledPart]), "no start");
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
