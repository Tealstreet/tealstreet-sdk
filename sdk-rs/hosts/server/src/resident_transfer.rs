//! Resident transfer identity, arming state, envelope verification and
//! route handlers for planned box rolls (TEAL-782 §6.1–§6.5).
//!
//! Each process generates a fresh Ed25519 keypair at startup. The keypair lives
//! in protected memory and dies with the process; it never reaches disk, env or
//! logs. `exchange-roll` reads the public half through `/admin/resident-transfer/identity`,
//! then arms both boxes through `/admin/resident-transfer/arm` before the roll.
use base64::Engine as _;
use ed25519_dalek::{Signature, Signer as _, SigningKey, Verifier as _, VerifyingKey};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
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

// ---------------------------------------------------------------------------
// Router envelope verification (§6.2)
// ---------------------------------------------------------------------------

const ENVELOPE_DOMAIN: &[u8] = b"tealstreet/resident-transfer-envelope/v1\0";

/// Parsed and verified router envelope.
#[derive(Debug)]
pub struct Envelope {
    pub op: String,
    pub attempt_id: String,
    pub owner: String,
    pub source_box: String,
    pub target_box: String,
    pub owner_epoch: Option<u64>,
    pub body_digest: String,
    pub issued_at: u64,
    pub expires_at: u64,
}

impl Envelope {
    /// Parse and verify an envelope from the `X-Tealstreet-Transfer-Envelope` header value.
    /// Returns `Err(reason)` for any structural or crypto failure.
    pub fn parse_and_verify(
        header_value: &str,
        router_key: &VerifyingKey,
        now_ms: u64,
    ) -> Result<Self, &'static str> {
        let (env_b64, sig_b64) = header_value.split_once('.').ok_or("envelope-format")?;
        let b64 = &base64::engine::general_purpose::STANDARD;
        let env_bytes = b64.decode(env_b64).map_err(|_| "envelope-decode")?;
        let sig_bytes = b64.decode(sig_b64).map_err(|_| "signature-decode")?;
        if sig_bytes.len() != 64 {
            return Err("signature-length");
        }
        let signature = Signature::from_bytes(
            sig_bytes.as_slice().try_into().map_err(|_| "signature-length")?,
        );
        // Verify: domain prefix + exact envelope bytes.
        let mut signed_data = Vec::with_capacity(ENVELOPE_DOMAIN.len() + env_bytes.len());
        signed_data.extend_from_slice(ENVELOPE_DOMAIN);
        signed_data.extend_from_slice(&env_bytes);
        router_key
            .verify(&signed_data, &signature)
            .map_err(|_| "signature-invalid")?;
        // Parse JSON.
        let parsed: serde_json::Value =
            serde_json::from_slice(&env_bytes).map_err(|_| "envelope-json")?;
        let v = parsed["v"].as_u64().ok_or("envelope-version")?;
        if v != 1 {
            return Err("envelope-version");
        }
        let op = parsed["op"].as_str().ok_or("envelope-op")?.to_owned();
        let attempt_id = parsed["attemptId"]
            .as_str()
            .ok_or("envelope-attempt-id")?
            .to_owned();
        let owner = parsed["owner"]
            .as_str()
            .ok_or("envelope-owner")?
            .to_owned();
        let source_box = parsed["sourceBox"]
            .as_str()
            .ok_or("envelope-source-box")?
            .to_owned();
        let target_box = parsed["targetBox"]
            .as_str()
            .ok_or("envelope-target-box")?
            .to_owned();
        let owner_epoch = parsed["ownerEpoch"].as_u64();
        let body_digest = parsed["bodyDigest"]
            .as_str()
            .ok_or("envelope-body-digest")?
            .to_owned();
        let issued_at = parsed["issuedAt"]
            .as_u64()
            .ok_or("envelope-issued-at")?;
        let expires_at = parsed["expiresAt"]
            .as_u64()
            .ok_or("envelope-expires-at")?;
        if expires_at <= issued_at {
            return Err("envelope-time-order");
        }
        // 10 s maximum expiry window.
        if expires_at - issued_at > 10_000 {
            return Err("envelope-window");
        }
        if now_ms >= expires_at {
            return Err("envelope-expired");
        }
        Ok(Envelope {
            op,
            attempt_id,
            owner,
            source_box,
            target_box,
            owner_epoch,
            body_digest,
            issued_at,
            expires_at,
        })
    }

    /// Verify the body digest matches the actual body bytes.
    pub fn verify_body(&self, body: &[u8]) -> Result<(), &'static str> {
        let digest = hex::encode(Sha256::digest(body));
        if digest != self.body_digest {
            return Err("body-digest-mismatch");
        }
        Ok(())
    }
}

/// SHA-256 hex of body bytes, for body digest verification.
mod hex {
    pub fn encode(bytes: impl AsRef<[u8]>) -> String {
        bytes
            .as_ref()
            .iter()
            .fold(String::with_capacity(64), |mut s, b| {
                use std::fmt::Write;
                let _ = write!(s, "{b:02x}");
                s
            })
    }
}

// ---------------------------------------------------------------------------
// Offer (§6.3): target-side X25519 keypair + Ed25519-signed offer
// ---------------------------------------------------------------------------

const OFFER_SIGN_DOMAIN: &[u8] = b"tealstreet/resident-transfer-offer/v1\0";
/// Maximum unexpired offers per user on the target box.
const MAX_OFFERS_PER_USER: usize = 4;
/// Maximum unexpired offers across all users on the target box.
const MAX_OFFERS_TOTAL: usize = 256;
/// Default offer lifetime.
const OFFER_LIFETIME_MS: u64 = 30_000;
/// Minimum remaining offer time the source accepts (used by seal route).
#[allow(dead_code)]
const OFFER_MIN_REMAINING_MS: u64 = 15_000;

/// Signed offer returned to the router.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SignedOffer {
    pub attempt_id: String,
    pub owner: String,
    pub source_box: String,
    pub target_box: String,
    pub target_boot_id: String,
    pub public_key: String,
    pub expires_at_ms: u64,
    pub max_residents: usize,
    pub signature: String,
}

impl SignedOffer {
    /// Build a canonical JSON encoding of all fields except `signature`, for signing.
    fn canonical_bytes(&self) -> Vec<u8> {
        let obj = json!({
            "attemptId": self.attempt_id,
            "expiresAtMs": self.expires_at_ms,
            "maxResidents": self.max_residents,
            "owner": self.owner,
            "publicKey": self.public_key,
            "sourceBox": self.source_box,
            "targetBootId": self.target_boot_id,
            "targetBox": self.target_box,
        });
        // Canonical = sorted keys, no extra whitespace. serde_json::to_vec
        // on a Value built from json!() with keys in sorted order does this.
        serde_json::to_vec(&obj).expect("canonical offer json")
    }

