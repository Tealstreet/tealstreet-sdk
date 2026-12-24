#![cfg(all(feature = "weex", feature = "hosted-signing"))]

use safe_cex_crypto::signer::{LocalIdentity, LocalSetup, LocalSigner, Secret};
use safe_cex_engine::signing::SignError;
use safe_cex_venues::hosted_signing::{self, Input, OutputFormat};

#[test]
fn hosted_weex_captures_match_native_golden_mac_bytes_and_owned_passphrase() {
    let (provider, identities) = LocalSigner::from_setup(LocalSetup {
        primary: Some(LocalIdentity {
            key: Secret::new("k".into()),
            secret: Secret::new("secret".into()),
            passphrase: Some(Secret::new("p".into())),
            ..Default::default()
        }),
        ..Default::default()
    })
    .unwrap();
    for (payload, signature) in [
        (
            "1234GET/capi/v3/openOrders?limit=100&page=0",
            "bCU4mL/nryWPHh2ijQKaUlRR81jLGrRazQ5ZFQPfR+E=",
        ),
        (
            "1234POST/capi/v3/order{\"symbol\":\"BTCUSDT\"}",
            "LGImWmNEu6Q2o2LhDIPtwbUT0PBJLHsWBbY7mB0+0JY=",
        ),
        (
            "1234/v3/ws/private",
            "8IL8D6LBPFWJeTejIF/swS90xLfKkMPm++NyP0LDezA=",
        ),
    ] {
        for ws in [false, true] {
            let input = if ws {
                Input::WsAuth {
                    to_sign: payload.into(),
                    output_format: OutputFormat::Base64,
                }
            } else {
                Input::Http {
                    payload: payload.into(),
                    stamp_ms: 1234.,
                    revision: "0".into(),
                }
            };
            let (work, kind) = hosted_signing::prepare("weex", &identities, input).unwrap();
            let result = provider.sign_now(&work).unwrap();
            work.validate_result(&result).unwrap();
            let output = hosted_signing::finish(kind, &result).unwrap();
            assert_eq!(output.signature.as_deref(), Some(signature));
            if !ws {
                assert_eq!(
                    output.headers.unwrap(),
                    vec![("ACCESS-PASSPHRASE".into(), "p".into())]
                );
            }
        }
    }
    let mut missing = identities.clone();
    missing.primary.as_mut().unwrap().passphrase = None;
    assert!(matches!(
        hosted_signing::prepare(
            "weex",
            &missing,
            Input::Http {
                payload: "1234GET/capi/v3/openOrders".into(),
                stamp_ms: 1234.,
                revision: "0".into(),
            }
        ),
        Err(SignError::Unavailable)
    ));
}
