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

/// Why a record was refused, applying nothing. The numbers reach the wasm host
/// negated (`restartRefusals` in `host.mjs`), so keep both in step.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(i32)]
pub enum Refusal {
    /// Sealed for another account scope, or the scope itself is unusable.
    Account = 1,
    Version = 2,
    Malformed = 3,
    TooLarge = 4,
    /// The record's own session had lost evidence its links depend on.
    LostEvidence = 5,
}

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

/// The venue payload of a record sealed for exactly `scope`, or why any other
/// scope, version or a malformed record is refused.
pub fn open<'a>(scope: &str, record: &'a [u8]) -> Result<&'a [u8], Refusal> {
    if !valid_scope(scope) {
        return Err(Refusal::Account);
    }
    let rest = record.strip_prefix(MAGIC.as_slice());
    let (&version, rest) = rest
        .and_then(<[u8]>::split_first)
        .ok_or(Refusal::Malformed)?;
    if version != VERSION {
        return Err(Refusal::Version);
    }
    let (stored, payload) = scoped(rest).ok_or(Refusal::Malformed)?;
    if stored != scope.as_bytes() {
        return Err(Refusal::Account);
    }
    Ok(payload)
}

/// The stored scope and the payload after it.
fn scoped(rest: &[u8]) -> Option<(&[u8], &[u8])> {
    let (length, rest) = rest.split_at_checked(4)?;
    let length = u32::from_le_bytes(length.try_into().ok()?) as usize;
    rest.split_at_checked(length)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_record_opens_only_for_its_own_scope() {
        let record = seal("account-a", b"links").unwrap();
        assert_eq!(open("account-a", &record), Ok(b"links".as_slice()));
        assert_eq!(open("account-b", &record), Err(Refusal::Account));
        assert_eq!(open("account-", &record), Err(Refusal::Account));
        assert_eq!(open("account-aa", &record), Err(Refusal::Account));
    }

    #[test]
    fn malformed_or_other_version_records_are_refused() {
        let record = seal("scope", b"x").unwrap();
        assert_eq!(open("scope", &record[..8]), Err(Refusal::Malformed));
        assert_eq!(open("scope", &record[..4]), Err(Refusal::Malformed));
        assert_eq!(open("scope", b""), Err(Refusal::Malformed));
        let mut other = record.clone();
        other[4] = VERSION + 1;
        assert_eq!(open("scope", &other), Err(Refusal::Version));
        let mut magic = record.clone();
        magic[0] = b'X';
        assert_eq!(open("scope", &magic), Err(Refusal::Malformed));
        let mut long = record;
        long[5] = 0xff;
        assert_eq!(open("scope", &long), Err(Refusal::Malformed));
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
        assert_eq!(open("", &forged), Err(Refusal::Account));
    }
}