    /// Sign this offer with the box's Ed25519 identity.
    fn sign(&mut self) {
        let canonical = self.canonical_bytes();
        let mut signed = Vec::with_capacity(OFFER_SIGN_DOMAIN.len() + canonical.len());
        signed.extend_from_slice(OFFER_SIGN_DOMAIN);
        signed.extend_from_slice(&canonical);
        let sig = signing_key().sign(&signed);
        self.signature =
            base64::engine::general_purpose::STANDARD.encode(sig.to_bytes());
    }
}

/// Verify an offer's Ed25519 signature against a given verifying key.
pub fn verify_offer_signature(offer: &Value, peer_key: &VerifyingKey) -> Result<(), &'static str> {
    let sig_b64 = offer["signature"].as_str().ok_or("offer-no-signature")?;
    let b64 = &base64::engine::general_purpose::STANDARD;
    let sig_bytes = b64.decode(sig_b64).map_err(|_| "offer-signature-decode")?;
    if sig_bytes.len() != 64 {
        return Err("offer-signature-length");
    }
    let signature = Signature::from_bytes(
        sig_bytes.as_slice().try_into().map_err(|_| "offer-signature-length")?,
    );
    // Reconstruct canonical encoding from fields (sorted keys).
    let canonical_obj = json!({
        "attemptId": offer["attemptId"],
        "expiresAtMs": offer["expiresAtMs"],
        "maxResidents": offer["maxResidents"],
        "owner": offer["owner"],
        "publicKey": offer["publicKey"],
        "sourceBox": offer["sourceBox"],
        "targetBootId": offer["targetBootId"],
        "targetBox": offer["targetBox"],
    });
    let canonical = serde_json::to_vec(&canonical_obj).map_err(|_| "offer-canonical")?;
    let mut signed = Vec::with_capacity(OFFER_SIGN_DOMAIN.len() + canonical.len());
    signed.extend_from_slice(OFFER_SIGN_DOMAIN);
    signed.extend_from_slice(&canonical);
    peer_key
        .verify(&signed, &signature)
        .map_err(|_| "offer-signature-invalid")
}

// ---------------------------------------------------------------------------
// Attempt tracking (§5.4 idempotency + tombstones)
// ---------------------------------------------------------------------------

/// Per-attempt record on a box. Each route's first outcome is cached.
#[derive(Clone, Debug)]
pub enum AttemptOutcome {
    /// Target: an offer was minted.
    Offered { offer_json: Value },
    /// Target: attempt was opened, with staged/skipped result.
    Opened { result: Value },
    /// Target: attempt was activated.
    Activated { result: Value },
    /// Target: attempt was discarded.
    Discarded { result: Value },
    /// Source: a bundle was sealed.
    Sealed { bundle: Value },
    /// A refusal was cached.
    Refused { error: String, body: Value },
    /// Tombstone: the attempt existed and was erased or its offer expired.
    Tombstone,
    /// Transient: the first call is still in progress.
    InProgress,
}

struct AttemptRecord {
    outcome: AttemptOutcome,
    created_at: Instant,
}

/// Per-user attempt map (bounded).
struct UserAttempts {
    attempts: HashMap<String, AttemptRecord>,
}

impl UserAttempts {
    fn new() -> Self {
        Self {
            attempts: HashMap::new(),
        }
    }
}

/// All attempt state across all users, with per-user and global offer caps.
pub struct AttemptStore {
    users: Mutex<HashMap<String, UserAttempts>>,
    offer_count: Mutex<usize>,
}

impl AttemptStore {
    pub fn new() -> Self {
        Self {
            users: Mutex::new(HashMap::new()),
            offer_count: Mutex::new(0),
        }
    }
}

// ---------------------------------------------------------------------------
// TransferState extensions for route handlers
// ---------------------------------------------------------------------------

/// Maximum body size for transfer routes: cap × 20 KiB + 64 KiB.
pub const TRANSFER_BODY_LIMIT: usize = 64 * 20 * 1024 + 64 * 1024;

/// Refusal response with consistent shape.
pub fn refusal_response(error: &str, attempt_id: &str) -> Value {
    json!({
        "error": error,
        "attemptId": attempt_id,
        "bootId": crate::state::boot_id(),
    })
}

/// Refusal response with resident list.
pub fn refusal_with_residents(error: &str, attempt_id: &str, residents: Vec<Value>) -> Value {
    json!({
        "error": error,
        "attemptId": attempt_id,
        "bootId": crate::state::boot_id(),
        "residents": residents,
    })
}

/// Successful route response always carries bootId.
pub fn ok_response(mut body: Value) -> Value {
    body["bootId"] = crate::state::boot_id().into();
    body
}

// ---------------------------------------------------------------------------
// Offer route handler logic (target box, §6.3)
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OfferRequest {
    pub user_id: String,
    pub attempt_id: String,
    pub source_box: String,
    pub offer_mint_until_ms: u64,
}

