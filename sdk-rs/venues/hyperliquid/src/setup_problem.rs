//! A saved setting nothing can be signed with, named for the trader (TEAL-1452). Hyperliquid's reads
//! accept such an account, so it loads and shows its orders while every write is refused unsent.
use super::*;
use safe_cex_crypto::ethereum;
use safe_cex_engine::credential_selection::CredentialRole;
use safe_cex_engine::signing::SignError;
use safe_cex_engine::{ErrorCause, ErrorKind, Level, Outcome, log::code};

pub const INVALID_PRIVATE_KEY: &str =
    "The private key of this account isn't valid. Check it in the account settings.";
pub const INVALID_VAULT: &str =
    "The vault address of this account isn't valid. Check it in the account settings.";
pub const INVALID_API_WALLET: &str =
    "The API wallet address of this account isn't valid. Check it in the account settings.";
pub const WRONG_MAIN_WALLET: &str = "The main wallet address of this account doesn't match its API wallet, so nothing can be sent. Enter your main wallet's address there, and a sub-account's under Vault / Sub-account Address.";
pub const ORDER_NOT_SENT: &str = "The order wasn't sent. Please try again.";
pub const CHANGE_NOT_SENT: &str = "The change wasn't sent. Please try again.";

fn refusal(message: &str) -> VenueError {
    VenueError::new(message)
        .kind(ErrorKind::InvalidInput)
        .outcome(Outcome::NotSent)
        .cause_code(ErrorCause::AccountSetup)
}

impl Hyperliquid {
    /// What signing itself refuses, or a signer that does not belong to the main wallet.
    fn setup_problem(&self) -> Option<&'static str> {
        if self.options.public_data_only {
            return None;
        }
        let refused = (self.credentials.select(CredentialRole::Mutation).ok())
            .and_then(|(_, identity)| identity.signing_address_refusal());
        if refused == Some(SignError::InvalidRequest) {
            return Some(INVALID_PRIVATE_KEY);
        }
        if self.signer_is_foreign() {
            return Some(WRONG_MAIN_WALLET);
        }
        let vault = (self.options.vault.as_deref()).filter(|vault| !vault.is_empty())?;
        ethereum::get_address(vault).err()?;
        // `apply_role` takes the API wallet field for the vault when it holds one.
        Some(if self.options.vault == self.options.key {
            INVALID_API_WALLET
        } else {
            INVALID_VAULT
        })
    }
    /// Told once, by the engine that reads the account: a page's own engine beside it stays quiet.
    pub(crate) fn report_setup_problem(&mut self, cx: &mut Cx<'_, Pending>) {
        if !cx.frame_fed()
            && !self.account.setup_problem_told
            && let Some(problem) = self.setup_problem()
        {
            self.account.setup_problem_told = true;
            cx.notice(Level::Error, code::CONFIG_INVALID, problem);
        }
    }
    pub(crate) fn setup_refusal(&self) -> Option<VenueError> {
        self.setup_problem().map(refusal)
    }
    /// A write's signing failure as the trader reads it. What no setting explains (credentials
    /// replaced meanwhile, a lost signing handover, an unusable clock) is over by the next try.
    pub(crate) fn signing_refusal(&self, error: VenueError, setting: bool) -> VenueError {
        if error.outcome != Some(Outcome::NotSent)
            || error.message != SignError::InvalidRequest.to_string()
        {
            return error;
        }
        let problem = self.setup_problem();
        let message = problem.unwrap_or(if setting {
            CHANGE_NOT_SENT
        } else {
            ORDER_NOT_SENT
        });
        VenueError {
            message: message.into(),
            cause_code: problem
                .map(|_| ErrorCause::AccountSetup)
                .or(error.cause_code),
            ..error
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_signing_failure_no_setting_explains_asks_for_another_try() {
        let venue = Hyperliquid::new(Options::default());
        let invalid = SignError::InvalidRequest.venue_error();
        for (setting, message) in [(false, ORDER_NOT_SENT), (true, CHANGE_NOT_SENT)] {
            let told = venue.signing_refusal(invalid.clone(), setting);
            assert_eq!(told.message, message);
            assert_eq!((told.kind, told.outcome), (invalid.kind, invalid.outcome));
            assert_eq!(told.cause_code, None);
        }
        // A setting does explain this one, and it stops an algo like any other such refusal.
        let vault = Hyperliquid::new(Options {
            vault: Some("0x12".into()),
            ..Options::default()
        });
        let told = vault.signing_refusal(invalid.clone(), false);
        assert_eq!(told.message, INVALID_VAULT);
        assert_eq!(told.cause_code, Some(ErrorCause::AccountSetup));
        // "Wasn't sent" is never said of a write that may have been.
        for outcome in [None, Some(Outcome::Unknown), Some(Outcome::Rejected)] {
            let error = VenueError {
                outcome,
                ..invalid.clone()
            };
            assert_eq!(venue.signing_refusal(error.clone(), false), error);
        }
        for other in [SignError::Unavailable, SignError::MissingKey] {
            let error = other.venue_error();
            assert_eq!(venue.signing_refusal(error.clone(), false), error);
        }
    }
}
