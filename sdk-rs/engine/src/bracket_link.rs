//! Entry-cancel TP/SL cascade links (TEAL-19). Venues that place attached
//! TP/SL as standalone orders give a single-lot entry and its legs one client
//! ID stem, so any client cancelling the entry can find its legs at the venue.
//!
//! A linked ID is `<prefix><random>LK<count><mark>` at a venue-fixed length:
//! the tag and two-digit write count sit at a fixed offset, so recognition
//! never depends on the cancelling client's broker prefix. The entry's mark
//! names the legs it was placed with; each leg's mark is its own kind.
use crate::model::OrderType;
use crate::text::JoinWith;

const TAG: &str = "LK";
/// Base 62, two digits: how many writes can follow the entry's own up to its
/// last leg (1–3,843). Zero marks an unsealed placeholder.
const COUNT_DIGITS: &str = "0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";
/// Terminal text is budgeted at about 4 KB; notes past this are listed compactly.
const NOTE_BUDGET: usize = 3_500;
/// Opens every unprotected note: an entry whose cancel was read back unfilled
/// but which may have filled has no confirmed outcome. NX keeps this exact text on
/// screen (`UNKNOWN_ORDER_OUTCOME_MESSAGE`), as it does "may still be open".
pub const UNCONFIRMED_ORDER: &str =
    "We couldn’t confirm this order. Check Open Orders and Positions before trying again.";

/// Where a venue's link sits in its client IDs.
#[derive(Clone, Copy)]
pub struct Layout {
    /// Every linked ID's length, the mark included.
    pub len: usize,
}

/// A linked entry as its client ID describes it.
pub struct EntryLink<'a> {
    /// The stem every order of the bracket shares; each appends its mark.
    pub stem: &'a str,
    pub legs: &'static [OrderType],
    /// Writes that can follow the entry's own up to its last leg.
    pub writes: usize,
}

/// The fewest random characters a stem may carry after its prefix.
const MIN_RANDOM: usize = 8;

impl Layout {
    /// The tag's offset: the count and the mark follow it.
    pub fn tag_at(self) -> usize {
        self.len - 5
    }

    /// The stem with a `00` count placeholder, sealed once the plan's order
    /// is known. `random` fills the room the prefix leaves; `None` when it is
    /// too short, or the prefix leaves too little room.
    pub fn unsealed_stem(self, prefix: &str, random: &str) -> Option<String> {
        let wanted = self
            .tag_at()
            .checked_sub(prefix.len())
            .filter(|n| *n >= MIN_RANDOM)?;
        (random.len() >= wanted && random.is_ascii())
            .then(|| format!("{prefix}{}{TAG}00", &random[..wanted]))
    }

    /// Every ID of this length with the tag at its offset belongs to links,
    /// sealed or not; callers may not use it, and plain IDs never carry it.
    pub fn reserved(self, id: &str) -> bool {
        id.len() == self.len && id.get(self.tag_at()..self.tag_at() + TAG.len()) == Some(TAG)
    }

    /// Writes `writes` into a stem or linked ID; `None` when it can't be counted.
    pub fn seal(self, id: &mut String, writes: usize) -> Option<()> {
        let digits = COUNT_DIGITS.as_bytes();
        let at = self.tag_at() + TAG.len();
        if !(1..digits.len() * digits.len()).contains(&writes) || id.len() < at + 2 {
            return None;
        }
        let count: String = [digits[writes / digits.len()], digits[writes % digits.len()]]
            .iter()
            .map(|d| char::from(*d))
            .collect();
        id.replace_range(at..at + 2, &count);
        Some(())
    }

    /// Whether `id` still carries the placeholder count of `unsealed_stem`.
    pub fn unsealed(self, id: &str) -> bool {
        let at = self.tag_at() + TAG.len();
        id.len() >= at + 2 && id.get(self.tag_at()..at + 2) == Some("LK00")
    }