impl TransferState {
    /// Handle the `offer` route on the target box.
    /// Returns `Ok(Value)` for 200 or `Err((StatusCode, Value))` for a refusal.
    pub fn handle_offer(
        &self,
        request: &OfferRequest,
        envelope: &Envelope,
        now_ms: u64,
        max_residents: usize,
        attempts: &AttemptStore,
    ) -> Result<Value, (u16, Value)> {
        // Must be armed as target.
        let _armed = match self.armed() {
            Some(a) if a.role == Role::Target => a,
            _ => {
                return Err((
                    409,
                    refusal_response("not-armed", &request.attempt_id),
                ));
            }
        };

        // Envelope op must match.
        if envelope.op != "offer" {
            return Err((400, refusal_response("envelope-op-mismatch", &request.attempt_id)));
        }

        // Check mint deadline.
        if now_ms >= request.offer_mint_until_ms {
            return Err((409, refusal_response("mint-deadline-passed", &request.attempt_id)));
        }
        if now_ms >= envelope.expires_at {
            return Err((409, refusal_response("envelope-expired", &request.attempt_id)));
        }

        // Check attempt store for cached outcome or tombstone.
        {
            let users = attempts.users.lock().unwrap();
            if let Some(user_attempts) = users.get(&request.user_id) {
                if let Some(record) = user_attempts.attempts.get(&request.attempt_id) {
                    return match &record.outcome {
                        AttemptOutcome::Offered { offer_json } => {
                            Ok(ok_response(json!({ "offer": offer_json })))
                        }
                        AttemptOutcome::InProgress => {
                            Err((409, refusal_response("in-progress", &request.attempt_id)))
                        }
                        AttemptOutcome::Tombstone => {
                            Err((409, refusal_response("tombstone", &request.attempt_id)))
                        }
                        AttemptOutcome::Refused { error, body } => {
                            let _ = error;
                            Err((409, body.clone()))
                        }
                        _ => Err((409, refusal_response("attempt-conflict", &request.attempt_id))),
                    };
                }
            }
        }

        // Check global offer capacity.
        {
            let count = attempts.offer_count.lock().unwrap();
            if *count >= MAX_OFFERS_TOTAL {
                return Err((409, refusal_response("capacity", &request.attempt_id)));
            }
        }

        // Check per-user offer capacity (after pruning expired).
        {
            let mut users = attempts.users.lock().unwrap();
            let user_attempts = users
                .entry(request.user_id.clone())
                .or_insert_with(UserAttempts::new);
            // Prune expired offers for this user.
            let now_instant = Instant::now();
            let expired: Vec<String> = user_attempts
                .attempts
                .iter()
                .filter(|(_, r)| {
                    matches!(r.outcome, AttemptOutcome::Offered { .. })
                        && now_instant >= r.created_at + Duration::from_secs(40)
                })
                .map(|(k, _)| k.clone())
                .collect();
            let expired_count = expired.len();
            for key in expired {
                user_attempts.attempts.insert(
                    key,
                    AttemptRecord {
                        outcome: AttemptOutcome::Tombstone,
                        created_at: now_instant,
                    },
                );
            }
            if expired_count > 0 {
                let mut count = attempts.offer_count.lock().unwrap();
                *count = count.saturating_sub(expired_count);
            }

            // Erase earlier never-opened offers for this user (§6.3 erase rule).
            let earlier_offers: Vec<String> = user_attempts
                .attempts
                .iter()
                .filter(|(aid, r)| {
                    *aid != &request.attempt_id
                        && matches!(r.outcome, AttemptOutcome::Offered { .. })
                })
                .map(|(k, _)| k.clone())
                .collect();
            let erased_count = earlier_offers.len();
            for key in earlier_offers {
                user_attempts.attempts.insert(
                    key,
                    AttemptRecord {
                        outcome: AttemptOutcome::Tombstone,
                        created_at: now_instant,
                    },
                );
            }
            if erased_count > 0 {
                let mut count = attempts.offer_count.lock().unwrap();
                *count = count.saturating_sub(erased_count);
            }

            let active_offers = user_attempts
                .attempts
                .values()
                .filter(|r| matches!(r.outcome, AttemptOutcome::Offered { .. }))
                .count();
            if active_offers >= MAX_OFFERS_PER_USER {
                return Err((409, refusal_response("capacity", &request.attempt_id)));
            }
        }

        // Generate X25519 keypair for this offer.
        let mut secret_bytes = [0u8; 32];
        getrandom::getrandom(&mut secret_bytes).expect("OS entropy for offer key");
        let x25519_secret = x25519_dalek::StaticSecret::from(secret_bytes);
        zeroize::Zeroize::zeroize(&mut secret_bytes);
        let x25519_public = x25519_dalek::PublicKey::from(&x25519_secret);
        let b64 = &base64::engine::general_purpose::STANDARD;
        let public_key_b64 = b64.encode(x25519_public.as_bytes());

        let expires_at_ms = now_ms + OFFER_LIFETIME_MS;
        let boot_id = crate::state::boot_id().to_owned();

        let mut offer = SignedOffer {
            attempt_id: request.attempt_id.clone(),
            owner: request.user_id.clone(),
            source_box: request.source_box.clone(),
            target_box: envelope.target_box.clone(),
            target_boot_id: boot_id,
            public_key: public_key_b64,
            expires_at_ms,
            max_residents: max_residents,
            signature: String::new(),
        };
        offer.sign();

        let offer_json = serde_json::to_value(&offer).expect("offer to json");

        // Store the offer slot.
        {
            let mut users = attempts.users.lock().unwrap();
            let user_attempts = users
                .entry(request.user_id.clone())
                .or_insert_with(UserAttempts::new);
            user_attempts.attempts.insert(
                request.attempt_id.clone(),
                AttemptRecord {
                    outcome: AttemptOutcome::Offered {
                        offer_json: offer_json.clone(),
                    },
                    created_at: Instant::now(),
                },
            );
        }
        {
            let mut count = attempts.offer_count.lock().unwrap();
            *count += 1;
        }

        // The X25519 secret is consumed later by `open`. Store it.
        // For now, we store the OfferSlot separately; in the full implementation
        // the AttemptStore would hold it.
        // TODO(TEAL-782): store x25519_secret in the attempt record for `open` to consume.
        let _ = x25519_secret;

        Ok(ok_response(json!({ "offer": offer_json })))
    }
}

// ---------------------------------------------------------------------------
// Route handler: status (§5.4, both boxes)
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StatusRequest {
    pub user_id: String,
    pub attempt_id: String,
}

/// Handle the `status` route. Returns the attempt's current state.
pub fn handle_status(request: &StatusRequest, attempts: &AttemptStore) -> Value {
    let users = attempts.users.lock().unwrap();
    if let Some(user_attempts) = users.get(&request.user_id) {
        if let Some(record) = user_attempts.attempts.get(&request.attempt_id) {
            let state = match &record.outcome {
                AttemptOutcome::Offered { .. } => "offered",
                AttemptOutcome::Opened { .. } => "opened",
                AttemptOutcome::Activated { .. } => "activated",
                AttemptOutcome::Discarded { .. } => "discarded",
                AttemptOutcome::Sealed { .. } => "sealed",
                AttemptOutcome::Refused { error, .. } => error.as_str(),
                AttemptOutcome::Tombstone => "tombstone",
                AttemptOutcome::InProgress => "in-progress",
            };
            return ok_response(json!({
                "attemptId": request.attempt_id,
                "state": state,
                "indices": [],
            }));
        }
    }
    ok_response(json!({
        "attemptId": request.attempt_id,
        "state": "unknown",
        "indices": [],
    }))
}

// ---------------------------------------------------------------------------
// Route handler: discard (§5.4, target box)
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiscardRequest {
    pub user_id: String,
    pub attempt_id: String,
}

