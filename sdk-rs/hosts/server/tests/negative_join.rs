//! Negative joins use the real Session, probe, signer and HPKE paths with loopback venue I/O.
#[path = "join_negative/mod.rs"]
mod join_negative;

#[path = "join_negative/bybit.rs"]
mod bybit_fixture;
#[path = "join_negative/hyperliquid.rs"]
mod hyperliquid_fixture;

#[path = "join_negative/transport.rs"]
mod transport_tests;

#[cfg(target_os = "linux")]
use bybit_fixture::{Bybit, BybitCase};
#[cfg(target_os = "linux")]
use hyperliquid_fixture::Hyperliquid;
#[cfg(target_os = "linux")]
use join_negative::*;

macro_rules! suite {
    ($module:ident, $venue:ty) => {
        #[cfg(target_os = "linux")]
        mod $module {
            use super::*;
            #[tokio::test]
            async fn second_key_is_a_valid_independent_pair() {
                independent_pair::<$venue>().await;
            }
            #[tokio::test]
            async fn delegated_consumed_handover_preserves_registration() {
                delegated_consumed::<$venue>().await;
            }
            #[tokio::test]
            async fn cosigned_other_valid_key_preserves_resident() {
                cosigned_wrong_key::<$venue>().await;
            }
            #[tokio::test]
            async fn cosigned_prior_attempt_signature_preserves_resident() {
                cosigned_replay::<$venue>().await;
            }
            #[tokio::test]
            async fn cosigned_consumed_response_cannot_confirm_twice() {
                cosigned_consumed::<$venue>().await;
            }
            #[tokio::test]
            async fn delegated_wrong_credentials_preserve_resident() {
                delegated_wrong_pair::<$venue>().await;
            }
            #[tokio::test]
            async fn delegated_old_seal_cannot_join_a_new_attempt() {
                delegated_replay::<$venue>().await;
            }
        }
    };
}
suite!(bybit, Bybit);
suite!(hyperliquid, Hyperliquid);

suite!(bybit_testnet, BybitCase<0, true>);
suite!(bybitinverse, BybitCase<1>);
suite!(bybitinverse_testnet, BybitCase<1, true>);
suite!(bybitdemo, BybitCase<2>);
suite!(bybitdemo_testnet, BybitCase<2, true>);
suite!(paper, BybitCase<4>);
suite!(bybitspot, BybitCase<3>);
suite!(bybitspot_testnet, BybitCase<3, true>);
suite!(bybitinverse_brazil, BybitCase<1, false, true>);
