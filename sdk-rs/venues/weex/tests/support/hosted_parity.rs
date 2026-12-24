//! Every native fixture signs through a hosted capture too, including reads,
//! writes, secondary identities, socket upgrades and ambiguous write outcomes.
use safe_cex_crypto::signer::LocalSigner;
use safe_cex_engine::signing::{
    Algorithm, Capability, Identities, KeyRef, Operation, PayloadPart, SignError, SignFuture,
    SignRequest, SignResult, Signer,
};
use safe_cex_engine::signing_capture::Capture;
use safe_cex_venues::hosted_signing::{self, Input};

pub struct Parity {
    pub local: LocalSigner,
    pub ids: Identities,
}
impl Parity {
    fn check(&self, request: &SignRequest) -> Result<SignResult, SignError> {
        let local = self.local.sign_now(request)?;
        let Operation::Sign { key, payload, .. } = &request.operations[1] else {
            panic!("WEEX HMAC graph")
        };
        let [PayloadPart::Bytes { bytes }] = payload.as_slice() else {
            panic!("WEEX canonical payload")
        };
        let selected = [&self.ids.primary, &self.ids.secondary]
            .into_iter()
            .flatten()
            .find(|identity| identity.signing_ref().ok() == Some(key))
            .unwrap();
        let ids = Identities {
            primary: Some(selected.clone()),
            ..Default::default()
        };
        let stamp = request.receipt.stamp_ms.unwrap();
        let (work, kind) = hosted_signing::prepare(
            "weex",
            &ids,
            Input::Http {
                payload: String::from_utf8(bytes.clone()).unwrap(),
                stamp_ms: stamp,
                revision: "0".into(),
            },
        )
        .unwrap();
        assert_eq!(
            serde_json::to_value(&work.operations).unwrap(),
            serde_json::to_value(&request.operations).unwrap()
        );
        let mut capture = Capture::default();
        let prepared = capture.prepare(work, kind, 0., stamp, 0, 5000).unwrap();
        let result = self.local.sign_now(&prepared.work).unwrap();
        let (kind, result) = capture
            .finish(prepared.id, 0., stamp, 0, Ok(result))
            .unwrap();
        assert_eq!(local.values, result.values);
        hosted_signing::finish(kind, &result).unwrap();
        assert!(capture.is_empty());
        Ok(local)
    }
}
impl Signer for Parity {
    fn immediate(&self) -> bool {
        true
    }
    fn sign(&self, request: SignRequest) -> SignFuture {
        Box::pin(std::future::ready(self.check(&request)))
    }
    fn sign_ready(&self, request: &SignRequest) -> Option<Result<SignResult, SignError>> {
        Some(self.check(request))
    }
    fn can_sign(&self, key: &KeyRef, algorithm: Algorithm) -> Capability {
        self.local.can_sign(key, algorithm)
    }
}
