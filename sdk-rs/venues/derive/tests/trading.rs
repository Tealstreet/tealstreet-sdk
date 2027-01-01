use safe_cex_engine::model::{OrderStatus, PlaceOrderOpts};
use safe_cex_engine::signing::{Identities, Provider};
use safe_cex_engine::{Action, Command, Engine, Event, HttpRequest, Notice, Outcome, Response};
use safe_cex_venue_derive::sign::{Action as Signed, E18, Network, TRADE_MODULE, TradeData};
use safe_cex_venue_derive::{Derive, Options};

const NOW: f64 = 1_796_221_963_877.;
const WALLET: &str = "0x1111111111111111111111111111111111111111";
// The public disposable signing-vector key; it controls no account.
const SESSION_KEY: &str = "0xe239cdc5fbe977a8a141b72194d3cf8c41bc5bc6";
const ASSET: &str = "0xAf65752C4643E25C02F693f9D4FE19cF23a095E3";
const MARKET: &str = r#"{"instrument_type":"perp","instrument_name":"ETH-PERP","is_active":true,"tick_size":"0.01","minimum_amount":"0.01","maximum_amount":"10000","amount_step":"0.001","maker_fee_rate":"0.0001","taker_fee_rate":"0.0003","base_fee":"0.01","base_currency":"ETH","quote_currency":"USDC","perp_details":{"srm_perp_margin_requirements":{"im_perp_req":"0.066","max_leverage":"15.15"}},"base_asset_address":"0xAf65752C4643E25C02F693f9D4FE19cF23a095E3","base_asset_sub_id":"0"}"#;

fn signer() -> (Provider, Identities) {
    signer_from("ab")
}
fn signer_from(byte: &str) -> (Provider, Identities) {
    let policy = serde_json::from_str(r#"{"primary":{"source":"scalarOnly","signingAlgorithm":"secp256k1Digest","secretEncoding":"hex","trimSigning":false}}"#).unwrap();
    let (provider, identities, _) = safe_cex_crypto::signer::LocalSigner::from_json_with_facts(
        serde_json::json!({"primary":{"secret":format!("0x{}", byte.repeat(32))}}).to_string(),
        policy,
        false,
    )
    .unwrap();
    (std::sync::Arc::new(provider), identities)
}

struct Harness {
    e: Engine<Derive>,
    actions: Vec<Action>,
    requests: Vec<HttpRequest>,
}

impl Harness {
    fn new() -> Self {
        Self::seeded(Self::booted(WALLET))
    }
    fn seeded(h: Self) -> Self {
        let mut h = Self::priced_from(h);
        h.subaccount();
        h
    }
    /// Markets and prices loaded, the account reads next.
    fn priced() -> Self {
        Self::priced_from(Self::booted(WALLET))
    }
    fn priced_from(mut h: Self) -> Self {
        h.reply(
            "/public/get_tickers",
            r#"{"result":{"tickers":{"ETH-PERP":{"t":1796221963877,"b":"2999","a":"3001","M":"3000","I":"3000","f":"0.0000125","minp":"2940.004","maxp":"3059.996","stats":{"p":"0.01"}}}}}"#,
        );
        h
    }
    fn subaccount(&mut self) {
        self.reply(
            "/private/get_trigger_orders",
            r#"{"result":{"subaccount_id":9,"orders":[]}}"#,
        );
        self.reply(
            "/private/get_subaccount",
            r#"{"result":{"subaccount_id":9,"subaccount_value":"10000","initial_margin":"8000","positions":[],"open_orders":[]}}"#,
        );
    }
    /// Markets loaded, the startup ticker read still in flight.
    fn booted(wallet: &str) -> Self {
        Self::booted_as(wallet, signer())
    }
    fn booted_as(wallet: &str, (provider, identities): (Provider, Identities)) -> Self {
        let mut e = safe_cex_engine::test_support::seeded_engine(Derive::new(Options {
            wallet: Some(wallet.into()),
            credentials: identities.primary.clone(),
            subaccount_id: Some(9),
            ..Default::default()
        }));
        e.set_signer(Some(provider)).unwrap();
        e.set_identities(identities).unwrap();
        e.initialize_address_nonce(NOW - 1.).unwrap();
        e.start(NOW);
        let mut h = Self {
            e,
            actions: vec![],
            requests: vec![],
        };
        h.collect();
        h.reply("/public/get_all_instruments", &format!(r#"{{"result":{{"instruments":[{MARKET}],"pagination":{{"count":1,"num_pages":1}}}}}}"#));
        h
    }
    /// Opens the public socket and delivers one ticker notification on it.
    fn ticker(&mut self, data: &str) {
        let socket = self
            .actions
            .iter()
            .find_map(|a| match a {
                Action::WsConnect { socket, url, .. } if !url.contains("private") => Some(*socket),
                _ => None,
            })
            .expect("public socket");
        self.e.handle(NOW, Event::WsOpened { socket });
        let text = format!(
            r#"{{"method":"subscription","params":{{"channel":"ticker_slim.ETH-PERP.1000","data":{{"instrument_ticker":{data}}}}}}}"#
        );
        self.e.handle(
            NOW,
            Event::WsMessage {
                socket,
                text: &text,
            },
        );
        self.collect();
    }
    /// The second socket, open and logged in.
    fn private_socket(&mut self) -> safe_cex_engine::SocketId {
        let mut sockets = self.actions.iter().filter_map(|a| match a {
            Action::WsConnect { socket, .. } => Some(*socket),
            _ => None,
        });
        let socket = sockets.next_back().expect("private socket");
        self.e.handle(NOW, Event::WsOpened { socket });
        let text = r#"{"id":"login","result":[9]}"#;
        self.e.handle(NOW, Event::WsMessage { socket, text });
        self.collect();
        socket
    }
    fn collect(&mut self) {
        for a in safe_cex_engine::test_support::prepared_actions(&mut self.e, NOW) {
            match a {
                Action::Http(r) => self.requests.push(r),
                a => self.actions.push(a),
            }
        }
    }
    fn take(&mut self, needle: &str) -> HttpRequest {
        let i = self
            .requests
            .iter()
            .position(|r| r.url.ends_with(needle))
            .unwrap_or_else(|| {
                panic!(
                    "no request {needle}: {:?}",
                    self.actions
                        .iter()
                        .filter_map(|a| match a {
                            Action::Notice(Notice::CommandFailed { error, .. }) =>
                                Some((error.message.clone(), error.outcome)),
                            _ => None,
                        })
                        .collect::<Vec<_>>()
                )
            });
        self.requests.remove(i)
    }
    fn answer(&mut self, request: &HttpRequest, status: u16, body: &str) {
        self.e.handle(
            NOW,
            Event::HttpResponse {
                request: request.id,
                response: Response {
                    status,
                    headers: "",
                    body,
                },
            },
        );
        self.collect();
    }
    fn reply(&mut self, needle: &str, body: &str) -> HttpRequest {
        let request = self.take(needle);
        self.answer(&request, 200, body);
        request
    }
    fn command(&mut self, command: Command) {
        self.e.handle(NOW, Event::Command(command));
        self.collect();
    }
    fn done(&self, id: u32) -> Option<&str> {
        self.actions.iter().find_map(|a| match a {
            Action::Notice(Notice::CommandDone { command, result }) if *command == id => {
                Some(result.as_str())
            }
            _ => None,
        })
    }
    fn failed(&self, id: u32) -> Option<&safe_cex_engine::VenueError> {
        self.actions.iter().find_map(|a| match a {
            Action::Notice(Notice::CommandFailed { command, error }) if *command == id => {
                Some(error)
            }
            _ => None,
        })
    }
}

#[path = "trading/cancel_several.rs"]
mod cancel_several;

fn opts(value: serde_json::Value) -> PlaceOrderOpts {
    serde_json::from_value(value).unwrap()
}

fn header<'a>(request: &'a HttpRequest, name: &str) -> &'a str {
    request
        .headers
        .iter()
        .find(|(n, _)| *n == name)
        .map(|(_, v)| v.as_str())
        .unwrap_or_else(|| panic!("missing header {name}"))
}

fn bytes(signature: &str) -> Vec<u8> {
    let raw = signature.strip_prefix("0x").unwrap();
    (0..raw.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&raw[i..i + 2], 16).unwrap())
        .collect()
}