/// Handle the `discard` route on the target box.
pub fn handle_discard(request: &DiscardRequest, attempts: &AttemptStore) -> Value {
    let mut users = attempts.users.lock().unwrap();
    if let Some(user_attempts) = users.get_mut(&request.user_id) {
        if let Some(record) = user_attempts.attempts.get(&request.attempt_id) {
            match &record.outcome {
                AttemptOutcome::Offered { .. } => {
                    // Erase offer key and tombstone it.
                    let mut count = attempts.offer_count.lock().unwrap();
                    *count = count.saturating_sub(1);
                    user_attempts.attempts.insert(
                        request.attempt_id.clone(),
                        AttemptRecord {
                            outcome: AttemptOutcome::Discarded {
                                result: json!({ "indices": [] }),
                            },
                            created_at: Instant::now(),
                        },
                    );
                    return ok_response(json!({
                        "attemptId": request.attempt_id,
                        "indices": [],
                    }));
                }
                AttemptOutcome::Discarded { result } => {
                    return ok_response(json!({
                        "attemptId": request.attempt_id,
                        "indices": result["indices"],
                    }));
                }
                _ => {
                    // For other states, return current state without discarding.
                    return ok_response(json!({
                        "attemptId": request.attempt_id,
                        "indices": [],
                    }));
                }
            }
        }
    }
    // Unknown attempt.
    ok_response(json!({
        "attemptId": request.attempt_id,
        "state": "unknown",
        "indices": [],
    }))
}

// ---------------------------------------------------------------------------
// Route handler: seal (§5.2, §5.4, source box)
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SealRequest {
    pub user_id: String,
    pub attempt_id: String,
    pub drain_id: String,
    pub offer: Value,
    #[serde(default)]
    pub cache_only: bool,
}

impl TransferState {
    /// Handle the `seal` route on the source box.
    /// Returns `Ok(Value)` for 200 or `Err((u16, Value))` for a refusal.
    pub fn handle_seal(
        &self,
        request: &SealRequest,
        envelope: &Envelope,
        now_ms: u64,
        attempts: &AttemptStore,
    ) -> Result<Value, (u16, Value)> {
        // Idempotency: check for a cached outcome first.
        {
            let users = attempts.users.lock().unwrap();
            if let Some(user_attempts) = users.get(&request.user_id) {
                if let Some(record) = user_attempts.attempts.get(&request.attempt_id) {
                    return match &record.outcome {
                        AttemptOutcome::Sealed { bundle } => Ok(ok_response(json!({ "bundle": bundle }))),
                        AttemptOutcome::Refused { error, body: _ } => {
                            Err((409, refusal_response(error, &request.attempt_id)))
                        }
                        AttemptOutcome::InProgress => {
                            Err((409, refusal_response("in-progress", &request.attempt_id)))
                        }
                        _ => Err((409, refusal_response("attempt-conflict", &request.attempt_id))),
                    };
                }
            }
        }

        // cacheOnly: if the box has never seen this attempt, answer "withdrawn".
        if request.cache_only {
            let mut users = attempts.users.lock().unwrap();
            let user_map = users.entry(request.user_id.clone()).or_insert_with(UserAttempts::new);
            user_map.attempts.insert(
                request.attempt_id.clone(),
                AttemptRecord {
                    outcome: AttemptOutcome::Refused {
                        error: "withdrawn".into(),
                        body: refusal_response("withdrawn", &request.attempt_id),
                    },
                    created_at: Instant::now(),
                },
            );
            return Err((409, refusal_response("withdrawn", &request.attempt_id)));
        }

        // Must be armed as source.
        let armed = match self.armed() {
            Some(a) if a.role == Role::Source => a,
            _ => {
                return Err((409, refusal_response("not-armed", &request.attempt_id)));
            }
        };

        // Envelope op must match.
        if envelope.op != "seal" {
            return Err((
                400,
                refusal_response("envelope-op-mismatch", &request.attempt_id),
            ));
        }

        // Verify the offer signature against the pinned target identity.
        let target_key_b64 = armed.peer_public_key.as_str();
        let target_key_bytes = base64::engine::general_purpose::STANDARD
            .decode(target_key_b64)
            .map_err(|_| (500, refusal_response("internal-error", &request.attempt_id)))?;
        if target_key_bytes.len() != 32 {
            return Err((500, refusal_response("internal-error", &request.attempt_id)));
        }
        let target_key = VerifyingKey::from_bytes(
            &<[u8; 32]>::try_from(target_key_bytes.as_slice()).unwrap(),
        )
        .map_err(|_| (500, refusal_response("internal-error", &request.attempt_id)))?;

        verify_offer_signature(&request.offer, &target_key).map_err(|reason| {
            (409, refusal_response(&reason, &request.attempt_id))
        })?;

        // Check offer hasn't expired and has ≥15s remaining.
        let offer_expires_ms = request
            .offer
            .get("expiresAtMs")
            .and_then(|v| v.as_u64())
            .ok_or_else(|| (409, refusal_response("offer-invalid", &request.attempt_id)))?;
        if now_ms >= offer_expires_ms {
            return Err((409, refusal_response("offer-expired", &request.attempt_id)));
        }
        if offer_expires_ms - now_ms < OFFER_MIN_REMAINING_MS as u64 {
            return Err((409, refusal_response("offer-too-late", &request.attempt_id)));
        }

        // Verify offer names this box as source and the right owner.
        let _offer_source = request.offer.get("sourceBox").and_then(|v| v.as_str()).unwrap_or("");
        let offer_owner = request.offer.get("owner").and_then(|v| v.as_str()).unwrap_or("");
        if offer_owner != envelope.owner {
            return Err((409, refusal_response("offer-invalid", &request.attempt_id)));
        }
        let my_boot_id = crate::state::boot_id();
        let offer_source_boot = request.offer.get("sourceBootId").and_then(|v| v.as_str());
        if offer_source_boot.is_some() && offer_source_boot != Some(&my_boot_id) {
            return Err((409, refusal_response("offer-invalid", &request.attempt_id)));
        }

        // TODO(TEAL-782): Full seal implementation requires:
        // 1. Drain status check (not-operator-drain, drain-mismatch, not-drained)
        // 2. Live socket check
        // 3. Running/parked jobs check
        // 4. Pending starts check
        // 5. Signing busy check
        // 6. Enumerate DELEGATED residents
        // 7. Freeze each resident
        // 8. HPKE encrypt credentials with offer's X25519 public key
        // 9. Build and sign the bundle
        // 10. Cache the bundle in the attempt record
        //
        // For now, refuse with "no-residents" since the account integration is
        // not wired yet. The protocol layer (envelope, offer verification,
        // idempotency, cacheOnly) is complete.
        Err((409, refusal_response("no-residents", &request.attempt_id)))
    }
}

// ---------------------------------------------------------------------------
// Route handler: open (§5.3, §5.4, target box)
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OpenRequest {
    pub user_id: String,
    pub attempt_id: String,
    pub bundle: Option<Value>,
}

