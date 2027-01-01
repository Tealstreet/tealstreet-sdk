//! Closed device admission recipe; no account activation or venue transactions.
use safe_cex_crypto::admission::{
    Family,
    identity::Venue,
    wire::{Request, Response},
};
use safe_cex_engine::signing::{
    Identities, KeyRef, SignError, SignReceipt, SignRequest, SignResult,
};
use safe_cex_engine::{ErrorKind, Outcome};

const MAX_AGE_MS: u64 = 15_000;
// The page clock ignores drift under 1 s, so a fresh challenge can read as issued
// in the future. The issuing server enforces its own deadline (TEAL-842).
const MAX_AHEAD_MS: u64 = 5_000;
const MAX_SAFE_INTEGER: u64 = 9_007_199_254_740_991;

/// Why this device did not sign a join, in the shape hosts read from an engine error.
/// Its causes are not `ErrorCause`s: growing that shared list added 17 KB to the GRVT module.
#[derive(Debug, PartialEq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Refusal {
    pub message: String,
    kind: Option<ErrorKind>,
    outcome: Option<Outcome>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cause_code: Option<&'static str>,
}

impl Refusal {
    fn shown(message: String, cause_code: &'static str) -> Self {
        Self {
            message,
            kind: Some(ErrorKind::InvalidInput),
            outcome: Some(Outcome::NotSent),
            cause_code: Some(cause_code),
        }
    }

    /// What to say when `Account::capture` failed.
    pub fn of_capture(error: SignError) -> Self {
        if error == SignError::Unsupported {
            return error.into();
        }
        Self::shown(
            "This account's API key could not be read on this device, so it could not connect. Enter the key again, then reconnect the account.".into(),
            "SIGNING_KEY_UNREADABLE",
        )
    }
}

impl From<SignError> for Refusal {
    fn from(error: SignError) -> Self {
        let error = error.venue_error();
        Self {
            message: error.message,
            kind: error.kind,
            outcome: error.outcome,
            cause_code: None,
        }
    }
}

/// Only a slow clock can read a request as sent in the future. One that reads as old
/// may also have arrived late (the computer slept), so that wording covers both.
fn out_of_date(issued_ms: u64, now_ms: u64) -> Refusal {
    let apart = about(issued_ms.abs_diff(now_ms));
    let message = if issued_ms > now_ms {
        format!(
            "Your computer's clock is about {apart} behind, so this account could not connect. Turn on automatic date and time, then reconnect the account."
        )
    } else {
        format!(
            "This account could not connect. Either your computer's clock is about {apart} ahead, or the connection request arrived late. Check that automatic date and time is on, then reconnect the account."
        )
    };
    Refusal::shown(message, "DEVICE_CLOCK")
}

/// The largest unit that still reads as two or more.
fn about(ms: u64) -> String {
    let (size, unit) = match ms {
        0..90_000 => (1_000, "seconds"),
        90_000..5_400_000 => (60_000, "minutes"),
        5_400_000..129_600_000 => (3_600_000, "hours"),
        _ => (86_400_000, "days"),
    };
    let half: u64 = size / 2;
    format!("{} {unit}", ms.saturating_add(half) / size)
}

pub struct Account {
    venue: Venue,
    name: String,
    family: Family,
    key: KeyRef,
}

pub struct Pending {
    id: String,
    family: Family,
}

impl Account {
    pub fn capture(
        venue: &str,
        identities: &Identities,
        options: &crate::EngineOptions,
    ) -> Result<Self, SignError> {
        let _ = options;
        let supported = match venue {
            "backpack" => cfg!(feature = "backpack"),
            "hyperliquid" | "hyperliquidspot" => cfg!(feature = "hyperliquid"),
            "grvt" => cfg!(feature = "grvt"),
            "txflow" => cfg!(feature = "txflow"),
            "polymarket" => cfg!(feature = "polymarket"),
            "lighter" | "lighter-robinhood" => cfg!(feature = "lighter"),
            "paradex" => cfg!(feature = "paradex"),
            "orderly" | "kodiakfi" | "mode" | "what" | "woofi" => cfg!(feature = "orderly"),
            #[cfg(feature = "asterdex")]
            "asterdex" => options
                .asterdex
                .api_version
                .is_some_and(|version| version.prefix() == "/fapi/v3"),
            _ => false,
        };
        if !supported {
            return Err(SignError::Unsupported);
        }
        let family = if venue == "asterdex" {
            Family::Ethereum
        } else {
            Family::for_venue(venue).ok_or(SignError::Unsupported)?
        };
        let identity = identities.primary.as_ref().ok_or(SignError::Unavailable)?;
        identity.validate().map_err(|_| SignError::InvalidRequest)?;
        Ok(Self {
            venue: serde_json::from_value(venue.into()).map_err(|_| SignError::Unsupported)?,
            name: venue.into(),
            family,
            key: identity.signing_ref()?.clone(),
        })
    }

