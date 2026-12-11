//! Venue state a host keeps across an engine restart (sleep-wake, reload,
//! re-registration) and gives the next engine for the same account
//! (`Engine::export_restart_state`, `Engine::restore_restart_state`).
//!
//! A record is `TSRS`, a version byte, the host's account scope (a u32 length
//! and UTF-8 bytes) and the venue's own payload. A record whose scope differs
//! from the restoring engine's is refused before the venue reads any of it, so
//! one account's state never reaches another account's engine.

const MAGIC: &[u8; 4] = b"TSRS";
const VERSION: u8 = 1;
/// Longest accepted account scope, in bytes.
pub const MAX_SCOPE: usize = 256;

fn valid_scope(scope: &str) -> bool {
    !scope.trim().is_empty() && scope.len() <= MAX_SCOPE
}

/// Wrap a venue payload for `scope`; `None` for an empty or oversized scope.
pub fn seal(scope: &str, payload: &[u8]) -> Option<Vec<u8>> {
    if !valid_scope(scope) {
        return None;
    }
    let mut out = Vec::with_capacity(MAGIC.len() + 5 + scope.len() + payload.len());
    out.extend_from_slice(MAGIC);
    out.push(VERSION);
    out.extend_from_slice(&(scope.len() as u32).to_le_bytes());
    out.extend_from_slice(scope.as_bytes());
    out.extend_from_slice(payload);
    Some(out)
}

/// The venue payload of a record sealed for exactly `scope`; `None` for any
/// other scope, version or a malformed record.
pub fn open<'a>(scope: &str, record: &'a [u8]) -> Option<&'a [u8]> {
    if !valid_scope(scope) {
        return None;
    }
    let rest = record.strip_prefix(MAGIC.as_slice())?;
    let (&version, rest) = rest.split_first()?;
    if version != VERSION {
        return None;
    }
    let (length, rest) = rest.split_at_checked(4)?;
    let length = u32::from_le_bytes(length.try_into().ok()?) as usize;
    let (stored, payload) = rest.split_at_checked(length)?;
    (stored == scope.as_bytes()).then_some(payload)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_record_opens_only_for_its_own_scope() {
        let record = seal("account-a", b"links").unwrap();
        assert_eq!(open("account-a", &record), Some(b"links".as_slice()));
        assert_eq!(open("account-b", &record), None);
        assert_eq!(open("account-", &record), None);
        assert_eq!(open("account-aa", &record), None);
    }

    #[test]
    fn malformed_or_other_version_records_are_refused() {
        let record = seal("scope", b"x").unwrap();
        assert_eq!(open("scope", &record[..8]), None);
        assert_eq!(open("scope", &record[..4]), None);
        assert_eq!(open("scope", b""), None);
        let mut other = record.clone();
        other[4] = VERSION + 1;
        assert_eq!(open("scope", &other), None);
        let mut magic = record.clone();
        magic[0] = b'X';
        assert_eq!(open("scope", &magic), None);
        let mut long = record;
        long[5] = 0xff;
        assert_eq!(open("scope", &long), None);
    }

    #[test]
    fn an_empty_or_oversized_scope_never_seals_or_opens() {
        assert!(seal("", b"x").is_none());
        assert!(seal("  ", b"x").is_none());
        let long = "a".repeat(MAX_SCOPE + 1);
        assert!(seal(&long, b"x").is_none());
        assert!(seal(&long[..MAX_SCOPE], b"x").is_some());
        let mut forged = MAGIC.to_vec();
        forged.push(VERSION);
        forged.extend_from_slice(&0u32.to_le_bytes());
        assert_eq!(open("", &forged), None);
    }
}
