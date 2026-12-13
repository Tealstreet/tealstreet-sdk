//! Tealstreet's paper venue (TEAL-553): the Bybit V5 linear subset served by
//! `llt/paper-exchange`, with public streams on Bybit mainnet.
mod support;

use safe_cex_engine::Venue;
use safe_cex_venue_bybit::{Endpoints, Variant};
use support::{Harness, Options};

fn paper(testnet: bool, public_data_only: bool) -> Options {
    Options {
        variant: Variant::Paper,
        testnet,
        public_data_only,
        key: (!public_data_only).then(|| "demo-key".into()),
        secret: (!public_data_only).then(|| "demo-secret".into()),
        ..Options::default()
    }
}

#[test]
fn paper_ignores_testnet_and_never_reaches_a_bybit_rest_host() {
    for testnet in [false, true] {
        let h = Harness::started(paper(testnet, true));
        assert!(!h.requests.is_empty());
        assert!(
            h.requests
                .iter()
                .all(|r| r.url.starts_with("https://paper-tyo.tealstreet.io/v5/")),
            "testnet={testnet}"
        );
    }
}

#[test]
fn paper_refuses_custom_endpoints() {
    let options = Options {
        endpoints: Some(Endpoints {
            rest: "https://api.bybit.com".into(),
            public_ws: "wss://stream.bybit.com/v5/public/linear".into(),
            private_ws: "wss://stream.bybit.com/v5/private".into(),
        }),
        ..paper(false, true)
    };
    assert!(options.validate().is_err());
    assert!(paper(false, true).validate().is_ok());
}

#[test]
fn paper_reads_go_only_to_the_paper_service_without_a_broker_header() {
    let h = Harness::started(paper(false, false));
    assert!(!h.requests.is_empty());
    for request in &h.requests {
        assert!(
            request
                .url
                .starts_with("https://paper-tyo.tealstreet.io/v5/"),
            "{} goes to the paper service",
            request.url
        );
        assert_eq!(
            Harness::header(request, "X-Referer"),
            None,
            "{}",
            request.url
        );
    }
    let mut h = Harness::started(paper(false, true));
    h.load_public();
    let public = h.socket("/v5/public/linear").expect("public socket");
    let url = &h.sockets.iter().find(|(id, _)| *id == public).unwrap().1;
    assert!(url.starts_with("wss://stream.bybit.com/"), "{url}");
}

#[test]
fn paper_names_itself_and_offers_no_identity_or_ledger_reads() {
    let (venue, _) = paper(false, false).build();
    assert_eq!(venue.display_name(), Some("Tealstreet Demo"));
    let caps = venue.capabilities();
    assert_eq!(caps.account, safe_cex_engine::AccountLookup::Unsupported);
    assert!(!caps.income_history);
    assert!(!caps.closed_positions);
    assert_eq!(
        caps.position_history,
        safe_cex_engine::PositionHistory::Unsupported
    );
}
