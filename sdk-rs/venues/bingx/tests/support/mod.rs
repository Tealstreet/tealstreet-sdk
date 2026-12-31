#![allow(dead_code)]
use safe_cex_crypto::signer::{LocalIdentity, LocalSetup, LocalSigner, Secret};
use safe_cex_engine::{Action, Command, Engine, Event, ReadCredentials, Response};
use safe_cex_venue_bingx::{Bingx, Options as NativeOptions};
#[derive(Clone, Default)]
pub struct Options {
    pub read_credentials: Option<ReadCredentials>,
    pub public_data_only: bool,
    pub key: Option<String>,
    pub secret: Option<String>,
}
impl Options {
    pub fn build(mut self) -> (Bingx, safe_cex_engine::signing::Provider) {
        let primary = self
            .key
            .take()
            .zip(self.secret.take())
            .filter(|(k, s)| !k.is_empty() && !s.is_empty())
            .map(|(key, secret)| LocalIdentity {
                key: Secret::new(key),
                secret: Secret::new(secret),
                ..Default::default()
            });
        let secondary = self.read_credentials.take().map(|mut read| LocalIdentity {
            key: Secret::new(std::mem::take(&mut read.key)),
            secret: Secret::new(std::mem::take(&mut read.secret)),
            passphrase: read.passphrase.take().map(Secret::new),
            ..Default::default()
        });
        let (local, identities) =
            LocalSigner::from_setup(LocalSetup { primary, secondary }).unwrap();
        (
            Bingx::new(NativeOptions {
                credentials: identities.primary,
                read_credentials: identities.secondary,
                public_data_only: self.public_data_only,
            }),
            std::sync::Arc::new(local),
        )
    }
}
pub fn engine(options: Options) -> Engine<Bingx> {
    let (venue, local) = options.build();
    let mut engine = safe_cex_engine::test_support::seeded_engine(venue);
    engine.set_signer(Some(local)).unwrap();
    engine
}

/// Has an unstarted engine read a one-way account: a stop of the whole position
/// reads the mode first and is then refused unsent.
pub fn read_one_way(engine: &mut Engine<Bingx>, now: f64) {
    let order = r#"{"symbol":"BTCUSDT","type":"stop_market","side":"buy","amount":0,"price":1}"#;
    engine.handle(
        now,
        Event::Command(Command::PlaceOrders {
            command: 9_999,
            orders: vec![serde_json::from_str(order).unwrap()],
        }),
    );
    let read = safe_cex_engine::test_support::prepared_actions(engine, now)
        .into_iter()
        .find_map(|action| match action {
            Action::Http(request) if request.url.contains("/positionSide/dual") => Some(request.id),
            _ => None,
        })
        .expect("position mode read");
    engine.handle(
        now,
        Event::HttpResponse {
            request: read,
            response: Response {
                status: 200,
                headers: "",
                body: r#"{"code":0,"msg":"","data":{"dualSidePosition":"false"}}"#,
            },
        },
    );
    safe_cex_engine::test_support::prepared_actions(engine, now);
}