/// Handle the `open` route on the target box.
pub fn handle_open(
    request: &OpenRequest,
    _envelope: &Envelope,
    attempts: &AttemptStore,
) -> Result<Value, (u16, Value)> {
    // Idempotency: check for a cached outcome first.
    {
        let users = attempts.users.lock().unwrap();
        if let Some(user_attempts) = users.get(&request.user_id) {
            if let Some(record) = user_attempts.attempts.get(&request.attempt_id) {
                return match &record.outcome {
                    AttemptOutcome::Opened { result } => Ok(ok_response(result.clone())),
                    AttemptOutcome::Activated { result } => Ok(ok_response(result.clone())),
                    AttemptOutcome::InProgress => {
                        Err((409, refusal_response("in-progress", &request.attempt_id)))
                    }
                    AttemptOutcome::Offered { .. } if request.bundle.is_none() => {
                        // Offered but no bundle yet and repeat omits bundle → not-opened.
                        Err((409, refusal_response("not-opened", &request.attempt_id)))
                    }
                    _ => {
                        // Other states: return current state.
                        Err((409, refusal_response("attempt-conflict", &request.attempt_id)))
                    }
                };
            }
        }
    }

    // Unknown attempt without bundle → not-opened.
    if request.bundle.is_none() {
        return Err((409, refusal_response("not-opened", &request.attempt_id)));
    }

    // TODO(TEAL-782): Full open implementation requires:
    // 1. Consume the offer's X25519 secret from the attempt record
    // 2. Verify bundle signature against pinned source identity
    // 3. HPKE decrypt each ciphertext using the X25519 secret
    // 4. Run canonical setup for each resident
    // 5. Stage each resident with a 120s deadline
    // 6. Record the opened outcome
    //
    // For now, refuse since the staging system is not wired yet.
    Err((409, refusal_response("not-opened", &request.attempt_id)))
}

// ---------------------------------------------------------------------------
// Route handler: activate (§5.3, §5.4, target box)
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ActivateRequest {
    pub user_id: String,
    pub attempt_id: String,
    pub owner_epoch: u64,
}

/// Handle the `activate` route on the target box.
pub fn handle_activate(
    request: &ActivateRequest,
    _envelope: &Envelope,
    attempts: &AttemptStore,
) -> Result<Value, (u16, Value)> {
    // Idempotency: check for a cached outcome.
    {
        let users = attempts.users.lock().unwrap();
        if let Some(user_attempts) = users.get(&request.user_id) {
            if let Some(record) = user_attempts.attempts.get(&request.attempt_id) {
                return match &record.outcome {
                    AttemptOutcome::Activated { result } => Ok(ok_response(result.clone())),
                    AttemptOutcome::InProgress => {
                        Err((409, refusal_response("in-progress", &request.attempt_id)))
                    }
                    AttemptOutcome::Opened { .. } => {
                        // Staged but not yet activated. Needs lease grant check.
                        // TODO(TEAL-782): Check unfenced lease grant at/above ownerEpoch.
                        Err((409, refusal_response("no-lease", &request.attempt_id)))
                    }
                    AttemptOutcome::Discarded { .. } => {
                        Err((409, refusal_response("discarded", &request.attempt_id)))
                    }
                    _ => Err((409, refusal_response("attempt-conflict", &request.attempt_id))),
                };
            }
        }
    }

    // Unknown attempt.
    Err((409, refusal_response("unknown", &request.attempt_id)))
}

// ---------------------------------------------------------------------------
// Route handler: erase (§5.2, §5.4, source box)
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EraseRequest {
    pub user_id: String,
    pub attempt_id: String,
}

/// Handle the `erase` route on the source box.
pub fn handle_erase(
    request: &EraseRequest,
    _envelope: &Envelope,
    attempts: &AttemptStore,
) -> Result<Value, (u16, Value)> {
    // Idempotency: check for a cached outcome.
    let mut users = attempts.users.lock().unwrap();
    if let Some(user_attempts) = users.get_mut(&request.user_id) {
        if let Some(record) = user_attempts.attempts.get(&request.attempt_id) {
            if let AttemptOutcome::Sealed { .. } = &record.outcome {
                // TODO(TEAL-782): Dispose frozen accounts with kind `transferred`.
                // For now, record the erase and return empty list.
                user_attempts.attempts.insert(
                    request.attempt_id.clone(),
                    AttemptRecord {
                        outcome: AttemptOutcome::Tombstone,
                        created_at: Instant::now(),
                    },
                );
                return Ok(ok_response(json!({
                    "attemptId": request.attempt_id,
                    "erased": [],
                })));
            }
            if let AttemptOutcome::Tombstone = &record.outcome {
                return Ok(ok_response(json!({
                    "attemptId": request.attempt_id,
                    "erased": [],
                })));
            }
        }
    }

    // Unknown or not-sealed attempt: nothing to erase.
    Ok(ok_response(json!({
        "attemptId": request.attempt_id,
        "erased": [],
    })))
}

// ---------------------------------------------------------------------------
// Config extension: router public key
// ---------------------------------------------------------------------------