    /// The link a sealed entry ID carries.
    pub fn entry(self, client: Option<&str>) -> Option<EntryLink<'_>> {
        let id = client.filter(|id| id.is_ascii() && self.reserved(id))?;
        let mut count = id[self.tag_at() + TAG.len()..].chars();
        let writes = COUNT_DIGITS.find(count.next()?)? * COUNT_DIGITS.len()
            + COUNT_DIGITS.find(count.next()?)?;
        if writes == 0 {
            return None;
        }
        let legs: &'static [OrderType] = match id.as_bytes()[self.len - 1] {
            b'S' => &[OrderType::StopLoss],
            b'T' => &[OrderType::TakeProfit],
            b'B' => &[OrderType::StopLoss, OrderType::TakeProfit],
            _ => return None,
        };
        Some(EntryLink {
            stem: &id[..self.len - 1],
            legs,
            writes,
        })
    }
}

/// The entry's mark: the legs it was placed with.
pub fn entry_mark(legs: &[OrderType]) -> char {
    match legs {
        [OrderType::StopLoss] => 'S',
        [OrderType::TakeProfit] => 'T',
        _ => 'B',
    }
}

pub fn leg_mark(kind: OrderType) -> char {
    if kind == OrderType::StopLoss {
        's'
    } else {
        't'
    }
}

pub fn leg_name(kind: OrderType) -> &'static str {
    if kind == OrderType::StopLoss {
        "stop-loss"
    } else {
        "take-profit"
    }
}

/// How long after the entry's creation one of its `writes` later writes may
/// still be in flight: each takes at most `write_bound_ms`, one more bounds
/// the entry's own, and `clock_tolerance_ms` bounds the reader's clock error.
pub fn in_flight_ms(writes: usize, write_bound_ms: f64, clock_tolerance_ms: f64) -> f64 {
    (writes as f64 + 1.0) * write_bound_ms + clock_tolerance_ms
}

/// A cascade terminal note, by the warning it carries; compaction keeps one
/// warning per kind.
#[derive(Clone)]
pub enum Note {
    /// An order, such as a leg, may still be open.
    Open(String),
    /// The cascade cancelled a leg of `entry`, which then may have filled: that
    /// position may be unprotected. Its text opens with [`UNCONFIRMED_ORDER`].
    Unprotected { entry: String, text: String },
}

impl Note {
    pub fn text(&self) -> &str {
        match self {
            Note::Open(text) | Note::Unprotected { text, .. } => text,
        }
    }
}

/// The terminal's cascade detail. Past the text budget, each warning present
/// keeps its own sentence and names its entries compactly, so none drops off
/// the end: entries left unprotected first, then every linked entry the cancel
/// covered when an order may still be open. Without a cascade the detail is
/// the plain notes, kept as before.
pub fn bounded_notes(venue: &str, entries: &[&str], notes: Vec<Note>) -> String {
    let texts: Vec<&str> = notes.iter().map(Note::text).collect();
    let detailed = texts.join_with(". ");
    if detailed.len() <= NOTE_BUDGET || entries.is_empty() {
        return detailed;
    }
    let mut unprotected: Vec<&str> = Vec::new();
    for note in &notes {
        if let Note::Unprotected { entry, .. } = note
            && !unprotected.contains(&entry.as_str())
        {
            unprotected.push(entry);
        }
    }
    // Each sentence's fixed text stays under 300 bytes.
    let budget = NOTE_BUDGET / 2 - 300;
    let mut parts = Vec::new();
    if !unprotected.is_empty() {
        parts.push(format!(
            "{UNCONFIRMED_ORDER} {venue} cancelled the stop-loss or take-profit of entries {}, but \
            they may have filled during the cancel, so those positions may be unprotected. Place \
            them again if you still want them",
            listed(&unprotected, budget)
        ));
    }
    if notes.iter().any(|note| matches!(note, Note::Open(_))) {
        parts.push(format!(
            "{venue} couldn’t confirm every order this cancel covered was cancelled, so some, \
            including the stop-loss and take-profit of its entries, may still be open. Check your \
            open orders, including the stop-loss and take-profit of entries {}",
            listed(entries, budget)
        ));
    }
    parts.join_with(". ")
}

