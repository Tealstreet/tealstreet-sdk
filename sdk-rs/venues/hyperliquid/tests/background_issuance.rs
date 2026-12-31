//! Shared background issuance gates only staged account reads (TEAL-798).
mod support;

use safe_cex_engine::model::Interval;
use safe_cex_engine::test_support::prepared_now;
use safe_cex_engine::{Action, Command, Engine, Event, HttpRequest, Notice, Response, VenueAction};
use safe_cex_venue_hyperliquid::{Hyperliquid, Options};

const ACCOUNT: &str = "0x0000000000000000000000000000000000000001";
const STAGED: [&str; 3] = [
    "userAbstraction",
    "clearinghouseState",
    "frontendOpenOrders",
];

#[derive(Debug, PartialEq)]
struct Issuance {
    token: u32,
    weight: u32,
    url: Option<String>,
    core: bool,
}

struct Gate {
    engine: Engine<Hyperliquid>,
    requests: Vec<HttpRequest>,
    issuance: Vec<Issuance>,
    now: f64,
}
impl Gate {
    fn start(coordinated: bool) -> Self {
        let mut engine = safe_cex_engine::test_support::seeded_engine(Hyperliquid::new(Options {
            key: Some(ACCOUNT.into()),
            application_id: Some(ACCOUNT.into()),
            ..Options::default()
        }));
        if coordinated {
            // The browser host negotiates before start, as host.mjs does.
            engine.handle(
                1000.0,
                Event::BackgroundReadAdmission {
                    token: 0,
                    expires_at: 0.,
                },
            );
        }
        engine.start(1000.0);
        let mut gate = Self {
            engine,
            requests: Vec::new(),
            issuance: Vec::new(),
            now: 1000.0,
        };
        gate.pump();
        gate
    }
    fn pump(&mut self) {
        for _ in 0..30 {
            let actions = prepared_now(&mut self.engine)
                .into_iter()
                .collect::<Vec<_>>();
            if actions.is_empty() {
                return;
            }
            for action in actions {
                match action {
                    Action::Http(request) => match support::kind(&request).as_str() {
                        "metaAndAssetCtxs" => self.reply(&request, support::META),
                        "perpDexs" => self.reply(&request, "[null]"),
                        _ => self.requests.push(request),
                    },
                    Action::Notice(Notice::BackgroundRead {
                        token,
                        weight,
                        url,
                        core,
                    }) => self.issuance.push(Issuance {
                        token,
                        weight,
                        url,
                        core,
                    }),
                    _ => {}
                }
            }
        }
        panic!("background issuance did not settle");
    }
    fn reply(&mut self, request: &HttpRequest, body: &str) {
        self.engine.handle(
            self.now,
            Event::HttpResponse {
                request: request.id,
                response: Response {
                    status: 200,
                    headers: "",
                    body,
                },
            },
        );
    }
    fn kinds(&self) -> Vec<String> {
        self.requests.iter().map(support::kind).collect()
    }
    fn take(&mut self, kind: &str) -> HttpRequest {
        self.pump();
        let index = self
            .requests
            .iter()
            .position(|request| support::kind(request) == kind)
            .unwrap_or_else(|| panic!("missing {kind} in {:?}", self.kinds()));
        self.requests.remove(index)
    }
    fn grant(&mut self, token: u32, expires_at: f64) {
        self.engine.handle(
            self.now,
            Event::BackgroundReadAdmission { token, expires_at },
        );
        self.pump();
    }
    fn released(&self, token: u32) -> bool {
        self.issuance.contains(&Issuance {
            token,
            weight: 0,
            url: None,
            core: false,
        })
    }
}

#[test]
fn an_uncoordinated_host_sends_the_core_batch_without_issuance() {
    let gate = Gate::start(false);
    assert_eq!(gate.kinds(), STAGED);
    assert!(gate.issuance.is_empty());
}

#[test]
fn candle_and_live_builder_reads_dispatch_while_a_core_read_waits_for_its_grant() {
    let mut gate = Gate::start(true);
    assert!(gate.requests.is_empty(), "{:?}", gate.kinds());
    assert_eq!(gate.issuance.len(), 1, "one waiting intent per engine");
    let Issuance {
        token,
        weight,
        url,
        core,
    } = gate.issuance.remove(0);
    assert_eq!((token, weight, core), (1, 20, true));
    assert!(url.unwrap().ends_with("/info"));

    gate.engine.handle(
        gate.now,
        Event::Command(Command::FetchCandles {
            command: 7,
            symbol: "BTC-PERP".into(),
            interval: Interval::M1,
            limit: Some(1),
            from_ms: None,
            to_ms: Some(60_000.),
        }),
    );
    // A live placement-style settings check promotes the queued startup builder read.
    gate.engine.handle(
        gate.now,
        Event::Command(Command::Venue {
            command: 8,
            action: VenueAction::RefreshSettings { symbol: None },
        }),
    );
    gate.pump();
    gate.take("candleSnapshot");
    gate.take("maxBuilderFee");
    assert!(
        gate.kinds()
            .iter()
            .all(|kind| !STAGED.contains(&kind.as_str())),
        "staged reads still wait: {:?}",
        gate.kinds()
    );
    assert!(
        gate.issuance.is_empty(),
        "the waiting intent is not re-requested"
    );

    gate.grant(1, gate.now + 30_000.);
    let mode = gate.take("userAbstraction");
    assert!(
        gate.issuance
            .iter()
            .any(|row| row.token == 2 && row.url.is_some()),
        "the next staged read asks for its own grant: {:?}",
        gate.issuance
    );
    gate.reply(&mode, r#""disabled""#);
    gate.pump();
    assert!(gate.released(1), "completion releases the exact slot");
}

#[test]
fn an_expired_grant_is_returned_and_requested_again() {
    let mut gate = Gate::start(true);
    assert_eq!(gate.issuance.remove(0).token, 1);
    gate.grant(1, gate.now);
    assert!(gate.requests.is_empty(), "{:?}", gate.kinds());
    assert!(gate.released(1));
    assert!(
        gate.issuance
            .iter()
            .any(|row| row.token == 2 && row.url.is_some())
    );
}

#[test]
fn a_stale_or_unknown_grant_is_released_without_dispatch() {
    let mut gate = Gate::start(true);
    gate.issuance.clear();
    gate.grant(99, gate.now + 30_000.);
    assert!(gate.requests.is_empty(), "{:?}", gate.kinds());
    assert!(gate.released(99));
}

#[test]
fn startup_diagnostics_name_a_staging_wait() {
    let mut gate = Gate::start(true);
    gate.engine.set_account_startup(true);
    gate.engine
        .handle(62_000.0, Event::PollScaleChanged { scale: 1.0 });
    let incomplete = gate
        .engine
        .drain_actions()
        .find_map(|action| match action {
            Action::Notice(Notice::Event(event)) if event.code == "startup.incomplete" => {
                Some(event)
            }
            _ => None,
        })
        .expect("startup watch reports the stall");
    for field in [
        ("backgroundIssuanceWaiting", true.into()),
        ("backgroundIssuanceWeight", 20.0.into()),
        // Mode, state and orders, then the startup fees and builder reads.
        ("backgroundIssuanceQueued", 5.0.into()),
    ] {
        assert!(
            incomplete.fields.contains(&field),
            "{:?}",
            incomplete.fields
        );
    }
}
