//! Tealstreet's paper venue (TEAL-553): the Bybit V5 linear subset served by
//! `llt/paper-exchange`, with public streams on Bybit mainnet.
mod support;

use safe_cex_engine::{Command, Event, Venue, VenueAction};
use safe_cex_venue_bybit::{Endpoints, Variant};
use serde_json::{Value, json};
use support::{Harness, INSTRUMENTS, Options, TICKERS};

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

/// Mainnet's linear catalogue with a USDC perpetual and a dated future added:
/// the paper venue trades neither, so neither may reach its markets.
fn mixed_catalogue() -> String {
    let mut body: Value = serde_json::from_str(INSTRUMENTS).unwrap();
    let list = body["result"]["list"].as_array_mut().unwrap();
    let mut usdc = list[1].clone();
    usdc["symbol"] = json!("ETHPERP");
    usdc["quoteCoin"] = json!("USDC");
    usdc["settleCoin"] = json!("USDC");
    let mut future = list[0].clone();
    future["symbol"] = json!("BTCUSDT-27DEC26");
    future["contractType"] = json!("LinearFutures");
    list.extend([usdc, future]);
    body.to_string()
}

/// A pre-market perpetual: the paper venue serves only markets already trading.
fn prelaunch_page() -> String {
    let mut body: Value = serde_json::from_str(INSTRUMENTS).unwrap();
    let mut row = body["result"]["list"][0].clone();
    row["symbol"] = json!("NEWUSDT");
    row["baseCoin"] = json!("NEW");
    row["status"] = json!("PreLaunch");
    body["result"]["list"] = json!([row]);
    body.to_string()
}

fn market_symbols(h: &Harness) -> Vec<String> {
    let mut symbols: Vec<_> = h
        .engine
        .store()
        .markets()
        .iter()
        .map(|m| m.symbol.clone())
        .collect();
    symbols.sort();
    symbols
}

#[test]
fn paper_lists_only_trading_usdt_perpetuals_at_start_and_on_refresh() {
    let mut h = Harness::started(paper(false, true));
    h.respond("status=PreLaunch", 200, &prelaunch_page());
    h.respond("/v5/market/instruments-info", 200, &mixed_catalogue());
    h.respond("/v5/market/tickers", 200, TICKERS);
    let socket = h.socket("/v5/public/linear").expect("public socket");
    h.event(Event::WsOpened { socket });
    h.flush_subscriptions();
    assert_eq!(market_symbols(&h), ["BTCUSDT", "ETHUSDT"]);

    h.command(Command::Venue {
        command: 30,
        action: VenueAction::RefreshMarkets,
    });
    h.respond("status=PreLaunch", 200, &prelaunch_page());
    h.respond("/v5/market/instruments-info", 200, &mixed_catalogue());
    assert!(h.result(30).unwrap().is_ok());
    assert_eq!(market_symbols(&h), ["BTCUSDT", "ETHUSDT"]);
}
