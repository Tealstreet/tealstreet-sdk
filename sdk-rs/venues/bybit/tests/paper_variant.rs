//! Tealstreet's paper venue (TEAL-553): the Bybit V5 linear subset served by
//! `llt/paper-exchange`, with public streams on Bybit mainnet.
mod support;

use safe_cex_crypto::{Encoding, hmac_sha256};
use safe_cex_engine::model::{OrderSide, OrderType, PlaceOrderOpts};
use safe_cex_engine::{Command, Event, HttpRequest, Method, Venue, VenueAction};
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

fn assert_paper_request(request: &HttpRequest) {
    assert!(
        request
            .url
            .starts_with("https://paper-tyo.tealstreet.io/v5/")
    );
    assert_eq!(Harness::header(request, "X-Referer"), None);
    if !request.url.contains("/v5/market/") {
        let key = Harness::header(request, "X-BAPI-API-KEY").unwrap();
        assert_eq!(key, "demo-key");
        let timestamp = Harness::header(request, "X-BAPI-TIMESTAMP").unwrap();
        let window = Harness::header(request, "X-BAPI-RECV-WINDOW").unwrap();
        let payload = if request.method == Method::Get {
            request.url.split_once('?').map_or("", |(_, query)| query)
        } else {
            request.body.as_deref().unwrap()
        };
        assert_eq!(
            Harness::header(request, "X-BAPI-SIGN").unwrap(),
            hmac_sha256(
                b"demo-secret",
                format!("{timestamp}{key}{window}{payload}").as_bytes(),
                Encoding::Hex,
            )
        );
    }
}

fn paper_account(testnet: bool) -> Harness {
    let mut h = Harness::started(paper(testnet, false));
    h.respond("/v5/account/fee-rate", 200, support::FEE_RATES);
    h.respond("/v5/account/info", 200, support::ACCOUNT_INFO);
    h.load_public();
    let public = h.socket("/v5/public/linear").unwrap();
    assert_eq!(
        h.sockets.iter().find(|(id, _)| *id == public).unwrap().1,
        "wss://stream.bybit.com/v5/public/linear"
    );
    let socket = h.socket("/v5/private").unwrap();
    assert_eq!(
        h.sockets.iter().find(|(id, _)| *id == socket).unwrap().1,
        "wss://paper-tyo.tealstreet.io/v5/private"
    );
    h.event(Event::WsOpened { socket });
    let auth: Value = serde_json::from_str(&h.sent_on("/v5/private")[0]).unwrap();
    assert_eq!(auth["op"], "auth");
    assert_eq!(auth["args"][0], "demo-key");
    let expires = auth["args"][1].as_str().unwrap();
    assert_eq!(
        auth["args"][2],
        hmac_sha256(
            b"demo-secret",
            format!("GET/realtime{expires}").as_bytes(),
            Encoding::Hex,
        )
    );
    h.message("/v5/private", r#"{"success":true,"op":"auth"}"#);
    let subscription: Value = serde_json::from_str(&h.sent_on("/v5/private")[1]).unwrap();
    assert_eq!(subscription["op"], "subscribe");
    assert_eq!(
        subscription["args"],
        json!(["order", "execution", "position", "wallet"])
    );
    h.message("/v5/private", r#"{"success":true,"op":"subscribe"}"#);
    while !h.requests.is_empty() {
        let request = h.requests.remove(0);
        assert_paper_request(&request);
        let body = if request.url.contains("wallet-balance") {
            r#"{"retCode":0,"result":{"list":[{"accountType":"UNIFIED","totalEquity":"10000","totalWalletBalance":"10000","totalInitialMargin":"0","totalMaintenanceMargin":"0","totalAvailableBalance":"10000","coin":[]}]}}"#
        } else if request.url.contains("/v5/position/list") {
            r#"{"retCode":0,"result":{"list":[{"symbol":"BTCUSDT","positionIdx":0,"side":"","size":"0","avgPrice":"0","leverage":"10","unrealisedPnl":"0","curRealisedPnl":"0","liqPrice":"","positionIM":"0"}],"nextPageCursor":""}}"#
        } else {
            assert!(request.url.contains("/v5/order/realtime"));
            r#"{"retCode":0,"result":{"list":[],"nextPageCursor":""}}"#
        };
        h.reply(request.id, 200, body);
    }
    h
}

#[test]
fn paper_authentication_and_single_order_writes_stay_on_the_paper_service() {
    for testnet in [false, true] {
        let mut h = paper_account(testnet);
        h.command(Command::PlaceOrders {
            command: 40,
            orders: vec![PlaceOrderOpts {
                symbol: "BTCUSDT".into(),
                kind: OrderType::Limit,
                side: OrderSide::Buy,
                amount: 0.01,
                price: Some(60_000.0),
                trigger_price: None,
                stop_loss: None,
                take_profit: None,
                reduce_only: None,
                time_in_force: None,
                trigger_type: None,
                tp_trigger_type: None,
                sl_trigger_type: None,
                client_order_id: None,
                close: None,
                stp_mode: None,
                implied_volatility: None,
                max_slippage_pct: None,
                bybit_bbo: None,
                bybit_slippage_tolerance_ticks: None,
                attached_stop_scope: None,
                replaces_order_id: None,
            }],
        });
        let request = h.take("/v5/order/create");
        assert_paper_request(&request);
        assert_eq!(request.method, Method::Post);
        assert_eq!(
            Harness::header(&request, "X-BAPI-API-KEY").as_deref(),
            Some("demo-key")
        );
        let body: Value = serde_json::from_str(request.body.as_deref().unwrap()).unwrap();
        assert_eq!(body["category"], "linear");
        assert_eq!(body["symbol"], "BTCUSDT");
        assert_eq!(body["orderType"], "Limit");
        assert_eq!(body["qty"], "0.01");
        h.reply(
            request.id,
            200,
            r#"{"retCode":0,"result":{"orderId":"paper-order"}}"#,
        );
        assert!(h.result(40).unwrap().is_ok());
        h.message("/v5/private", r#"{"topic":"order","data":[{"symbol":"BTCUSDT","orderId":"paper-order","side":"Buy","orderType":"Limit","orderStatus":"New","price":"60000","qty":"0.01","leavesQty":"0.01","cumExecQty":"0","positionIdx":0,"timeInForce":"GTC"}]}"#);
        h.command(Command::CancelOrders {
            command: 41,
            ids: vec!["paper-order".into()],
        });
        let cancel = h.take("/v5/order/cancel");
        assert_paper_request(&cancel);
        assert_eq!(cancel.method, Method::Post);
        let body: Value = serde_json::from_str(cancel.body.as_deref().unwrap()).unwrap();
        assert_eq!(body["symbol"], "BTCUSDT");
        assert_eq!(body["orderId"], "paper-order");
        h.reply(
            cancel.id,
            200,
            r#"{"retCode":0,"result":{"orderId":"paper-order"}}"#,
        );
        assert!(h.result(41).unwrap().is_ok());
        assert!(h.requests.iter().all(|r| !r.url.contains("batch")));
        for request in &h.requests {
            assert_paper_request(request);
        }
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
