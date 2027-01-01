//! Frame-fed engines: the browser's main-thread engine for one account.
//!
//! It holds the key and signs and sends every manual write itself, in one leg
//! on the account's route. Its account state arrives as frames from a data
//! source: the LOCAL worker, or the COSIGNED or DELEGATED exchange server. It
//! opens no socket, makes no account read or poll, and runs no reconcile reads;
//! it loads only its venue's public instrument metadata at start.
use crate::Command;

/// Refusal for a write that arrives before the venue's metadata loads.
pub const MARKETS_NOT_LOADED: &str = "Markets are still loading";
/// Refusal for a command a frame-fed engine leaves to its data source.
pub const DATA_SOURCE_ONLY: &str = "This account connection doesn’t support data reads";

/// How long after a fence was raised a source frame must have been written to
/// lift it: the venue's own propagation to the source's private stream.
pub const FENCE_GRACE_MS: f64 = 3_000.0;
/// The same grace when the host has not measured the source's clock offset:
/// it also absorbs that much clock skew between the source and this engine.
pub const UNSYNCED_FENCE_GRACE_MS: f64 = 30_000.0;
/// Data source: a refresh read the stream outran is read again no sooner than
/// this after it went out, so a busy symbol cannot drive back-to-back reads.
pub const REFRESH_FOLLOW_UP_MS: f64 = 2_000.0;

/// The commands a frame-fed engine executes itself.
pub fn is_write(command: &Command) -> bool {
    matches!(
        command,
        Command::PlaceOrders { .. }
            | Command::PlaceSizedOrders { .. }
            | Command::AmendOrderSize { .. }
            | Command::CancelOrders { .. }
            | Command::CancelOrdersWithoutStop { .. }
            | Command::CoverFilledPart { .. }
            | Command::CancelOrdersWithSymbols { .. }
            | Command::CancelVisibleOrder { .. }
            | Command::AmendOrder { .. }
            | Command::AmendOrderWithSymbol { .. }
            | Command::CancelSymbolOrders { .. }
            | Command::SetLeverage { .. }
            | Command::SetMarginType { .. }
            | Command::SetPositionMode { .. }
            | Command::Venue {
                action: crate::VenueAction::SetAccountTier { .. }
                    | crate::VenueAction::CancelAccountOrders
                    | crate::VenueAction::CancelAccountAtOnce
                    | crate::VenueAction::CancelLeftOrders,
                ..
            }
    )
}

/// Why a frame-fed engine refuses `command`, if it does. The non-writes it runs are a
/// refreshMarkets reload and `FilledPartsDue`, which reads nothing but its own store.
pub fn refusal(command: &Command, markets_loaded: bool) -> Option<&'static str> {
    if is_write(command) {
        return (!markets_loaded).then_some(MARKETS_NOT_LOADED);
    }
    match command {
        Command::Venue {
            action: crate::VenueAction::RefreshMarkets | crate::VenueAction::FilledPartsDue,
            ..
        } => None,
        _ => Some(DATA_SOURCE_ONLY),
    }
}

// Rule 5 (Sam, 2026-11-20): display wording only; outcome and no-retry checks stay.
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_page_engine_sets_its_own_account_tier() {
        let set_tier = Command::Venue {
            command: 1,
            action: crate::VenueAction::SetAccountTier {
                tier: "premium".into(),
            },
        };
        assert_eq!(refusal(&set_tier, true), None);
        assert_eq!(refusal(&set_tier, false), Some(MARKETS_NOT_LOADED));
    }
}