    pub fn needs_entropy(&self) -> bool {
        self.family == Family::Schnorr
    }

    pub fn prepare(
        &self,
        raw: &str,
        now_ms: u64,
        entropy: &[u8; 32],
    ) -> Result<(SignRequest, Pending), Refusal> {
        let request = Request::from_json(raw)?;
        if request.venue() != self.venue {
            return Err(SignError::InvalidRequest.into());
        }
        if !request
            .statement()
            .current_within(now_ms, MAX_AGE_MS, MAX_AHEAD_MS)
        {
            return Err(out_of_date(request.statement().issued_at_ms(), now_ms));
        }
        Ok(self.work(&request, entropy)?)
    }

    fn work(
        &self,
        request: &Request,
        entropy: &[u8; 32],
    ) -> Result<(SignRequest, Pending), SignError> {
        let issued = request.statement().issued_at_ms();
        let expiry = issued
            .checked_add(MAX_AGE_MS)
            .filter(|expiry| *expiry <= MAX_SAFE_INTEGER)
            .ok_or(SignError::InvalidRequest)?;
        let mut work = request
            .statement()
            .sign_request(self.family, &self.key, entropy)?;
        work.context.venue = self.name.clone();
        work.context.method = "JOIN-PROOF".into();
        work.receipt = SignReceipt {
            stamp_ms: Some(issued as f64),
            expiry_ms: Some(expiry as f64),
            nonce: None,
        };
        work.validate()?;
        Ok((
            work,
            Pending {
                id: request.id().into(),
                family: self.family,
            },
        ))
    }
}

impl Pending {
    /// The existing Capture validates the original work/receipt before formatting.
    pub fn finish(self, result: &SignResult) -> Result<Response, SignError> {
        if !result.headers.is_empty() || result.values.len() != 1 {
            return Err(SignError::InvalidResult);
        }
        Response::signed(&self.id, self.family, &result.values[0])
    }
}

#[cfg(all(test, feature = "hyperliquid"))]
mod tests {
    use super::*;
    use safe_cex_crypto::admission::Statement;
    use safe_cex_engine::signing::Identity;

    const NOW: u64 = 1_700_000_000_000;

    fn challenge() -> (Account, String) {
        let ids = Identities {
            primary: Some(Identity::new(
                KeyRef("public".into()),
                Some(KeyRef("signing".into())),
            )),
            secondary: None,
        };
        let options = serde_json::from_str("{}").unwrap();
        let account = Account::capture("hyperliquid", &ids, &options).unwrap();
        let statement = Statement::new("attempt", [1; 32], [2; 32], NOW).unwrap();
        let request =
            Request::new("id", Venue::Hyperliquid, "account", "instance", statement).unwrap();
        (account, serde_json::to_string(&request).unwrap())
    }

    #[test]
    fn join_proof_tolerates_a_device_clock_behind_the_issuer() {
        let (account, raw) = challenge();
        // TEAL-842: a page clock 600 ms behind refused every fresh challenge.
        assert!(account.prepare(&raw, NOW - 600, &[9; 32]).is_ok());
        // Literal bounds, so a change to either constant has to change this test.
        assert!(account.prepare(&raw, NOW - 5_000, &[9; 32]).is_ok());
        assert!(account.prepare(&raw, NOW - 5_001, &[9; 32]).is_err());
        assert!(account.prepare(&raw, NOW + 15_000, &[9; 32]).is_ok());
        assert!(account.prepare(&raw, NOW + 15_001, &[9; 32]).is_err());
    }
}
