//! Prefix continuity for independently minted bracket identities.
use std::collections::VecDeque;
use std::sync::{Mutex, PoisonError};

/// The first eight hex digits of every grid order's client ID ("tsgd"), which an attached
/// stop inherits. A venue also tells a grid's waiting writes from the trader's own by it.
pub const GRID_MARKER: &str = "0x74736764";
/// How the client ID of a grid's stop starts when it covers something no stop covers yet. No
/// other order a grid places has this ninth digit (`grid_id`).
pub const GRID_FIRST_STOP: &str = "0x74736764f";

/// The last IDs that grids of this process gave out. A venue asks when the order reaches it, right
/// after, so only the latest matter; they are random, so accounts can share the list.
static GIVEN_OUT: Mutex<VecDeque<u128>> = Mutex::new(VecDeque::new());
const KEPT_IDS: usize = 4_096;

fn bits(id: &str) -> Option<u128> {
    u128::from_str_radix(id.strip_prefix("0x")?, 16).ok()
}

fn give_out(id: String) -> String {
    let mut given = GIVEN_OUT.lock().unwrap_or_else(PoisonError::into_inner);
    if given.len() == KEPT_IDS {
        given.pop_front();
    }
    given.extend(bits(&id));
    id
}

/// The time after which the exchange must refuse the stop with this ID, for those that have one.
static EXPIRIES: Mutex<VecDeque<(u128, u64)>> = Mutex::new(VecDeque::new());
/// How long after its expiry an ID stays listed. No stop can still wait to be sent by then. Nothing
/// goes earlier, however many there are: a grid takes a stop for dead once its expiry has passed, so
/// one that left without it could rest unseen.
const EXPIRY_KEPT_MS: u64 = 600_000;

/// Has the exchange refuse the grid stop with this ID if it arrives after `at`, in milliseconds of
/// the exchange's own time. It is not an order option, so that no client can set it (lead,
/// 2026-12-31).
pub fn set_expiry(id: &str, at: u64) {
    let mut expiries = EXPIRIES.lock().unwrap_or_else(PoisonError::into_inner);
    while (expiries.front()).is_some_and(|(_, old)| old.saturating_add(EXPIRY_KEPT_MS) < at) {
        expiries.pop_front();
    }
    expiries.extend(bits(id).map(|bits| (bits, at)));
}

/// The time set with [`set_expiry`].
pub fn expiry(id: &str) -> Option<u64> {
    let bits = bits(id)?;
    let expiries = EXPIRIES.lock().unwrap_or_else(PoisonError::into_inner);
    let mut latest = expiries.iter().rev();
    latest.find(|(own, _)| *own == bits).map(|(_, at)| *at)
}

/// Whether a grid of this process gave this ID out. Anyone can send an order whose ID only starts
/// like a grid's, and that one must not get what a grid's stop is allowed (lead, 2026-12-30).
pub fn is_from_grid(id: &str) -> bool {
    id.starts_with(GRID_MARKER)
        && bits(id).is_some_and(|bits| {
            let given = GIVEN_OUT.lock().unwrap_or_else(PoisonError::into_inner);
            given.iter().rev().any(|own| *own == bits)
        })
}

/// A grid order's client ID from 96 random bits.
pub fn grid_id(high: u64, low: u32) -> String {
    give_out(format!(
        "{GRID_MARKER}{:016x}{low:08x}",
        high & (u64::MAX >> 1)
    ))
}

/// The same ID for a stop that covers something no stop covers yet.
pub fn first_stop_id(id: &str) -> String {
    give_out(format!("{GRID_FIRST_STOP}{}", &id[GRID_FIRST_STOP.len()..]))
}

/// Keep a caller's namespace while retaining fresh random suffix bytes within the native length limit.
/// Hex cloids retain eight hex prefix digits; other ASCII IDs retain at most eight characters.
/// The entry still carries the caller ID verbatim, and each child has its own identity.
pub fn inherit_prefix(
    parent: Option<&str>,
    minted: String,
    prefix_len: usize,
    take_profit: bool,
) -> String {
    let Some(parent) = parent.filter(|id| id.is_ascii()) else {
        return minted;
    };
    let keep = prefix_len.min(parent.len());
    if keep == 0 || !minted.is_ascii() {
        return minted;
    }
    // A leg-specific last character differs from the parent, even if random bytes repeat.
    let suffixes = match parent.as_bytes().last() {
        Some(b'0') => b"12",
        Some(b'1') => b"02",
        _ => b"01",
    };
    // Filtering a native mint can remove every character; pad within the caller's native length limit.
    let width = minted.len().max(parent.len()).max(keep + 1);
    let mut child = minted;
    child.extend(std::iter::repeat_n('0', width - child.len()));
    child.replace_range(..keep, &parent[..keep]);
    child.pop();
    child.push(char::from(suffixes[usize::from(take_profit)]));
    child
}