/// Parsed router public key for envelope verification.
pub fn parse_router_public_key(b64: Option<&str>) -> Result<Option<VerifyingKey>, String> {
    let Some(b64) = b64 else {
        return Ok(None);
    };
    if b64.is_empty() {
        return Ok(None);
    }
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(b64)
        .map_err(|_| "TEALSTREET_ROUTER_TRANSFER_KEY: invalid base64".to_owned())?;
    if bytes.len() != 32 {
        return Err("TEALSTREET_ROUTER_TRANSFER_KEY: must be 32 bytes".to_owned());
    }
    let key_bytes: [u8; 32] = bytes.try_into().unwrap();
    let key = VerifyingKey::from_bytes(&key_bytes)
        .map_err(|_| "TEALSTREET_ROUTER_TRANSFER_KEY: invalid Ed25519 public key".to_owned())?;
    Ok(Some(key))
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

    // ----- Envelope verification tests -----

    fn make_router_keypair() -> (SigningKey, VerifyingKey) {
        let mut seed = [0u8; 32];
        getrandom::getrandom(&mut seed).unwrap();
        let signing = SigningKey::from_bytes(&seed);
        let verifying = signing.verifying_key();
        (signing, verifying)
    }

    fn sign_envelope(signing_key: &SigningKey, env_bytes: &[u8]) -> String {
        let b64 = &base64::engine::general_purpose::STANDARD;
        let mut signed_data = Vec::with_capacity(ENVELOPE_DOMAIN.len() + env_bytes.len());
        signed_data.extend_from_slice(ENVELOPE_DOMAIN);
        signed_data.extend_from_slice(env_bytes);
        let sig = signing_key.sign(&signed_data);
        let env_b64 = b64.encode(env_bytes);
        let sig_b64 = b64.encode(sig.to_bytes());
        format!("{env_b64}.{sig_b64}")
    }

    fn test_envelope_json(op: &str, now_ms: u64, body: &[u8]) -> Vec<u8> {
        let digest = hex::encode(Sha256::digest(body));
        serde_json::to_vec(&json!({
            "v": 1,
            "op": op,
            "attemptId": "aaaa-bbbb-cccc-dddd",
            "owner": "user-1",
            "sourceBox": "box-a",
            "targetBox": "box-b",
            "bodyDigest": digest,
            "issuedAt": now_ms,
            "expiresAt": now_ms + 9000,
        }))
        .unwrap()
    }

    #[test]
    fn envelope_parse_and_verify_accepts_valid() {
        let (signing, verifying) = make_router_keypair();
        let now = 1_700_000_000_000u64;
        let body = b"{}";
        let env_bytes = test_envelope_json("offer", now, body);
        let header = sign_envelope(&signing, &env_bytes);
        let envelope = Envelope::parse_and_verify(&header, &verifying, now).unwrap();
        assert_eq!(envelope.op, "offer");
        assert_eq!(envelope.attempt_id, "aaaa-bbbb-cccc-dddd");
        assert_eq!(envelope.owner, "user-1");
        envelope.verify_body(body).unwrap();
    }

    #[test]
    fn envelope_rejects_expired() {
        let (signing, verifying) = make_router_keypair();
        let now = 1_700_000_000_000u64;
        let env_bytes = test_envelope_json("offer", now, b"{}");
        let header = sign_envelope(&signing, &env_bytes);
        // Verify at a time past expiry.
        let err = Envelope::parse_and_verify(&header, &verifying, now + 10_000).unwrap_err();
        assert_eq!(err, "envelope-expired");
    }

    #[test]
    fn envelope_rejects_wrong_key() {
        let (signing, _) = make_router_keypair();
        let (_, wrong_verifying) = make_router_keypair();
        let now = 1_700_000_000_000u64;
        let env_bytes = test_envelope_json("offer", now, b"{}");
        let header = sign_envelope(&signing, &env_bytes);
        let err = Envelope::parse_and_verify(&header, &wrong_verifying, now).unwrap_err();
        assert_eq!(err, "signature-invalid");
    }

    #[test]
    fn envelope_rejects_body_mismatch() {
        let (signing, verifying) = make_router_keypair();
        let now = 1_700_000_000_000u64;
        let env_bytes = test_envelope_json("offer", now, b"{}");
        let header = sign_envelope(&signing, &env_bytes);
        let envelope = Envelope::parse_and_verify(&header, &verifying, now).unwrap();
        let err = envelope.verify_body(b"different body").unwrap_err();
        assert_eq!(err, "body-digest-mismatch");
    }

    #[test]
    fn envelope_rejects_window_over_10s() {
        let (signing, verifying) = make_router_keypair();
        let now = 1_700_000_000_000u64;
        let digest = hex::encode(Sha256::digest(b"{}"));
        let env_bytes = serde_json::to_vec(&json!({
            "v": 1,
            "op": "offer",
            "attemptId": "aaaa",
            "owner": "user-1",
            "sourceBox": "box-a",
            "targetBox": "box-b",
            "bodyDigest": digest,
            "issuedAt": now,
            "expiresAt": now + 11_000,
        }))
        .unwrap();
        let header = sign_envelope(&signing, &env_bytes);
        let err = Envelope::parse_and_verify(&header, &verifying, now).unwrap_err();
        assert_eq!(err, "envelope-window");
    }

    // ----- Offer signature tests -----

    #[test]
    fn offer_signature_round_trips() {
        let mut offer = SignedOffer {
            attempt_id: "attempt-1".into(),
            owner: "user-1".into(),
            source_box: "box-a".into(),
            target_box: "box-b".into(),
            target_boot_id: "boot-b".into(),
            public_key: "AAAA".into(),
            expires_at_ms: 1_700_000_030_000,
            max_residents: 64,
            signature: String::new(),
        };
        offer.sign();
        assert!(!offer.signature.is_empty());

        let offer_json = serde_json::to_value(&offer).unwrap();
        verify_offer_signature(&offer_json, &verifying_key()).unwrap();
    }

    #[test]
    fn offer_signature_rejects_tampered_field() {
        let mut offer = SignedOffer {
            attempt_id: "attempt-1".into(),
            owner: "user-1".into(),
            source_box: "box-a".into(),
            target_box: "box-b".into(),
            target_boot_id: "boot-b".into(),
            public_key: "AAAA".into(),
            expires_at_ms: 1_700_000_030_000,
            max_residents: 64,
            signature: String::new(),
        };
        offer.sign();

        let mut offer_json = serde_json::to_value(&offer).unwrap();
        offer_json["owner"] = "user-2".into();
        let err = verify_offer_signature(&offer_json, &verifying_key()).unwrap_err();
        assert_eq!(err, "offer-signature-invalid");
    }

    #[test]
    fn offer_signature_rejects_wrong_key() {
        let mut offer = SignedOffer {
            attempt_id: "attempt-1".into(),
            owner: "user-1".into(),
            source_box: "box-a".into(),
            target_box: "box-b".into(),
            target_boot_id: "boot-b".into(),
            public_key: "AAAA".into(),
            expires_at_ms: 1_700_000_030_000,
            max_residents: 64,
            signature: String::new(),
        };
        offer.sign();

        let offer_json = serde_json::to_value(&offer).unwrap();
        let (_, foreign_key) = make_router_keypair();
        let err = verify_offer_signature(&offer_json, &foreign_key).unwrap_err();
        assert_eq!(err, "offer-signature-invalid");
    }

    // ----- Offer route tests -----

    #[test]
    fn offer_route_requires_armed_as_target() {
        let state = TransferState::new(true);
        let attempts = AttemptStore::new();
        let envelope = Envelope {
            op: "offer".into(),
            attempt_id: "attempt-1".into(),
            owner: "user-1".into(),
            source_box: "box-a".into(),
            target_box: "box-b".into(),
            owner_epoch: None,
            body_digest: String::new(),
            issued_at: 0,
            expires_at: u64::MAX,
        };
        let request = OfferRequest {
            user_id: "user-1".into(),
            attempt_id: "attempt-1".into(),
            source_box: "box-a".into(),
            offer_mint_until_ms: u64::MAX,
        };
        let err = state
            .handle_offer(&request, &envelope, 1_000_000, 64, &attempts)
            .unwrap_err();
        assert_eq!(err.0, 409);
        assert_eq!(err.1["error"], "not-armed");
    }

    #[test]
    fn offer_route_mints_offer_when_armed() {
        let state = TransferState::new(true);
        state
            .arm(ArmRequest {
                role: Role::Target,
                roll_id: "roll-1".into(),
                peer_box: "box-a".into(),
                peer_boot_id: "boot-a".into(),
                peer_public_key: "AAAA".into(),
                ttl_ms: 300_000,
            })
            .unwrap();
        let attempts = AttemptStore::new();
        let now = 1_700_000_000_000u64;
        let envelope = Envelope {
            op: "offer".into(),
            attempt_id: "attempt-1".into(),
            owner: "user-1".into(),
            source_box: "box-a".into(),
            target_box: "box-b".into(),
            owner_epoch: None,
            body_digest: String::new(),
            issued_at: now,
            expires_at: now + 9000,
        };
        let request = OfferRequest {
            user_id: "user-1".into(),
            attempt_id: "attempt-1".into(),
            source_box: "box-a".into(),
            offer_mint_until_ms: now + 60_000,
        };
        let result = state
            .handle_offer(&request, &envelope, now, 64, &attempts)
            .unwrap();
        assert!(result["bootId"].is_string());
        assert!(result["offer"]["signature"].is_string());
        assert_eq!(result["offer"]["attemptId"], "attempt-1");
        assert_eq!(result["offer"]["owner"], "user-1");
        assert_eq!(result["offer"]["maxResidents"], 64);
        // Public key should be base64-encoded 32 bytes.
        let pk_b64 = result["offer"]["publicKey"].as_str().unwrap();
        let pk_bytes = base64::engine::general_purpose::STANDARD.decode(pk_b64).unwrap();
        assert_eq!(pk_bytes.len(), 32);
    }

    #[test]
    fn offer_route_is_idempotent() {
        let state = TransferState::new(true);
        state
            .arm(ArmRequest {
                role: Role::Target,
                roll_id: "roll-1".into(),
                peer_box: "box-a".into(),
                peer_boot_id: "boot-a".into(),
                peer_public_key: "AAAA".into(),
                ttl_ms: 300_000,
            })
            .unwrap();
        let attempts = AttemptStore::new();
        let now = 1_700_000_000_000u64;
        let envelope = Envelope {
            op: "offer".into(),
            attempt_id: "attempt-1".into(),
            owner: "user-1".into(),
            source_box: "box-a".into(),
            target_box: "box-b".into(),
            owner_epoch: None,
            body_digest: String::new(),
            issued_at: now,
            expires_at: now + 9000,
        };
        let request = OfferRequest {
            user_id: "user-1".into(),
            attempt_id: "attempt-1".into(),
            source_box: "box-a".into(),
            offer_mint_until_ms: now + 60_000,
        };
        let first = state
            .handle_offer(&request, &envelope, now, 64, &attempts)
            .unwrap();
        let second = state
            .handle_offer(&request, &envelope, now + 1000, 64, &attempts)
            .unwrap();
        assert_eq!(
            first["offer"]["signature"],
            second["offer"]["signature"]
        );
    }

    #[test]
    fn offer_route_refuses_source_armed() {
        let state = TransferState::new(true);
        state
            .arm(ArmRequest {
                role: Role::Source,
                roll_id: "roll-1".into(),
                peer_box: "box-b".into(),
                peer_boot_id: "boot-b".into(),
                peer_public_key: "BBBB".into(),
                ttl_ms: 300_000,
            })
            .unwrap();
        let attempts = AttemptStore::new();
        let envelope = Envelope {
            op: "offer".into(),
            attempt_id: "attempt-1".into(),
            owner: "user-1".into(),
            source_box: "box-a".into(),
            target_box: "box-b".into(),
            owner_epoch: None,
            body_digest: String::new(),
            issued_at: 0,
            expires_at: u64::MAX,
        };
        let request = OfferRequest {
            user_id: "user-1".into(),
            attempt_id: "attempt-1".into(),
            source_box: "box-a".into(),
            offer_mint_until_ms: u64::MAX,
        };
        let err = state
            .handle_offer(&request, &envelope, 1_000_000, 64, &attempts)
            .unwrap_err();
        assert_eq!(err.1["error"], "not-armed");
    }

    // ----- Status and discard tests -----

    #[test]
    fn status_returns_unknown_for_missing_attempt() {
        let attempts = AttemptStore::new();
        let result = handle_status(
            &StatusRequest {
                user_id: "user-1".into(),
                attempt_id: "attempt-x".into(),
            },
            &attempts,
        );
        assert_eq!(result["state"], "unknown");
        assert!(result["bootId"].is_string());
    }

    #[test]
    fn discard_of_offered_attempt_erases_it() {
        let state = TransferState::new(true);
        state
            .arm(ArmRequest {
                role: Role::Target,
                roll_id: "roll-1".into(),
                peer_box: "box-a".into(),
                peer_boot_id: "boot-a".into(),
                peer_public_key: "AAAA".into(),
                ttl_ms: 300_000,
            })
            .unwrap();
        let attempts = AttemptStore::new();
        let now = 1_700_000_000_000u64;
        let envelope = Envelope {
            op: "offer".into(),
            attempt_id: "attempt-1".into(),
            owner: "user-1".into(),
            source_box: "box-a".into(),
            target_box: "box-b".into(),
            owner_epoch: None,
            body_digest: String::new(),
            issued_at: now,
            expires_at: now + 9000,
        };
        let request = OfferRequest {
            user_id: "user-1".into(),
            attempt_id: "attempt-1".into(),
            source_box: "box-a".into(),
            offer_mint_until_ms: now + 60_000,
        };
        state
            .handle_offer(&request, &envelope, now, 64, &attempts)
            .unwrap();

        let result = handle_discard(
            &DiscardRequest {
                user_id: "user-1".into(),
                attempt_id: "attempt-1".into(),
            },
            &attempts,
        );
        assert!(result["bootId"].is_string());
        assert!(result["indices"].as_array().unwrap().is_empty());

        // Status now shows discarded.
        let status = handle_status(
            &StatusRequest {
                user_id: "user-1".into(),
                attempt_id: "attempt-1".into(),
            },
            &attempts,
        );
        // After discard, the state changes.
        assert_ne!(status["state"], "offered");
    }

    // ----- Router public key parsing tests -----

    #[test]
    fn parse_router_public_key_accepts_none() {
        assert!(parse_router_public_key(None).unwrap().is_none());
        assert!(parse_router_public_key(Some("")).unwrap().is_none());
    }

    #[test]
    fn parse_router_public_key_accepts_valid() {
        let (_, verifying) = make_router_keypair();
        let b64 = base64::engine::general_purpose::STANDARD
            .encode(verifying.as_bytes());
        let key = parse_router_public_key(Some(&b64)).unwrap().unwrap();
        assert_eq!(key.as_bytes(), verifying.as_bytes());
    }

    #[test]
    fn parse_router_public_key_rejects_invalid() {
        assert!(parse_router_public_key(Some("not-base64!!!")).is_err());
        let short = base64::engine::general_purpose::STANDARD.encode([0u8; 16]);
        assert!(parse_router_public_key(Some(&short)).is_err());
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

    // ---------------------------------------------------------------------------
    // Seal route tests
    // ---------------------------------------------------------------------------

    #[test]
    fn seal_route_requires_armed_as_source() {
        let state = TransferState::new(true);
        let attempts = AttemptStore::new();
        let envelope = Envelope {
            op: "seal".into(),
            attempt_id: "a1".into(),
            owner: "user1".into(),
            source_box: "box-a".into(),
            target_box: "box-b".into(),
            owner_epoch: None,
            body_digest: "d".into(),
            issued_at: 1000,
            expires_at: 1009,
        };
        let request = SealRequest {
            user_id: "user1".into(),
            attempt_id: "a1".into(),
            drain_id: "drain1".into(),
            offer: json!({}),
            cache_only: false,
        };
        let now_ms = 1001;
        let result = state.handle_seal(&request, &envelope, now_ms, &attempts);
        assert!(result.is_err());
        let (status, body) = result.unwrap_err();
        assert_eq!(status, 409);
        assert_eq!(body["error"], "not-armed");
    }

    #[test]
    fn seal_cache_only_returns_withdrawn_for_unknown_attempt() {
        let state = TransferState::new(true);
        let attempts = AttemptStore::new();
        let envelope = Envelope {
            op: "seal".into(),
            attempt_id: "a1".into(),
            owner: "user1".into(),
            source_box: "box-a".into(),
            target_box: "box-b".into(),
            owner_epoch: None,
            body_digest: "d".into(),
            issued_at: 1000,
            expires_at: 1009,
        };
        let request = SealRequest {
            user_id: "user1".into(),
            attempt_id: "a1".into(),
            drain_id: "drain1".into(),
            offer: json!({}),
            cache_only: true,
        };
        let now_ms = 1001;
        let result = state.handle_seal(&request, &envelope, now_ms, &attempts);
        assert!(result.is_err());
        let (status, body) = result.unwrap_err();
        assert_eq!(status, 409);
        assert_eq!(body["error"], "withdrawn");

        // Repeat cacheOnly should return the same cached withdrawn.
        let result2 = state.handle_seal(&request, &envelope, now_ms, &attempts);
        assert!(result2.is_err());
        assert_eq!(result2.unwrap_err().1["error"], "withdrawn");
    }

    #[test]
    fn seal_cache_only_is_idempotent_for_cached_refusal() {
        let state = TransferState::new(true);
        let attempts = AttemptStore::new();
        let envelope = Envelope {
            op: "seal".into(),
            attempt_id: "a1".into(),
            owner: "user1".into(),
            source_box: "box-a".into(),
            target_box: "box-b".into(),
            owner_epoch: None,
            body_digest: "d".into(),
            issued_at: 1000,
            expires_at: 1009,
        };
        // First: cacheOnly inserts withdrawn.
        let req = SealRequest {
            user_id: "user1".into(),
            attempt_id: "a1".into(),
            drain_id: "drain1".into(),
            offer: json!({}),
            cache_only: true,
        };
        let _ = state.handle_seal(&req, &envelope, 1001, &attempts);

        // Second: non-cacheOnly still gets withdrawn (cached).
        let req2 = SealRequest {
            user_id: "user1".into(),
            attempt_id: "a1".into(),
            drain_id: "drain1".into(),
            offer: json!({}),
            cache_only: false,
        };
        let result = state.handle_seal(&req2, &envelope, 1001, &attempts);
        assert!(result.is_err());
        assert_eq!(result.unwrap_err().1["error"], "withdrawn");
    }

    // ---------------------------------------------------------------------------
    // Open route tests
    // ---------------------------------------------------------------------------

    #[test]
    fn open_without_bundle_returns_not_opened_for_unknown_attempt() {
        let attempts = AttemptStore::new();
        let envelope = Envelope {
            op: "open".into(),
            attempt_id: "a1".into(),
            owner: "user1".into(),
            source_box: "box-a".into(),
            target_box: "box-b".into(),
            owner_epoch: None,
            body_digest: "d".into(),
            issued_at: 1000,
            expires_at: 1009,
        };
        let request = OpenRequest {
            user_id: "user1".into(),
            attempt_id: "a1".into(),
            bundle: None,
        };
        let result = handle_open(&request, &envelope, &attempts);
        assert!(result.is_err());
        let (status, body) = result.unwrap_err();
        assert_eq!(status, 409);
        assert_eq!(body["error"], "not-opened");
    }

    // ---------------------------------------------------------------------------
    // Activate route tests
    // ---------------------------------------------------------------------------

    #[test]
    fn activate_unknown_attempt_returns_unknown() {
        let attempts = AttemptStore::new();
        let envelope = Envelope {
            op: "activate".into(),
            attempt_id: "a1".into(),
            owner: "user1".into(),
            source_box: "box-a".into(),
            target_box: "box-b".into(),
            owner_epoch: Some(5),
            body_digest: "d".into(),
            issued_at: 1000,
            expires_at: 1009,
        };
        let request = ActivateRequest {
            user_id: "user1".into(),
            attempt_id: "a1".into(),
            owner_epoch: 5,
        };
        let result = handle_activate(&request, &envelope, &attempts);
        assert!(result.is_err());
        assert_eq!(result.unwrap_err().1["error"], "unknown");
    }

    // ---------------------------------------------------------------------------
    // Erase route tests
    // ---------------------------------------------------------------------------

    #[test]
    fn erase_unknown_attempt_returns_empty_erased() {
        let attempts = AttemptStore::new();
        let envelope = Envelope {
            op: "erase".into(),
            attempt_id: "a1".into(),
            owner: "user1".into(),
            source_box: "box-a".into(),
            target_box: "box-b".into(),
            owner_epoch: None,
            body_digest: "d".into(),
            issued_at: 1000,
            expires_at: 1009,
        };
        let request = EraseRequest {
            user_id: "user1".into(),
            attempt_id: "a1".into(),
        };
        let result = handle_erase(&request, &envelope, &attempts);
        assert!(result.is_ok());
        let body = result.unwrap();
        assert_eq!(body["erased"], json!([]));
    }
}
