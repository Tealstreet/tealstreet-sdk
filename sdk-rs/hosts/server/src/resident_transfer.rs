//! Resident transfer identity and arming state for planned box rolls (TEAL-782 §6.1).
//!
//! Each process generates a fresh Ed25519 keypair at startup. The keypair lives
//! in protected memory and dies with the process; it never reaches disk, env or
//! logs. `exchange-roll` reads the public half through `/admin/resident-transfer/identity`,
//! then arms both boxes through `/admin/resident-transfer/arm` before the roll.
use base64::Engine as _;
use ed25519_dalek::{SigningKey, VerifyingKey};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

/// Process-lifetime Ed25519 identity for resident transfer.
struct TransferIdentity {
    signing: SigningKey,
    public_b64: String,
}

static IDENTITY: OnceLock<TransferIdentity> = OnceLock::new();

fn identity() -> &'static TransferIdentity {
    IDENTITY.get_or_init(|| {
        let mut seed = [0u8; 32];
        getrandom::getrandom(&mut seed).expect("OS entropy for transfer identity");
        let signing = SigningKey::from_bytes(&seed);
        // Zeroize the seed copy on the stack; the SigningKey holds its own.
        zeroize::Zeroize::zeroize(&mut seed);
        let public_b64 = base64::engine::general_purpose::STANDARD.encode(signing.verifying_key().as_bytes());
        TransferIdentity { signing, public_b64 }
    })
}

/// The public key bytes, base64-encoded, for admin identity responses.
pub fn public_key_b64() -> &'static str {
    &identity().public_b64
}

/// The signing key reference, for future envelope signing (later PRs).
#[allow(dead_code)]
pub fn signing_key() -> &'static SigningKey {
    &identity().signing
}

/// The verifying key, for future signature verification (later PRs).
#[allow(dead_code)]
pub fn verifying_key() -> VerifyingKey {
    identity().signing.verifying_key()
}

// ---------------------------------------------------------------------------
// Arming state
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ArmedState {
    pub role: Role,
    pub roll_id: String,
    pub peer_box: String,
    pub peer_boot_id: String,
    pub peer_public_key: String,
    pub ttl_ms: u64,
    #[serde(skip)]
    pub expires_at: Instant,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    Source,
    Target,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ArmRequest {
    pub role: Role,
    pub roll_id: String,
    pub peer_box: String,
    pub peer_boot_id: String,
    pub peer_public_key: String,
    #[serde(default = "default_ttl_ms")]
    pub ttl_ms: u64,
}

fn default_ttl_ms() -> u64 {
    300_000
}

const MIN_TTL_MS: u64 = 30_000;
const MAX_TTL_MS: u64 = 600_000;

pub struct TransferState {
    armed: Mutex<Option<ArmedState>>,
    enabled: bool,
}

impl TransferState {
    pub fn new(enabled: bool) -> Self {
        Self {
            armed: Mutex::new(None),
            enabled,
        }
    }

    pub fn enabled(&self) -> bool {
        self.enabled
    }

    /// Arm for a transfer. Re-arming the same rollId replaces; arming a
    /// different rollId also replaces (stale from a killed roll).
    pub fn arm(&self, request: ArmRequest) -> Result<ArmedState, &'static str> {
        if !self.enabled {
            return Err("disabled");
        }
        if request.roll_id.is_empty() || request.roll_id.len() > 128 {
            return Err("invalid-roll-id");
        }
        if request.peer_box.is_empty() || request.peer_box.len() > 256 {
            return Err("invalid-peer-box");
        }
        if request.peer_boot_id.is_empty() || request.peer_boot_id.len() > 64 {
            return Err("invalid-peer-boot-id");
        }
        if request.peer_public_key.is_empty() || request.peer_public_key.len() > 128 {
            return Err("invalid-peer-public-key");
        }
        let ttl_ms = request.ttl_ms.clamp(MIN_TTL_MS, MAX_TTL_MS);
        let armed = ArmedState {
            role: request.role,
            roll_id: request.roll_id,
            peer_box: request.peer_box,
            peer_boot_id: request.peer_boot_id,
            peer_public_key: request.peer_public_key,
            ttl_ms,
            expires_at: Instant::now() + Duration::from_millis(ttl_ms),
        };
        let snapshot = armed.clone();
        *self.armed.lock().unwrap() = Some(armed);
        Ok(snapshot)
    }

    /// Disarm: always succeeds, works even with the flag off.
    pub fn disarm(&self) {
        *self.armed.lock().unwrap() = None;
    }

    /// Current armed state, pruned by TTL.
    pub fn armed(&self) -> Option<ArmedState> {
        let mut guard = self.armed.lock().unwrap();
        if let Some(state) = guard.as_ref() {
            if Instant::now() >= state.expires_at {
                *guard = None;
                return None;
            }
        }
        guard.clone()
    }

    /// The rollId of the current arming, if any (not expired).
    pub fn armed_roll_id(&self) -> Option<String> {
        self.armed().map(|a| a.roll_id)
    }
}

// ---------------------------------------------------------------------------
// Route responses
// ---------------------------------------------------------------------------

/// `GET/POST /admin/resident-transfer/identity`
pub fn identity_response(state: &TransferState) -> Value {
    let armed = state.armed().map(|a| {
        json!({
            "role": a.role,
            "rollId": a.roll_id,
            "expiresAt": crate::accounts::now_ms() + a.expires_at.saturating_duration_since(Instant::now()).as_millis() as u64,
        })
    });
    json!({
        "publicKey": public_key_b64(),
        "bootId": crate::state::boot_id(),
        "armed": armed,
    })
}