const PLACED: &str = r#"{"result":{"order":{"order_id":"o-7","subaccount_id":9,"instrument_name":"ETH-PERP","direction":"buy","order_type":"limit","order_status":"open","time_in_force":"post_only","amount":"0.5","filled_amount":"0","limit_price":"2900.5","label":"caller-7","trigger_price":null,"trigger_type":null,"last_update_timestamp":1796221963877},"trades":[]}}"#;

#[test]
fn an_order_is_sent_when_the_protocol_clock_sits_apart_from_the_raw_clock() {
    // The nonce is raw host time and the stamp calibrated protocol time; after a
    // suspend or a clock correction they differ, and the engine must still sign.
    for skew in [90_000., -90_000.] {
        let mut h = Harness::new();
        assert!(h.e.sync_host_time(NOW, NOW + skew));
        h.command(Command::PlaceOrders {
            command: 7,
            orders: vec![opts(serde_json::json!({
                "symbol":"ETHUSDC","type":"limit","side":"buy","amount":0.5,"price":2900.5
            }))],
        });
        let request = h.take("/private/order");
        let body: serde_json::Value =
            serde_json::from_str(request.body.as_deref().unwrap()).unwrap();
        let nonce: u64 = body["nonce"].as_str().unwrap().parse().unwrap();
        let stamp: f64 = request
            .headers
            .iter()
            .find(|(name, _)| *name == "X-DeriveTimestamp")
            .map(|(_, value)| value.parse().unwrap())
            .unwrap();
        assert!(((nonce / 1_000_000) as f64 - NOW).abs() < 1_000., "{skew}");
        assert!((stamp - (NOW + skew)).abs() < 1_000., "{skew}");
    }
}