#[cfg(test)]
mod tests {
    use super::{expiry, first_stop_id, grid_id, inherit_prefix, is_from_grid, set_expiry};

    #[test]
    fn an_expiry_is_kept_until_long_after_it_has_passed() {
        let at = 1_767_200_000_000;
        let id = grid_id(8, 0);
        assert_eq!(expiry(&id), None);
        set_expiry(&id, at);
        for later in 1..=5_000 {
            set_expiry(&grid_id(8, later), at + u64::from(later));
        }
        assert_eq!(expiry(&id), Some(at));
        set_expiry(&grid_id(8, 6_000), at + 600_001);
        assert_eq!(expiry(&id), None);
    }

    #[test]
    fn only_an_id_a_grid_gave_out_is_a_grids() {
        let id = grid_id(7, 9);
        let stop = first_stop_id(&id);
        assert!(is_from_grid(&id) && is_from_grid(&stop));
        assert!(!is_from_grid("0x74736764f00000000000000000000001"));
        assert!(!is_from_grid("0x74736764"));
    }

    #[test]
    fn keeps_hex_format_and_a_fresh_92_bit_suffix() {
        let parent = "0x74736173111111111111111111111111";
        let minted = "0x22222222333333334444444455555555".to_owned();
        assert_eq!(
            inherit_prefix(Some(parent), minted, 10, false),
            "0x74736173333333334444444455555550"
        );
    }

    #[test]
    fn keeps_an_ascii_namespace_without_length_growth() {
        let minted = "abcdefghijklmnopqrstu".to_owned();
        assert_eq!(
            inherit_prefix(Some("tsasl1234567890123456"), minted.clone(), 8, false),
            "tsasl123ijklmnopqrst0"
        );
        assert_eq!(inherit_prefix(None, minted.clone(), 8, false), minted);
    }

    #[test]
    fn repeated_random_bytes_cannot_equal_the_parent_or_other_child() {
        for parent in [
            "0x74736173111111111111111111111110",
            "tsasl1234567890123456",
        ] {
            for last in b"0123456789abcdef" {
                let parent = format!("{}{}", &parent[..parent.len() - 1], char::from(*last));
                let sl = inherit_prefix(
                    Some(&parent),
                    parent.clone(),
                    if parent.starts_with("0x") { 10 } else { 8 },
                    false,
                );
                let tp = inherit_prefix(
                    Some(&parent),
                    parent.clone(),
                    if parent.starts_with("0x") { 10 } else { 8 },
                    true,
                );
                assert_ne!(sl, parent);
                assert_ne!(tp, parent);
                assert_ne!(sl, tp);
                assert_eq!(sl.len(), parent.len());
                assert_eq!(tp.len(), parent.len());
            }
        }
    }

    #[test]
    fn venue_width_does_not_follow_a_bitrue_callers_hex_like_text() {
        assert_eq!(
            inherit_prefix(
                Some("0x1234567890Parent"),
                "abcdefghijklmnopqrstu".into(),
                8,
                false
            ),
            "0x123456ijklmnopqrst0"
        );
    }

    #[test]
    fn short_entropy_keeps_the_full_namespace_and_distinct_bounded_children() {
        for length in 1..=31 {
            let parent = "a".repeat(length);
            for minted in ["", "0", "00", "01234567"] {
                let sl = inherit_prefix(Some(&parent), minted.into(), 8, false);
                let tp = inherit_prefix(Some(&parent), minted.into(), 8, true);
                assert_ne!(sl, parent);
                assert_ne!(tp, parent);
                assert_ne!(sl, tp);
                assert!(sl.starts_with(&parent[..8.min(length)]));
                assert!(tp.starts_with(&parent[..8.min(length)]));
                assert!((1..=31).contains(&sl.len()));
                assert!((1..=31).contains(&tp.len()));
                assert!(
                    sl.bytes()
                        .chain(tp.bytes())
                        .all(|c| c.is_ascii_alphanumeric())
                );
            }
        }
        let parent = "0x74736173111111111111111111111111";
        for minted in ["", "0", "00"] {
            let sl = inherit_prefix(Some(parent), minted.into(), 10, false);
            let tp = inherit_prefix(Some(parent), minted.into(), 10, true);
            assert_eq!(sl.len(), 34);
            assert_eq!(tp.len(), 34);
            assert_ne!(sl, tp);
            assert!(sl.starts_with(&parent[..10]));
            assert!(tp.starts_with(&parent[..10]));
            assert!(
                sl[2..]
                    .bytes()
                    .chain(tp[2..].bytes())
                    .all(|c| c.is_ascii_hexdigit())
            );
        }
    }

    #[test]
    fn leaves_non_ascii_and_absent_namespaces_unchanged() {
        assert_eq!(
            inherit_prefix(Some("名前"), "abcdefghijklmnop".into(), 8, false),
            "abcdefghijklmnop"
        );
        assert_eq!(inherit_prefix(None, "short".into(), 8, false), "short");
    }
}