/// `ids` joined within `budget` bytes, ending in "and N more" past it.
fn listed(ids: &[&str], budget: usize) -> String {
    let mut text = String::new();
    let mut count = 0;
    for id in ids {
        if text.len() + id.len() + 24 > budget {
            break;
        }
        if count > 0 {
            text.push_str(", ");
        }
        text.push_str(id);
        count += 1;
    }
    if count < ids.len() {
        text.push_str(&format!(" and {} more", ids.len() - count));
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    const LAYOUT: Layout = Layout { len: 36 };

    #[test]
    fn a_sealed_entry_reads_back_its_legs_and_count() {
        let mut id = LAYOUT
            .unsealed_stem("x-s3vFFRQp", "AbCdEfGhIjKlMnOpQrStUvWx")
            .unwrap();
        assert_eq!(id.len(), 35);
        assert!(LAYOUT.unsealed(&id));
        id.push('S');
        LAYOUT.seal(&mut id, 63).unwrap();
        assert!(!LAYOUT.unsealed(&id));
        let link = LAYOUT.entry(Some(&id)).unwrap();
        assert_eq!(link.writes, 63);
        assert_eq!(link.legs, &[OrderType::StopLoss]);
        assert_eq!(link.stem, &id[..35]);
        assert!(LAYOUT.reserved(&id));
    }

    #[test]
    fn counts_outside_two_digits_are_refused() {
        let mut id = LAYOUT.unsealed_stem("x-", &"a".repeat(40)).unwrap();
        assert!(LAYOUT.seal(&mut id, 0).is_none());
        assert!(LAYOUT.seal(&mut id, 62 * 62).is_none());
        assert!(LAYOUT.seal(&mut id, 62 * 62 - 1).is_some());
    }

    #[test]
    fn an_unsealed_or_unmarked_id_is_no_link() {
        let mut id = LAYOUT.unsealed_stem("x-", &"a".repeat(40)).unwrap();
        id.push('B');
        assert!(LAYOUT.entry(Some(&id)).is_none());
        LAYOUT.seal(&mut id, 2).unwrap();
        id.pop();
        id.push('s');
        assert!(LAYOUT.entry(Some(&id)).is_none());
    }

    #[test]
    fn a_long_cascade_lists_its_entries_within_budget() {
        let entries: Vec<String> = (0..400).map(|n| format!("{:019}", n)).collect();
        let refs: Vec<&str> = entries.iter().map(String::as_str).collect();
        let notes = vec![Note::Open("x".repeat(5_000))];
        let text = bounded_notes("Binance", &refs, notes);
        assert!(text.len() <= NOTE_BUDGET, "{}", text.len());
        assert!(text.contains(&entries[0]));
        assert!(text.ends_with("more"));
        assert!(text.contains("may still be open"), "{text}");
        assert!(!text.contains("unprotected"), "{text}");
    }

    #[test]
    fn compaction_keeps_every_warning_present_and_only_those() {
        let entries: Vec<String> = (0..400).map(|n| format!("{:019}", n)).collect();
        let refs: Vec<&str> = entries.iter().map(String::as_str).collect();
        let unprotected = |n: usize| Note::Unprotected {
            entry: entries[n].clone(),
            text: "u".repeat(20),
        };
        let mut notes: Vec<Note> = (0..300).map(unprotected).collect();
        notes.push(unprotected(0));
        let text = bounded_notes("Binance", &refs, notes.clone());
        assert!(text.len() <= NOTE_BUDGET, "{}", text.len());
        // The only warning is the unprotected one: NX keeps it on screen by this exact
        // phrase (`UNKNOWN_ORDER_OUTCOME_MESSAGE` in tealstreet-next's unmanagedOrderRisk.ts).
        assert_eq!(
            UNCONFIRMED_ORDER,
            "We couldn’t confirm this order. Check Open Orders and Positions before trying again."
        );
        assert!(
            text.starts_with(&format!(
                "{UNCONFIRMED_ORDER} Binance cancelled the stop-loss"
            )),
            "{text}"
        );
        assert!(text.contains("unprotected. Place them again"), "{text}");
        assert!(!text.contains("may still be open"), "{text}");
        assert_eq!(text.matches(&entries[0]).count(), 1, "{text}");

        notes.push(Note::Open("o".repeat(1_000)));
        let text = bounded_notes("Binance", &refs, notes);
        assert!(text.len() <= NOTE_BUDGET, "{}", text.len());
        assert!(text.starts_with(UNCONFIRMED_ORDER), "{text}");
        assert!(text.contains("unprotected. Place them again"), "{text}");
        assert!(text.contains("may still be open"), "{text}");
        assert!(text.ends_with("more"), "{text}");
    }
}