#[test]
fn limit_order_is_signed_and_its_reply_id_completes_the_command() {
    let mut h = Harness::new();
    h.command(Command::PlaceOrders {
        command: 7,
        orders: vec![opts(serde_json::json!({
            "symbol":"ETHUSDC","type":"limit","side":"buy","amount":0.5,"price":2900.5,
            "timeInForce":"PostOnly","clientOrderId":"caller-7"
        }))],
    });
    let request = h.take("/private/order");
    let body: serde_json::Value = serde_json::from_str(request.body.as_deref().unwrap()).unwrap();
    assert_eq!(body["instrument_name"], "ETH-PERP");
    assert_eq!(body["subaccount_id"], 9);
    assert_eq!(
        (
            &body["direction"],
            &body["order_type"],
            &body["time_in_force"]
        ),
        (&"buy".into(), &"limit".into(), &"post_only".into())
    );
    assert_eq!(
        (&body["amount"], &body["limit_price"]),
        (&"0.5".into(), &"2900.5".into())
    );
    // 2 × 0.0003 × 3000 (index above limit) + 0.01 / 0.5
    assert_eq!(body["max_fee"], "1.82");
    assert_eq!(body["label"], "caller-7");
    assert_eq!(body["referral_code"], "tealstreet");
    assert!(body.get("extra_fee").is_none());
    assert!(
        body["signer"]
            .as_str()
            .unwrap()
            .eq_ignore_ascii_case(SESSION_KEY)
    );
    assert!(body.get("reduce_only").is_none());
    let nonce: u64 = body["nonce"].as_str().unwrap().parse().unwrap();
    assert_eq!(nonce / 1_000_000 * 1_000_000, nonce - nonce % 1_000_000);
    assert!(nonce >= (NOW as u64 - 1) * 1_000_000);
    let expiry = body["signature_expiry_sec"].as_u64().unwrap();
    assert!(expiry >= NOW as u64 / 1000 + 99 * 86_400);
    // The signature recovers to the session key over the documented action digest.
    let data = TradeData {
        asset: safe_cex_venue_derive::sign::parse_address(ASSET).unwrap(),
        sub_id: [0; 32],
        limit_price: E18::parse("2900.5").unwrap(),
        amount: E18::parse("0.5").unwrap(),
        max_fee: E18::parse("1.82").unwrap(),
        recipient_id: 9,
        is_bid: true,
    }
    .encode()
    .unwrap();
    let digest = Signed {
        subaccount_id: 9,
        nonce,
        module: TRADE_MODULE,
        data: &data,
        expiry,
        owner: safe_cex_venue_derive::sign::parse_address(WALLET).unwrap(),
        signer: safe_cex_venue_derive::sign::parse_address(SESSION_KEY).unwrap(),
    }
    .digest(Network::Mainnet);
    let session = safe_cex_crypto::ethereum::get_address(SESSION_KEY).unwrap();
    assert!(safe_cex_crypto::ethereum::signed_by(
        &digest,
        &bytes(body["signature"].as_str().unwrap()),
        &session
    ));
    // The same request carries the session-login headers.
    assert_eq!(header(&request, "X-DeriveWallet"), WALLET);
    let stamp: u64 = header(&request, "X-DeriveTimestamp").parse().unwrap();
    assert!(safe_cex_crypto::ethereum::signed_by(
        &safe_cex_venue_derive::sign::login_digest(stamp),
        &bytes(header(&request, "X-DeriveSignature")),
        &session
    ));
    h.answer(&request, 200, PLACED);
    assert_eq!(h.done(7), Some(r#"["o-7"]"#));
    let order =
        h.e.store()
            .order("o-7")
            .expect("placed order is in the store");
    assert_eq!(order.status, OrderStatus::Open);
    assert_eq!(order.client_order_id.as_deref(), Some("caller-7"));
}

#[test]
fn market_order_uses_the_band_and_reduce_only_needs_immediate_execution() {
    let mut h = Harness::new();
    h.command(Command::PlaceOrders {
        command: 8,
        orders: vec![opts(serde_json::json!({
            "symbol":"ETHUSDC","type":"market","side":"sell","amount":0.5,"reduceOnly":true
        }))],
    });
    let request = h.take("/private/order");
    let body: serde_json::Value = serde_json::from_str(request.body.as_deref().unwrap()).unwrap();
    assert_eq!(body["order_type"], "market");
    assert!(body.get("time_in_force").is_none());
    // A sell is bounded below by minp, aligned up to the tick.
    assert_eq!(body["limit_price"], "2940.01");
    assert_eq!(body["reduce_only"], true);
    let expiry = body["signature_expiry_sec"].as_u64().unwrap();
    assert_eq!(expiry, NOW as u64 / 1000 + 300);

    h.command(Command::PlaceOrders {
        command: 9,
        orders: vec![opts(serde_json::json!({
            "symbol":"ETHUSDC","type":"limit","side":"sell","amount":0.5,"price":3100,"reduceOnly":true
        }))],
    });
    assert_eq!(h.failed(9).unwrap().outcome, Some(Outcome::NotSent));
}

#[test]
fn refusal_is_rejected_and_an_unconfirmed_reply_is_unknown() {
    let mut h = Harness::new();
    let order = || {
        vec![opts(serde_json::json!({
            "symbol":"ETHUSDC","type":"limit","side":"buy","amount":0.5,"price":2900
        }))]
    };
    h.command(Command::PlaceOrders {
        command: 10,
        orders: order(),
    });
    let request = h.take("/private/order");
    h.answer(
        &request,
        200,
        r#"{"error":{"code":11000,"message":"Insufficient funds"}}"#,
    );
    let error = h.failed(10).unwrap();
    assert_eq!(error.outcome, Some(Outcome::Rejected));
    assert!(error.message.contains("Insufficient funds"));

    h.command(Command::PlaceOrders {
        command: 11,
        orders: order(),
    });
    let request = h.take("/private/order");
    h.answer(&request, 502, "bad gateway");
    assert_eq!(h.failed(11).unwrap().outcome, Some(Outcome::Unknown));
}

/// A reply that filled, or may have, withdraws the empty list's proof until the next read.
#[test]
fn a_write_reply_that_may_have_filled_withdraws_the_position_proof() {
    let partly = PLACED.replace(r#""filled_amount":"0""#, r#""filled_amount":"0.2""#);
    assert_ne!(partly, PLACED);
    let refused = r#"{"error":{"code":11000,"message":"Insufficient funds"}}"#;
    let (amended, id_only) = (
        r#"{"result":{"cancelled_order":null,"order":{"order_id":"o-9"},"trades":[],"create_order_error":null}}"#,
        r#"{"result":{"order":{"order_id":"o-7"},"trades":[]}}"#,
    );
    for (status, body, keeps) in [
        (200, PLACED, true),
        (200, refused, true),
        (200, partly.as_str(), false),
        (200, id_only, false),
        (200, r#"{"result":{"order":{"order_id":""}}}"#, false),
        (502, "bad gateway", false),
        (0, "connection lost", false),
    ] {
        let mut h = Harness::new();
        assert!(h.e.store().positions_complete());
        h.command(Command::PlaceOrders {
            command: 70,
            orders: vec![opts(serde_json::json!({
                "symbol":"ETHUSDC","type":"limit","side":"buy","amount":0.5,"price":2900
            }))],
        });
        let request = h.take("/private/order");
        if status == 0 {
            let request = request.id;
            h.e.handle(
                NOW,
                Event::HttpFailed {
                    request,
                    error: body,
                },
            );
            h.collect();
        } else {
            h.answer(&request, status, body);
        }
        assert_eq!(h.e.store().positions_complete(), keeps, "{body}");
        h.subaccount();
        assert!(h.e.store().positions_complete(), "{body}");
    }
    for body in [amended, r#"{"result":{}}"#, "{}"] {
        let mut h = Harness::new();
        h.command(Command::PlaceOrders {
            command: 71,
            orders: vec![opts(serde_json::json!({
                "symbol":"ETHUSDC","type":"limit","side":"buy","amount":0.5,"price":2900
            }))],
        });
        let request = h.take("/private/order");
        h.answer(&request, 200, PLACED);
        h.command(Command::AmendOrder {
            command: 72,
            id: "o-7".into(),
            price: Some(2910.),
            amount: None,
        });
        let request = h.take("/private/replace");
        h.answer(&request, 200, body);
        assert!(!h.e.store().positions_complete(), "{body}");
    }
}

#[test]
fn cancel_names_the_order_and_its_instrument() {
    let mut h = Harness::new();
    h.command(Command::PlaceOrders {
        command: 7,
        orders: vec![opts(serde_json::json!({
            "symbol":"ETHUSDC","type":"limit","side":"buy","amount":0.5,"price":2900.5,
            "timeInForce":"PostOnly","clientOrderId":"caller-7"
        }))],
    });
    let request = h.take("/private/order");
    h.answer(&request, 200, PLACED);
    h.command(Command::CancelOrders {
        command: 12,
        ids: vec!["o-7".into()],
    });
    let request = h.take("/private/cancel");
    assert_eq!(
        request.body.as_deref(),
        Some(r#"{"order_id":"o-7","subaccount_id":9,"instrument_name":"ETH-PERP"}"#)
    );
    assert_eq!(header(&request, "X-DeriveWallet"), WALLET);
    h.answer(
        &request,
        200,
        &PLACED.replace(r#""order_status":"open""#, r#""order_status":"cancelled""#),
    );
    assert_eq!(h.done(12), Some("[]"));
    assert!(h.e.store().order("o-7").is_none());

    h.command(Command::CancelSymbolOrders {
        command: 13,
        symbol: "ETHUSDC".into(),
    });
    let request = h.take("/private/cancel_by_instrument");
    assert_eq!(
        request.body.as_deref(),
        Some(r#"{"subaccount_id":9,"instrument_name":"ETH-PERP"}"#)
    );
    h.answer(&request, 200, r#"{"result":0}"#);
    assert_eq!(h.done(13), Some("[]"));
}

#[test]
fn a_queued_market_order_signs_the_band_in_force_when_released() {
    let mut h = Harness::new();
    h.command(Command::PlaceOrders {
        command: 40,
        orders: vec![opts(serde_json::json!({
            "symbol":"ETHUSDC","type":"limit","side":"buy","amount":0.5,"price":2900
        }))],
    });
    let first = h.take("/private/order");
    h.command(Command::PlaceOrders {
        command: 41,
        orders: vec![opts(serde_json::json!({
            "symbol":"ETHUSDC","type":"market","side":"buy","amount":0.5
        }))],
    });
    // The band narrows and the index moves while the market buy waits behind the limit order.
    h.ticker(r#"{"t":1796221963878,"I":"3010","maxp":"3049.996"}"#);
    h.answer(
        &first,
        200,
        r#"{"result":{"order":{"order_id":"o-1","subaccount_id":9,"instrument_name":"ETH-PERP","direction":"buy","order_type":"limit","order_status":"open","time_in_force":"gtc","amount":"0.5","filled_amount":"0","limit_price":"2900","label":null,"last_update_timestamp":1796221963877},"trades":[]}}"#,
    );
    let request = h.take("/private/order");
    let body: serde_json::Value = serde_json::from_str(request.body.as_deref().unwrap()).unwrap();
    assert_eq!(body["limit_price"], "3049.99");
    // 2 × 0.0003 × 3049.99 + 0.01 / 0.5, rounded up to 1e-6.
    assert_eq!(body["max_fee"], "1.849994");
}

#[test]
fn a_placement_reply_with_only_an_id_completes_the_command() {
    let mut h = Harness::new();
    h.command(Command::PlaceOrders {
        command: 42,
        orders: vec![opts(serde_json::json!({
            "symbol":"ETHUSDC","type":"limit","side":"buy","amount":0.5,"price":2900
        }))],
    });
    let request = h.take("/private/order");
    h.answer(
        &request,
        200,
        r#"{"result":{"order":{"order_id":"o-7"},"trades":[]}}"#,
    );
    assert_eq!(h.done(42), Some(r#"["o-7"]"#));
    // The row did not decode, so the follow-up snapshot settles it.
    assert!(h.e.store().order("o-7").is_none());
    h.take("/private/get_trigger_orders");

    h.command(Command::PlaceOrders {
        command: 43,
        orders: vec![opts(serde_json::json!({
            "symbol":"ETHUSDC","type":"limit","side":"buy","amount":0.5,"price":2900
        }))],
    });
    let request = h.take("/private/order");
    h.answer(
        &request,
        200,
        r#"{"result":{"order":{"order_id":""},"trades":[]}}"#,
    );
    assert_eq!(h.failed(43).unwrap().outcome, Some(Outcome::Unknown));
}

#[test]
fn an_owner_wallet_without_its_prefix_signs_and_logs_in() {
    let mut h = Harness::booted(&WALLET[2..]);
    h.reply(
        "/public/get_tickers",
        r#"{"result":{"tickers":{"ETH-PERP":{"t":1796221963877,"b":"2999","a":"3001","M":"3000","I":"3000","f":"0.0000125","minp":"2940.004","maxp":"3059.996","stats":{"p":"0.01"}}}}}"#,
    );
    h.reply(
        "/private/get_trigger_orders",
        r#"{"result":{"subaccount_id":9,"orders":[]}}"#,
    );
    let request = h.reply(
        "/private/get_subaccount",
        r#"{"result":{"subaccount_id":9,"subaccount_value":"10000","initial_margin":"8000","positions":[],"open_orders":[]}}"#,
    );
    assert_eq!(header(&request, "X-DeriveWallet"), WALLET);
    h.command(Command::PlaceOrders {
        command: 44,
        orders: vec![opts(serde_json::json!({
            "symbol":"ETHUSDC","type":"limit","side":"buy","amount":0.5,"price":2900
        }))],
    });
    let request = h.take("/private/order");
    assert_eq!(header(&request, "X-DeriveWallet"), WALLET);
}

#[test]
fn a_live_band_outranks_the_startup_ticker_read_it_overtook() {
    let mut h = Harness::booted(WALLET);
    h.ticker(r#"{"t":1796221963878,"maxp":"3049.996"}"#);
    // The startup read, older than that notification, still carries the wider ceiling.
    h.reply(
        "/public/get_tickers",
        r#"{"result":{"tickers":{"ETH-PERP":{"t":1796221963877,"b":"2999","a":"3001","M":"3000","I":"3000","f":"0.0000125","minp":"2940.004","maxp":"3059.996","stats":{"p":"0.01"}}}}}"#,
    );
    h.subaccount();
    h.command(Command::PlaceOrders {
        command: 45,
        orders: vec![opts(serde_json::json!({
            "symbol":"ETHUSDC","type":"market","side":"buy","amount":0.5
        }))],
    });
    let request = h.take("/private/order");
    let body: serde_json::Value = serde_json::from_str(request.body.as_deref().unwrap()).unwrap();
    // The live ceiling stands; the read filled only the floor.
    assert_eq!(body["limit_price"], "3049.99");
    h.command(Command::PlaceOrders {
        command: 46,
        orders: vec![opts(serde_json::json!({
            "symbol":"ETHUSDC","type":"market","side":"sell","amount":0.5
        }))],
    });
    h.answer(
        &request,
        200,
        r#"{"result":{"order":{"order_id":"o-8"},"trades":[]}}"#,
    );
    let request = h.take("/private/order");
    let body: serde_json::Value = serde_json::from_str(request.body.as_deref().unwrap()).unwrap();
    assert_eq!(body["limit_price"], "2940.01");
}

#[test]
fn amend_replaces_the_open_size_guarded_by_its_fill() {
    let mut h = Harness::new();
    h.command(Command::PlaceOrders {
        command: 7,
        orders: vec![opts(serde_json::json!({
            "symbol":"ETHUSDC","type":"limit","side":"buy","amount":0.5,"price":2900.5,
            "timeInForce":"PostOnly","clientOrderId":"caller-7"
        }))],
    });
    let request = h.take("/private/order");
    h.answer(&request, 200, PLACED);
    h.command(Command::AmendOrder {
        command: 14,
        id: "o-7".into(),
        price: Some(2910.),
        amount: None,
    });
    let request = h.take("/private/replace");
    let body: serde_json::Value = serde_json::from_str(request.body.as_deref().unwrap()).unwrap();
    assert_eq!(body["order_id_to_cancel"], "o-7");
    assert_eq!(body["expected_filled_amount"], "0");
    assert_eq!(
        (&body["limit_price"], &body["amount"]),
        (&"2910".into(), &"0.5".into())
    );
    assert_eq!(body["time_in_force"], "post_only");
    assert_eq!(body["label"], "caller-7");
    assert_eq!(body["referral_code"], safe_cex_venue_derive::REFERRAL_CODE);
    assert!(body.get("extra_fee").is_none());
    assert!(body["signature"].as_str().unwrap().starts_with("0x"));
    let replaced = PLACED
        .replace(r#""order_id":"o-7""#, r#""order_id":"o-9""#)
        .replace(r#""limit_price":"2900.5""#, r#""limit_price":"2910""#);
    let new_order = &replaced
        [replaced.find(r#"{"order_id""#).unwrap()..replaced.rfind(r#","trades""#).unwrap()];
    let reply = format!(
        r#"{{"result":{{"cancelled_order":{},"order":{new_order},"trades":[],"create_order_error":null}}}}"#,
        PLACED[PLACED.find(r#"{"order_id""#).unwrap()..PLACED.rfind(r#","trades""#).unwrap()]
            .replace(r#""order_status":"open""#, r#""order_status":"cancelled""#)
    );
    h.answer(&request, 200, &reply);
    assert_eq!(h.done(14), Some(r#"["o-9"]"#));
    assert!(h.e.store().order("o-7").is_none());
    assert_eq!(h.e.store().order("o-9").unwrap().price, 2910.);

    // An off-step price is refused before anything is signed, as placement refuses it.
    h.command(Command::AmendOrder {
        command: 16,
        id: "o-9".into(),
        price: Some(2910.0001),
        amount: None,
    });
    let error = h.failed(16).unwrap();
    assert_eq!(error.outcome, Some(safe_cex_engine::Outcome::NotSent));
    assert!(
        error.message.contains("market precision"),
        "{}",
        error.message
    );

    // A reply with neither a new order nor an error is Unknown and keeps the old row.
    h.command(Command::AmendOrder {
        command: 17,
        id: "o-9".into(),
        price: Some(2915.),
        amount: Some(0.6006),
    });
    let request = h.take("/private/replace");
    let body: serde_json::Value = serde_json::from_str(request.body.as_deref().unwrap()).unwrap();
    assert_eq!(body["amount"], "0.6", "a new size rounds down (TEAL-1400)");
    h.answer(
        &request,
        200,
        r#"{"result":{"cancelled_order":null,"order":null,"trades":null,"create_order_error":null}}"#,
    );
    assert_eq!(
        h.failed(17).unwrap().outcome,
        Some(safe_cex_engine::Outcome::Unknown)
    );
    assert!(h.e.store().order("o-9").is_some());

    // A replace that cancels the old order but refuses the new one is not "nothing happened".
    h.command(Command::AmendOrder {
        command: 15,
        id: "o-9".into(),
        price: Some(2920.),
        amount: None,
    });
    let request = h.take("/private/replace");
    h.answer(
        &request,
        200,
        &format!(
            r#"{{"result":{{"cancelled_order":{},"order":null,"trades":null,"create_order_error":{{"code":11000,"message":"Insufficient funds"}}}}}}"#,
            new_order.replace(r#""order_status":"open""#, r#""order_status":"cancelled""#)
        ),
    );
    let error = h.failed(15).unwrap();
    assert_eq!(error.outcome, None);
    assert!(error.message.contains("refused its replacement"));
    assert!(h.e.store().order("o-9").is_none());
}

const STOP: &str = r#"{"order_id":"s-1","subaccount_id":9,"instrument_name":"ETH-PERP","direction":"sell","order_type":"market","order_status":"untriggered","time_in_force":"gtc","amount":"0.5","filled_amount":"0","limit_price":"2744.01","label":null,"trigger_price":"2800","trigger_type":"stoploss","last_update_timestamp":1796221963877}"#;

#[test]
fn stop_loss_is_a_mark_trigger_with_a_band_scaled_limit() {
    let mut h = Harness::new();
    h.command(Command::PlaceOrders {
        command: 20,
        orders: vec![opts(serde_json::json!({
            "symbol":"ETHUSDC","type":"stop_market","side":"sell","amount":0.5,"triggerPrice":2800,"reduceOnly":true
        }))],
    });
    let request = h.take("/private/order");
    let body: serde_json::Value = serde_json::from_str(request.body.as_deref().unwrap()).unwrap();
    assert_eq!(
        (
            &body["trigger_type"],
            &body["trigger_price_type"],
            &body["trigger_price"]
        ),
        (&"stoploss".into(), &"mark".into(), &"2800".into())
    );
    assert_eq!(body["order_type"], "market");
    assert_eq!(body["referral_code"], safe_cex_venue_derive::REFERRAL_CODE);
    // minp / mark scaled to the trigger: 2800 × 2940.004 / 3000, rounded up to the tick.
    assert_eq!(body["limit_price"], "2744.01");
    assert_eq!(body["reduce_only"], true);
    let expiry = body["signature_expiry_sec"].as_u64().unwrap();
    assert_eq!(expiry, NOW as u64 / 1000 + 60 * 86_400);
    h.answer(
        &request,
        200,
        &format!(r#"{{"result":{{"order":{STOP},"trades":[]}}}}"#),
    );
    assert_eq!(h.done(20), Some(r#"["s-1"]"#));
    let stop =
        h.e.store()
            .order("s-1")
            .expect("untriggered stop is listed");
    assert_eq!(
        (stop.kind, stop.price),
        (safe_cex_engine::model::OrderType::StopLoss, 2800.)
    );

    // The follow-up snapshot keeps it: open_orders leaves triggers out, get_trigger_orders has it.
    h.reply(
        "/private/get_trigger_orders",
        &format!(r#"{{"result":{{"subaccount_id":9,"orders":[{STOP}]}}}}"#),
    );
    h.reply(
        "/private/get_subaccount",
        r#"{"result":{"subaccount_id":9,"subaccount_value":"10000","initial_margin":"8000","positions":[],"open_orders":[]}}"#,
    );
    assert!(h.e.store().order("s-1").is_some());

    h.command(Command::CancelSymbolOrders {
        command: 21,
        symbol: "ETHUSDC".into(),
    });
    let request = h.take("/private/cancel_by_instrument");
    h.answer(&request, 200, r#"{"result":0}"#);
    let request = h.take("/private/cancel_trigger_order");
    assert_eq!(
        request.body.as_deref(),
        Some(r#"{"order_id":"s-1","subaccount_id":9}"#)
    );
    h.answer(
        &request,
        200,
        &format!(
            r#"{{"result":{}}}"#,
            STOP.replace(
                r#""order_status":"untriggered""#,
                r#""order_status":"cancelled""#
            )
        ),
    );
    assert_eq!(h.done(21), Some("[]"));
    assert!(h.e.store().order("s-1").is_none());

    // A non-mark trigger is refused before sending.
    h.command(Command::PlaceOrders {
        command: 22,
        orders: vec![opts(serde_json::json!({
            "symbol":"ETHUSDC","type":"take_profit_market","side":"sell","amount":0.5,"triggerPrice":3200,"triggerType":"last_price"
        }))],
    });
    assert_eq!(h.failed(22).unwrap().outcome, Some(Outcome::NotSent));
}

#[test]
fn cancel_by_symbol_leaves_a_stop_still_being_placed_and_reaches_it_later() {
    let mut h = Harness::new();
    h.command(Command::PlaceOrders {
        command: 30,
        orders: vec![opts(serde_json::json!({
            "symbol":"ETHUSDC","type":"stop_market","side":"sell","amount":0.5,"triggerPrice":2800,"reduceOnly":true
        }))],
    });
    let place = h.take("/private/order");
    // Queued while the stop's placement is still in flight, so the store has no row for it yet.
    h.command(Command::CancelSymbolOrders {
        command: 31,
        symbol: "ETHUSDC".into(),
    });
    assert!(h.e.store().order("s-1").is_none());
    h.answer(
        &place,
        200,
        &format!(r#"{{"result":{{"order":{STOP},"trades":[]}}}}"#),
    );
    assert_eq!(h.done(30), Some(r#"["s-1"]"#));
    assert_eq!(
        h.failed(31).unwrap().message,
        safe_cex_engine::error::KEPT_AFTER_CANCEL_ALL
    );
    // The next one reaches it, though the store may still have no row for it.
    h.command(Command::CancelSymbolOrders {
        command: 32,
        symbol: "ETHUSDC".into(),
    });
    let request = h.take("/private/cancel_by_instrument");
    h.answer(&request, 200, r#"{"result":0}"#);
    let request = h.take("/private/cancel_trigger_order");
    assert_eq!(
        request.body.as_deref(),
        Some(r#"{"order_id":"s-1","subaccount_id":9}"#)
    );
    h.answer(
        &request,
        200,
        &format!(
            r#"{{"result":{}}}"#,
            STOP.replace(
                r#""order_status":"untriggered""#,
                r#""order_status":"cancelled""#
            )
        ),
    );
    assert_eq!(h.done(32), Some("[]"));
    assert!(h.e.store().order("s-1").is_none());
}

const NEW_STOP: &str = r#"{"symbol":"ETHUSDC","type":"stop_market","side":"sell","amount":0.5,"triggerPrice":2800,"reduceOnly":true}"#;

/// An order rests and `new`, a stop or closing order, is still being placed when the whole symbol is
/// cancelled: the order goes by ID at once. Returns the new one's request.
fn cancel_all_beside(h: &mut Harness, new: &str) -> HttpRequest {
    h.command(Command::PlaceOrders {
        command: 1,
        orders: vec![opts(serde_json::json!({
            "symbol":"ETHUSDC","type":"limit","side":"buy","amount":0.5,"price":2900.5
        }))],
    });
    h.reply("/private/order", PLACED);
    h.command(Command::PlaceOrders {
        command: 2,
        orders: vec![serde_json::from_str(new).unwrap()],
    });
    let stop = h.take("/private/order");
    h.command(Command::CancelSymbolOrders {
        command: 3,
        symbol: "ETHUSDC".into(),
    });
    stop
}

fn cancelled() -> String {
    PLACED.replace(r#""order_status":"open""#, r#""order_status":"cancelled""#)
}

/// The request for the whole instrument also reaches an order that isn't in the list yet.
#[test]
fn cancel_by_symbol_reaches_an_order_that_is_not_listed_yet() {
    let mut h = Harness::new();
    let stop = cancel_all_beside(&mut h, NEW_STOP);
    let row = h.e.store().order("o-7").unwrap().clone();
    h.answer(
        &stop,
        200,
        r#"{"error":{"code":11021,"message":"Instrument is not live"}}"#,
    );
    assert!(h.failed(2).is_some());
    let cancel = h.take("/private/cancel");
    let body = cancelled();
    h.e.handle(
        NOW,
        Event::HttpResponse {
            request: cancel.id,
            response: Response {
                status: 200,
                headers: "",
                body: &body,
            },
        },
    );
    h.e.store_mut().upsert_order(row);
    h.collect();
    let whole = h.take("/private/cancel_by_instrument");
    assert_eq!(
        whole.body.as_deref(),
        Some(r#"{"subaccount_id":9,"instrument_name":"ETH-PERP"}"#)
    );
    h.answer(&whole, 200, r#"{"result":1}"#);
    assert!(h.done(3).is_some(), "{:?}", h.failed(3));
}

/// The stream may tell an order's whole life before the placement is answered. An order that ended is
/// then not asked for by a cancel of the whole symbol beside a new stop; what is left of one is.
#[test]
fn cancel_by_symbol_knows_an_order_that_ended_before_its_answer() {
    let open = r#""order_status":"open""#;
    let none = r#""filled_amount":"0""#;
    for (last, asked) in [
        (r#""order_status":"filled""#, false),
        (r#""order_status":"cancelled""#, false),
        (open, true),
    ] {
        let mut h = Harness::new();
        let socket = h.private_socket();
        h.command(Command::PlaceOrders {
            command: 1,
            orders: vec![opts(serde_json::json!({
                "symbol":"ETHUSDC","type":"limit","side":"buy","amount":0.5,"price":2900.5
            }))],
        });
        let placed = h.take("/private/order");
        let filled = if asked { "0.2" } else { "0.5" };
        let end = PLACED
            .replace(open, last)
            .replace(none, &format!(r#""filled_amount":"{filled}""#));
        for reply in [PLACED, &end] {
            let reply: serde_json::Value = serde_json::from_str(reply).unwrap();
            let row = &reply["result"]["order"];
            let text = format!(
                r#"{{"method":"subscription","params":{{"channel":"9.orders","data":[{row}]}}}}"#
            );
            let text = &text;
            h.e.handle(NOW, Event::WsMessage { socket, text });
            h.collect();
        }
        assert_eq!(h.e.store().order("o-7").is_some(), asked, "{last}");
        h.answer(&placed, 200, &end);
        h.command(Command::PlaceOrders {
            command: 2,
            orders: vec![serde_json::from_str(NEW_STOP).unwrap()],
        });
        let stop = h.take("/private/order");
        h.command(Command::CancelSymbolOrders {
            command: 3,
            symbol: "ETHUSDC".into(),
        });
        h.answer(
            &stop,
            200,
            &format!(r#"{{"result":{{"order":{STOP},"trades":[]}}}}"#),
        );
        let by_id = |r: &HttpRequest| r.url.ends_with("/private/cancel");
        assert_eq!(h.requests.iter().any(by_id), asked, "{last}");
        if asked {
            h.reply("/private/cancel", &cancelled());
        }
        // Only the new stop is left, and that is all it says.
        assert_eq!(
            h.failed(3).unwrap().message,
            safe_cex_engine::error::KEPT_AFTER_CANCEL_ALL,
            "{last}"
        );
    }
}

/// The request for the whole instrument would take the new stop too.
#[test]
fn cancel_by_symbol_names_only_its_orders_when_a_stop_was_placed_meanwhile() {
    let mut h = Harness::new();
    let stop = cancel_all_beside(&mut h, NEW_STOP);
    h.answer(
        &stop,
        200,
        &format!(r#"{{"result":{{"order":{STOP},"trades":[]}}}}"#),
    );
    h.reply("/private/cancel", &cancelled());
    let whole = |r: &HttpRequest| r.url.ends_with("/private/cancel_by_instrument");
    assert!(!h.requests.iter().any(whole));
    assert_eq!(
        h.failed(3).unwrap().message,
        safe_cex_engine::error::KEPT_AFTER_CANCEL_ALL
    );
}

/// A closing order without an answer may be there, so the request for the whole instrument does not
/// go out.
#[test]
fn cancel_by_symbol_beside_a_closing_order_that_timed_out_spares_it() {
    let mut h = Harness::new();
    let close = r#"{"symbol":"ETHUSDC","type":"limit","side":"sell","amount":0.5,"price":2990,"reduceOnly":true,"timeInForce":"ImmediateOrCancel"}"#;
    let request = cancel_all_beside(&mut h, close).id;
    h.e.handle(
        NOW,
        Event::HttpFailed {
            request,
            error: "timed out",
        },
    );
    h.collect();
    assert_eq!(h.failed(2).unwrap().outcome, Some(Outcome::Unknown));
    h.reply("/private/cancel", &cancelled());
    let whole = |r: &HttpRequest| r.url.ends_with("/private/cancel_by_instrument");
    assert!(!h.requests.iter().any(whole));
    let error = h.failed(3).unwrap();
    assert_eq!(error.outcome, Some(Outcome::Unknown));
    assert_eq!(
        error.message,
        safe_cex_engine::error::UNCERTAIN_AFTER_CANCEL_ALL
    );
}

#[test]
fn cancel_by_symbol_leaves_out_a_stop_already_cancelled_whose_row_is_back() {
    let mut h = Harness::new();
    h.command(Command::PlaceOrders {
        command: 1,
        orders: vec![opts(serde_json::json!({
            "symbol":"ETHUSDC","type":"stop_market","side":"sell","amount":0.5,"triggerPrice":2800,"reduceOnly":true
        }))],
    });
    h.reply(
        "/private/order",
        &format!(r#"{{"result":{{"order":{STOP},"trades":[]}}}}"#),
    );
    let row = h.e.store().order("s-1").unwrap().clone();
    h.command(Command::CancelOrders {
        command: 2,
        ids: vec!["s-1".into()],
    });
    let ended = STOP.replace("untriggered", "cancelled");
    h.reply(
        "/private/cancel_trigger_order",
        &format!(r#"{{"result":{ended}}}"#),
    );
    assert!(h.done(2).is_some());
    h.e.store_mut().upsert_order(row);
    h.command(Command::CancelSymbolOrders {
        command: 3,
        symbol: "ETHUSDC".into(),
    });
    h.reply("/private/cancel_by_instrument", r#"{"result":0}"#);
    let again = |r: &HttpRequest| r.url.ends_with("/private/cancel_trigger_order");
    assert!(!h.requests.iter().any(again));
    assert!(h.done(3).is_some(), "{:?}", h.failed(3));
}

#[test]
fn a_queued_stop_scales_the_band_in_force_when_released() {
    let mut h = Harness::new();
    h.command(Command::PlaceOrders {
        command: 50,
        orders: vec![opts(serde_json::json!({
            "symbol":"ETHUSDC","type":"limit","side":"buy","amount":0.5,"price":2900
        }))],
    });
    let first = h.take("/private/order");
    h.command(Command::PlaceOrders {
        command: 51,
        orders: vec![opts(serde_json::json!({
            "symbol":"ETHUSDC","type":"stop_market","side":"sell","amount":0.5,"triggerPrice":2800,"reduceOnly":true
        }))],
    });
    // The floor and mark move while the stop waits behind the limit order.
    h.ticker(r#"{"t":1796221963878,"M":"2950","minp":"2891"}"#);
    h.answer(
        &first,
        200,
        r#"{"result":{"order":{"order_id":"o-1"},"trades":[]}}"#,
    );
    let request = h.take("/private/order");
    let body: serde_json::Value = serde_json::from_str(request.body.as_deref().unwrap()).unwrap();
    assert_eq!(body["trigger_price"], "2800");
    // 2891 × 2800 / 2950 = 2744.0, rounded up to the tick: the band and mark at release.
    assert_eq!(body["limit_price"], "2744");
}

#[test]
fn a_replace_reply_is_read_by_its_new_order_id() {
    let mut h = Harness::new();
    h.command(Command::PlaceOrders {
        command: 60,
        orders: vec![opts(serde_json::json!({
            "symbol":"ETHUSDC","type":"limit","side":"buy","amount":0.5,"price":2900.5,
            "timeInForce":"PostOnly","clientOrderId":"caller-7"
        }))],
    });
    let request = h.take("/private/order");
    h.answer(&request, 200, PLACED);

    // An empty id names no new order: Unknown, and the old row stays.
    h.command(Command::AmendOrder {
        command: 61,
        id: "o-7".into(),
        price: Some(2910.),
        amount: None,
    });
    let request = h.take("/private/replace");
    h.answer(
        &request,
        200,
        r#"{"result":{"cancelled_order":null,"order":{"order_id":""},"trades":[],"create_order_error":null}}"#,
    );
    assert_eq!(h.failed(61).unwrap().outcome, Some(Outcome::Unknown));
    assert!(h.e.store().order("o-7").is_some());
    h.reply(
        "/private/get_trigger_orders",
        r#"{"result":{"subaccount_id":9,"orders":[]}}"#,
    );

    h.reply(
        "/private/get_subaccount",
        &PLACED
            .replace(r#"{"result":{"order":"#, r#"{"result":{"subaccount_id":9,"subaccount_value":"10000","initial_margin":"8000","positions":[],"open_orders":["#)
            .replace(r#","trades":[]}}"#, "]}}"),
    );

    // An id whose row does not decode still completes the command; the snapshot settles the row.
    h.command(Command::AmendOrder {
        command: 62,
        id: "o-7".into(),
        price: Some(2910.),
        amount: None,
    });
    let request = h.take("/private/replace");
    h.answer(
        &request,
        200,
        r#"{"result":{"cancelled_order":null,"order":{"order_id":"o-9"},"trades":[],"create_order_error":null}}"#,
    );
    assert_eq!(h.done(62), Some(r#"["o-9"]"#));
    assert!(h.e.store().order("o-7").is_none());
}

/// TEAL-1219: a long scaled order goes out one order at a time, inside the documented limit.
#[test]
fn a_long_scaled_order_stays_inside_the_order_limit() {
    for legs in [100, 340] {
        // Nonces are shared by key across this process, and this test runs minutes ahead.
        let mut h = Harness::seeded(Harness::booted_as(WALLET, signer_from("cd")));
        let orders = (0..legs)
            .map(|_| {
                opts(serde_json::json!({
                    "symbol":"ETHUSDC","type":"limit","side":"buy","amount":0.5,"price":2900.5,
                }))
            })
            .collect();
        let ladder = safe_cex_engine::test_support::ladder(&mut h.e, NOW, orders, |r, n| {
            r.url
                .ends_with("/private/order")
                .then(|| PLACED.replace("o-7", &format!("o-{n}")))
        });
        assert_eq!(ladder.placed(), legs);
        assert_eq!(ladder.sent.len(), legs);
        assert!(ladder.most_in(5_000.) <= 5, "{}", ladder.most_in(5_000.));
    }
}

/// Nonces are shared by key across this process, so each run signs with its own.
fn long_ladder(
    key: &str,
    legs: usize,
    commands: Vec<(usize, Command)>,
    between: bool,
) -> safe_cex_engine::test_support::Interrupted {
    let mut h = Harness::seeded(Harness::booted_as(WALLET, signer_from(key)));
    let order = opts(serde_json::json!({
        "symbol":"ETHUSDC","type":"limit","side":"buy","amount":0.5,"price":2900.5,
    }));
    let orders = vec![order; legs];
    safe_cex_engine::test_support::interrupted(&mut h.e, NOW, orders, commands, between, |r, n| {
        match r.url.rsplit('/').next().unwrap() {
            "order" => Some(PLACED.replace("o-7", &format!("o-{n}"))),
            "replace" => Some(PLACED.replace("o-7", "r-1")),
            "cancel" => Some(PLACED.replace(r#""open""#, r#""cancelled""#)),
            "cancel_by_instrument" => Some(r#"{"result":0}"#.into()),
            _ => None,
        }
    })
}
use safe_cex_engine::test_support::LADDER;

/// TEAL-1219: a cancel that covers a long scaled order ends it, and does not wait for it.
#[test]
fn a_cancel_ends_a_long_scaled_order_at_once() {
    let by_id = Command::CancelOrders {
        command: 2,
        ids: vec!["o-3".into()],
    };
    let symbol = Command::CancelSymbolOrders {
        command: 2,
        symbol: "ETHUSDC".into(),
    };
    for (key, cancel, between) in [
        ("a1", by_id.clone(), false),
        ("a2", symbol.clone(), false),
        ("a5", by_id, true),
        ("a6", symbol, true),
    ] {
        let run = long_ladder(key, 100, vec![(20, cancel)], between);
        assert_eq!(run.count("/private/order"), 20, "{:?}", run.ended);
        run.follows_at_once(20, "/private/cancel");
        let (placed, words) = run.stopped(LADDER);
        assert_eq!(placed, 20);
        assert!(
            words.contains("weren’t sent because you cancelled the orders"),
            "{words}"
        );
        let outcome = run.result(LADDER).as_ref().unwrap_err().outcome;
        assert_ne!(outcome, Some(safe_cex_engine::Outcome::Unknown));
        run.succeeded(2);
    }
}

/// TEAL-1219: closing positions never waits behind a long scaled order, which goes on after it.
#[test]
fn a_close_goes_ahead_of_a_long_scaled_order() {
    for (key, between) in [("a8", false), ("a9", true)] {
        let close = Command::PlaceOrders {
            command: 2,
            orders: vec![
                opts(serde_json::json!({
                    "symbol":"ETHUSDC","type":"market","side":"sell","amount":0.5,
                }));
                2
            ],
        };
        let run = long_ladder(key, 100, vec![(20, close)], between);
        run.close_goes_first(20, "\"order_type\":\"market\"");
        run.succeeded(2);
        run.succeeded(LADDER);
    }
}

#[test]
fn an_unrelated_amend_runs_between_two_legs() {
    for (key, between) in [("a3", false), ("a7", true)] {
        let amend = Command::AmendOrder {
            command: 2,
            id: "o-1".into(),
            price: Some(2_901.),
            amount: None,
        };
        let run = long_ladder(key, 100, vec![(20, amend)], between);
        run.follows_at_once(20, "/private/replace");
        run.succeeded(2);
        assert_eq!(run.count("/private/order"), 100);
        run.succeeded(LADDER);
    }
}

#[test]
fn a_placement_queued_past_its_deadline_is_never_sent() {
    let second = Command::PlaceOrders {
        command: 2,
        orders: vec![
            opts(serde_json::json!({
                "symbol":"ETHUSDC","type":"limit","side":"buy","amount":0.5,"price":2800,
            }));
            2
        ],
    };
    let run = long_ladder("a4", 100, vec![(1, second)], false);
    assert!(run.result(LADDER).is_ok());
    assert_eq!(run.count("/private/order"), 100);
    let refused = run.result(2).as_ref().unwrap_err();
    assert_eq!(refused.outcome, Some(safe_cex_engine::Outcome::NotSent));
    assert_eq!(refused.message, "This wasn’t sent because time ran out.");
}

/// Every field of Derive's documented `Order`, as `private/get_trigger_orders` returns it. None
/// says reduce-only.
fn trigger_row(label: &str) -> String {
    serde_json::json!({
        "order_id":"s-9","subaccount_id":9,"instrument_name":"ETH-PERP","direction":"sell",
        "order_type":"market","order_status":"untriggered","time_in_force":"gtc","amount":"0.5",
        "filled_amount":"0","average_price":"0","limit_price":"2744.01","signed_limit_price":null,
        "max_fee":"1.84","order_fee":"0","extra_fee":"0","label":label,"mmp":false,
        "is_transfer":false,"quote_id":null,"replaced_order_id":null,"cancel_reason":"",
        "nonce":"1796221963877000000","signer":SESSION_KEY,"signature":"0x",
        "signature_expiry_sec":1_801_405_963u64,"creation_timestamp":1_796_221_963_877u64,
        "last_update_timestamp":1_796_221_963_877u64,"trigger_type":"stoploss",
        "trigger_price_type":"mark","trigger_price":"2800","trigger_reject_message":null,
        "algo_type":null,"algo_duration_sec":null,"algo_num_slices":null,
        "algo_slices_completed":null
    })
    .to_string()
}
fn stop(extra: serde_json::Value) -> PlaceOrderOpts {
    let mut stop = serde_json::json!({
        "symbol":"ETHUSDC","type":"stop_market","side":"sell","amount":0.5,"triggerPrice":2800
    });
    stop.as_object_mut()
        .unwrap()
        .extend(extra.as_object().unwrap().clone());
    opts(stop)
}
/// The label `extra` is sent with, and the row as the next process reads it back, holding a long.
fn sent_then_read(extra: serde_json::Value) -> (serde_json::Value, bool, Option<String>) {
    let mut h = Harness::new();
    h.command(Command::PlaceOrders {
        command: 70,
        orders: vec![stop(extra)],
    });
    let request = h.take("/private/order");
    let body: serde_json::Value = serde_json::from_str(request.body.as_deref().unwrap()).unwrap();
    let row = trigger_row(body["label"].as_str().unwrap_or_default());
    h.answer(
        &request,
        200,
        &format!(r#"{{"result":{{"order":{row},"trades":[]}}}}"#),
    );
    let placed = h.e.store().order("s-9").unwrap().clone();
    let read = read_afresh(&row);
    assert_eq!(
        (placed.reduce_only, &placed.client_order_id),
        (read.0, &read.1)
    );
    (body["label"].clone(), read.0, read.1)
}
fn read_afresh(row: &str) -> (bool, Option<String>) {
    let mut h = Harness::priced();
    h.reply(
        "/private/get_trigger_orders",
        &format!(r#"{{"result":{{"subaccount_id":9,"orders":[{row}]}}}}"#),
    );
    h.reply(
        "/private/get_subaccount",
        r#"{"result":{"subaccount_id":9,"subaccount_value":"10000","initial_margin":"8000","positions":[{"instrument_name":"ETH-PERP","instrument_type":"perp","amount":"0.5","average_price":"3000","mark_value":"1500","unrealized_pnl":"0","liquidation_price":"0","leverage":"5"}],"open_orders":[]}}"#,
    );
    assert_eq!(h.e.store().positions().len(), 1);
    let order = h.e.store().order("s-9").unwrap();
    (order.reduce_only, order.client_order_id.clone())
}

/// TEAL-1145: read as an entry, a long's own stop would block new orders and hide its cover.
#[test]
fn a_reduce_only_trigger_reads_back_as_closing_in_any_session() {
    use serde_json::json;
    assert_eq!(
        sent_then_read(json!({"reduceOnly":true})),
        (json!("tsro:"), true, None)
    );
    assert_eq!(
        sent_then_read(json!({"close":true,"clientOrderId":"caller-9"})),
        (json!("tsro:caller-9"), true, Some("caller-9".into()))
    );
    // 59 bytes still fit beside the mark.
    let fits = "x".repeat(59);
    assert_eq!(
        sent_then_read(json!({"reduceOnly":true,"clientOrderId":fits})),
        (json!(format!("tsro:{fits}")), true, Some(fits.clone()))
    );
}

/// Such an order can open a position: called closing, it would drop out of open-order risk.
#[test]
fn a_limit_order_with_the_marks_prefix_is_not_closing_and_keeps_its_id() {
    let mut row: serde_json::Value = serde_json::from_str(&trigger_row("tsro:x")).unwrap();
    for (key, value) in [
        ("order_type", "limit".into()),
        ("order_status", "open".into()),
        ("trigger_type", serde_json::Value::Null),
        ("trigger_price_type", serde_json::Value::Null),
        ("trigger_price", serde_json::Value::Null),
    ] {
        row[key] = value;
    }
    let mut h = Harness::priced();
    h.reply(
        "/private/get_trigger_orders",
        r#"{"result":{"subaccount_id":9,"orders":[]}}"#,
    );
    h.reply(
        "/private/get_subaccount",
        &format!(
            r#"{{"result":{{"subaccount_id":9,"subaccount_value":"10000","initial_margin":"8000","positions":[],"open_orders":[{row}]}}}}"#
        ),
    );
    let order = h.e.store().order("s-9").unwrap();
    assert_eq!(
        (
            order.kind,
            order.reduce_only,
            order.client_order_id.as_deref()
        ),
        (
            safe_cex_engine::model::OrderType::Limit,
            false,
            Some("tsro:x")
        )
    );
    h.command(Command::AmendOrder {
        command: 72,
        id: "s-9".into(),
        price: Some(2750.),
        amount: None,
    });
    let body = h.take("/private/replace").body.unwrap();
    let body: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(body["label"], "tsro:x");
}

/// Nothing on such a row proves it closes, even opposite a position of its own size: Derive keeps
/// it when that position closes, and it then opens one.
#[test]
fn a_trigger_not_sent_reduce_only_is_not_called_closing() {
    use serde_json::json;
    assert_eq!(sent_then_read(json!({})), (json!(null), false, None));
    assert_eq!(read_afresh(&trigger_row("")), (false, None));
    assert_eq!(
        read_afresh(&trigger_row("other-tool")),
        (false, Some("other-tool".into()))
    );
}

#[test]
fn an_id_that_forges_the_mark_or_leaves_it_no_room_is_not_sent() {
    use serde_json::json;
    for (extra, reason) in [
        (json!({"clientOrderId":"tsro:mine"}), "tsro:"),
        (
            json!({"reduceOnly":true,"clientOrderId":"x".repeat(60)}),
            "at most 59 bytes",
        ),
        (
            json!({"close":true,"clientOrderId":"x".repeat(64)}),
            "at most 59 bytes",
        ),
    ] {
        let mut h = Harness::new();
        h.command(Command::PlaceOrders {
            command: 71,
            orders: vec![stop(extra)],
        });
        let error = h.failed(71).unwrap();
        assert_eq!(error.outcome, Some(Outcome::NotSent));
        assert!(error.message.contains(reason), "{}", error.message);
        assert!(!h.requests.iter().any(|r| r.url.ends_with("/private/order")));
    }
    // The limit is the mark's: a stop that may open keeps all 64 bytes.
    let full = "x".repeat(64);
    assert_eq!(
        sent_then_read(json!({"clientOrderId":full})),
        (json!(full), false, Some(full.clone()))
    );
}

/// An order the exchange has and our list lacks (TEAL-1215).
#[test]
fn a_cancel_all_asks_the_exchange_what_is_open() {
    use safe_cex_engine::test_support::cancel_all_with_an_empty_list;
    let mut h = Harness::new();
    cancel_all_with_an_empty_list(&mut h.e, NOW, "ETHUSDC", |r| {
        let sweep = r.url.ends_with("/private/cancel_by_instrument");
        sweep.then(|| r#"{"result":0}"#.to_owned())
    })
    .asks_the_exchange("get_trigger_orders");
}

/// What the extra look costs when the exchange's list shows nothing either (TEAL-1215).
#[test]
fn a_cancel_all_is_done_once_the_exchange_lists_nothing() {
    use safe_cex_engine::test_support::cancel_all_with_an_empty_list;
    let mut h = Harness::new();
    cancel_all_with_an_empty_list(&mut h.e, NOW, "ETHUSDC", |r| {
        let body = if r.url.ends_with("/private/cancel_by_instrument") {
            r#"{"result":0}"#
        } else if r.url.ends_with("/private/get_trigger_orders") {
            r#"{"result":{"subaccount_id":9,"orders":[]}}"#
        } else if r.url.ends_with("/private/get_subaccount") {
            r#"{"result":{"subaccount_id":9,"subaccount_value":"10000","initial_margin":"8000","positions":[],"open_orders":[]}}"#
        } else {
            return None;
        };
        Some(body.to_owned())
    })
    .is_done_within(20.);
}

/// An order the exchange accepted and no list shows yet: a list without it doesn't make it done (TEAL-1215).
#[test]
fn a_cancel_all_never_calls_an_unlisted_order_done() {
    use safe_cex_engine::test_support::cancel_all_beside_an_unlisted_order;
    let mut h = Harness::new();
    cancel_all_beside_an_unlisted_order(&mut h.e, NOW, Vec::new(), "ETHUSDC", "9001000001", |r| {
        let body = if r.url.ends_with("/private/cancel_by_instrument") {
            r#"{"result":0}"#
        } else if r.url.ends_with("/private/get_trigger_orders") {
            r#"{"result":{"subaccount_id":9,"orders":[]}}"#
        } else if r.url.ends_with("/private/get_subaccount") {
            r#"{"result":{"subaccount_id":9,"subaccount_value":"10000","initial_margin":"8000","positions":[],"open_orders":[]}}"#
        } else {
            return None;
        };
        Some(body.to_owned())
    })
    .cancels_by_id_first("9001000001");
}