/// `POST /admin/resident-transfer/arm` response
pub fn arm_response(armed: &ArmedState) -> Value {
    json!({
        "armed": {
            "role": armed.role,
            "rollId": armed.roll_id,
            "peerBox": armed.peer_box,
            "peerBootId": armed.peer_boot_id,
            "ttlMs": armed.ttl_ms,
            "expiresAt": crate::accounts::now_ms() + armed.expires_at.saturating_duration_since(Instant::now()).as_millis() as u64,
        },
        "bootId": crate::state::boot_id(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identity_is_stable_across_calls() {
        let a = public_key_b64();
        let b = public_key_b64();
        assert_eq!(a, b);
        assert!(!a.is_empty());
        // Decode succeeds and is 32 bytes (Ed25519 public key).
        let decoded = base64::engine::general_purpose::STANDARD.decode(a).unwrap();
        assert_eq!(decoded.len(), 32);
    }

    #[test]
    fn arm_disarm_cycle() {
        let state = TransferState::new(true);
        assert!(state.armed().is_none());

        let armed = state
            .arm(ArmRequest {
                role: Role::Source,
                roll_id: "roll-001".into(),
                peer_box: "box-b".into(),
                peer_boot_id: "boot-b".into(),
                peer_public_key: "AAAA".into(),
                ttl_ms: 60_000,
            })
            .unwrap();
        assert_eq!(armed.role, Role::Source);
        assert_eq!(armed.roll_id, "roll-001");
        assert!(state.armed().is_some());

        state.disarm();
        assert!(state.armed().is_none());
    }

    #[test]
    fn arm_replaces_on_different_roll_id() {
        let state = TransferState::new(true);
        state
            .arm(ArmRequest {
                role: Role::Source,
                roll_id: "roll-001".into(),
                peer_box: "box-b".into(),
                peer_boot_id: "boot-b".into(),
                peer_public_key: "AAAA".into(),
                ttl_ms: 60_000,
            })
            .unwrap();

        let armed = state
            .arm(ArmRequest {
                role: Role::Target,
                roll_id: "roll-002".into(),
                peer_box: "box-a".into(),
                peer_boot_id: "boot-a".into(),
                peer_public_key: "BBBB".into(),
                ttl_ms: 60_000,
            })
            .unwrap();
        assert_eq!(armed.roll_id, "roll-002");
        assert_eq!(state.armed().unwrap().roll_id, "roll-002");
    }

    #[test]
    fn arm_refused_when_disabled() {
        let state = TransferState::new(false);
        let err = state
            .arm(ArmRequest {
                role: Role::Source,
                roll_id: "roll-001".into(),
                peer_box: "box-b".into(),
                peer_boot_id: "boot-b".into(),
                peer_public_key: "AAAA".into(),
                ttl_ms: 60_000,
            })
            .unwrap_err();
        assert_eq!(err, "disabled");
    }

    #[test]
    fn disarm_works_when_disabled() {
        let state = TransferState::new(false);
        state.disarm(); // no panic
    }

    #[test]
    fn ttl_is_clamped() {
        let state = TransferState::new(true);
        let armed = state
            .arm(ArmRequest {
                role: Role::Source,
                roll_id: "roll-001".into(),
                peer_box: "box-b".into(),
                peer_boot_id: "boot-b".into(),
                peer_public_key: "AAAA".into(),
                ttl_ms: 1, // below minimum
            })
            .unwrap();
        assert_eq!(armed.ttl_ms, MIN_TTL_MS);

        let armed = state
            .arm(ArmRequest {
                role: Role::Source,
                roll_id: "roll-002".into(),
                peer_box: "box-b".into(),
                peer_boot_id: "boot-b".into(),
                peer_public_key: "AAAA".into(),
                ttl_ms: 999_999_999, // above maximum
            })
            .unwrap();
        assert_eq!(armed.ttl_ms, MAX_TTL_MS);
    }

    #[test]
    fn identity_response_shape() {
        let state = TransferState::new(true);
        let resp = identity_response(&state);
        assert!(resp["publicKey"].is_string());
        assert!(resp["bootId"].is_string());
        assert!(resp["armed"].is_null());

        state
            .arm(ArmRequest {
                role: Role::Source,
                roll_id: "roll-001".into(),
                peer_box: "box-b".into(),
                peer_boot_id: "boot-b".into(),
                peer_public_key: "AAAA".into(),
                ttl_ms: 60_000,
            })
            .unwrap();
        let resp = identity_response(&state);
        assert_eq!(resp["armed"]["role"], "source");
        assert_eq!(resp["armed"]["rollId"], "roll-001");
        assert!(resp["armed"]["expiresAt"].is_number());
    }

    #[test]
    fn arm_validation_rejects_empty_fields() {
        let state = TransferState::new(true);
        assert_eq!(
            state
                .arm(ArmRequest {
                    role: Role::Source,
                    roll_id: "".into(),
                    peer_box: "box".into(),
                    peer_boot_id: "boot".into(),
                    peer_public_key: "key".into(),
                    ttl_ms: 60_000,
                })
                .unwrap_err(),
            "invalid-roll-id"
        );
        assert_eq!(
            state
                .arm(ArmRequest {
                    role: Role::Source,
                    roll_id: "roll".into(),
                    peer_box: "".into(),
                    peer_boot_id: "boot".into(),
                    peer_public_key: "key".into(),
                    ttl_ms: 60_000,
                })
                .unwrap_err(),
            "invalid-peer-box"
        );
    }
}
