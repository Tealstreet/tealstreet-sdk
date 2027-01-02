#![allow(dead_code)]
use safe_cex_engine::signing::{Identities, Identity, Provider};
use safe_cex_engine::{Engine, Venue};
pub fn agent() -> (Provider, Identities) {
    let policy = serde_json::from_str(r#"{"primary":{"source":"scalarOnly","signingAlgorithm":"secp256k1Digest","secretEncoding":"hex","trimSigning":false}}"#).unwrap();
    let (provider, identities, _) = safe_cex_crypto::signer::LocalSigner::from_json_with_facts(
        serde_json::json!({"primary":{"secret":format!("0x{}", "ab".repeat(32))}}).to_string(),
        policy,
        false,
    )
    .unwrap();
    (std::sync::Arc::new(provider), identities)
}
pub fn identity() -> Option<Identity> {
    agent().1.primary
}
pub fn start<V: Venue>(e: &mut Engine<V>, now: f64) {
    start_with(e, now, agent().0);
}
pub fn start_with<V: Venue>(e: &mut Engine<V>, now: f64, provider: Provider) {
    let identities = agent().1;
    e.set_signer(Some(provider)).unwrap();
    e.set_identities(identities).unwrap();
    e.initialize_address_nonce(now - 1.).unwrap();
    e.start(now);
}

/// Most replay tapes test account/trading behavior after an already-approved agent.
/// Authorization failures have separate tests that deliver actual missing-agent responses.
/// The answer to the approval read `asked`: the fixture agent is approved.
pub fn approval(asked: &serde_json::Value) -> String {
    serde_json::json!({"success":true,"code":0,"data":{"user":asked["user"],"agents":[
        {"agentAddress": "0xe239cdc5fbe977a8a141b72194d3cf8c41bc5bc6", "agentName":"fixture"}]}})
    .to_string()
}

pub fn prepared_actions<V: Venue>(e: &mut Engine<V>, now: f64) -> Vec<safe_cex_engine::Action> {
    use safe_cex_engine::{Action, Event, Response};
    let mut visible = vec![];
    for _ in 0..8 {
        let actions = safe_cex_engine::test_support::prepared_actions(e, now);
        if actions.is_empty() {
            break;
        }
        let mut replied = false;
        for action in actions {
            if let Action::Http(ref r) = action {
                let body: serde_json::Value =
                    serde_json::from_str(r.body.as_deref().unwrap_or("{}")).unwrap();
                if body["type"] == "approvedAgents" {
                    let response = approval(&body);
                    e.handle(
                        now,
                        Event::HttpResponse {
                            request: r.id,
                            response: Response {
                                status: 200,
                                headers: "",
                                body: &response,
                            },
                        },
                    );
                    replied = true;
                    continue;
                }
            }
            visible.push(action);
        }
        if !replied {
            break;
        }
    }
    visible
}

/// The fixture agent, refusing every signature once `refuse` is set.
pub struct Refusable {
    inner: Provider,
    pub refuse: std::sync::atomic::AtomicBool,
}
impl Refusable {
    pub fn new() -> std::sync::Arc<Self> {
        std::sync::Arc::new(Self {
            inner: agent().0,
            refuse: false.into(),
        })
    }
    fn refused(&self) -> bool {
        self.refuse.load(std::sync::atomic::Ordering::SeqCst)
    }
}
impl safe_cex_engine::signing::Signer for Refusable {
    fn sign(
        &self,
        request: safe_cex_engine::signing::SignRequest,
    ) -> safe_cex_engine::signing::SignFuture {
        if self.refused() {
            return Box::pin(std::future::ready(Err(
                safe_cex_engine::signing::SignError::Refused,
            )));
        }
        self.inner.sign(request)
    }
    fn immediate(&self) -> bool {
        self.inner.immediate()
    }
    fn sign_ready(
        &self,
        request: &safe_cex_engine::signing::SignRequest,
    ) -> Option<Result<safe_cex_engine::signing::SignResult, safe_cex_engine::signing::SignError>>
    {
        if self.refused() {
            return Some(Err(safe_cex_engine::signing::SignError::Refused));
        }
        self.inner.sign_ready(request)
    }
    fn can_sign(
        &self,
        key: &safe_cex_engine::signing::KeyRef,
        algorithm: safe_cex_engine::signing::Algorithm,
    ) -> safe_cex_engine::signing::Capability {
        self.inner.can_sign(key, algorithm)
    }
    fn owned_public_address_capability(&self) -> safe_cex_engine::signing::Capability {
        self.inner.owned_public_address_capability()
    }
    fn create_public_address_setup(
        &self,
        request: safe_cex_engine::signing::SignRequest,
    ) -> Option<Box<dyn safe_cex_engine::signing::OwnedSetupExecution>> {
        self.inner.create_public_address_setup(request)
    }
}
