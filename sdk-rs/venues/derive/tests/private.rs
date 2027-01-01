use safe_cex_engine::model::{OrderSide, OrderStatus, OrderType, PositionSide};
use safe_cex_engine::signing::{Identities, Provider};
use safe_cex_engine::{Action, Engine, Event, HttpRequest, Notice, Response, SocketId, TimerId};
use safe_cex_venue_derive::sign::login_digest;
use safe_cex_venue_derive::{Derive, Options};

const NOW: f64 = 1_796_221_963_877.;
const WALLET: &str = "0x1111111111111111111111111111111111111111";
// The public disposable signing-vector key; it controls no account.
const SESSION_KEY: &str = "0xe239cdc5fbe977a8a141b72194d3cf8c41bc5bc6";
const MARKET: &str = r#"{"instrument_type":"perp","instrument_name":"ETH-PERP","is_active":true,"tick_size":"0.01","minimum_amount":"0.1","maximum_amount":"10000","amount_step":"0.001","maker_fee_rate":"0.0001","taker_fee_rate":"0.0003","base_fee":"0.01","base_currency":"ETH","quote_currency":"USDC","perp_details":{"srm_perp_margin_requirements":{"im_perp_req":"0.066","max_leverage":"15.15"}},"base_asset_address":"0xAf65752C4643E25C02F693f9D4FE19cF23a095E3","base_asset_sub_id":"0"}"#;
const ORDER: &str = r#"{"order_id":"o-1","subaccount_id":9,"instrument_name":"ETH-PERP","direction":"buy","order_type":"limit","order_status":"open","time_in_force":"gtc","amount":"1.5","filled_amount":"0.5","limit_price":"1600","average_price":"1600","label":"caller-1","trigger_price":null,"trigger_type":null,"last_update_timestamp":1796221963000,"creation_timestamp":1796221962000,"max_fee":"1","nonce":"1","signer":"0x","signature":"0x","signature_expiry_sec":1,"mmp":false,"is_transfer":false,"order_fee":"0","extra_fee":"0","quote_id":null,"replaced_order_id":null,"signed_limit_price":null}"#;

fn signer() -> (Provider, Identities) {
    let policy = serde_json::from_str(r#"{"primary":{"source":"scalarOnly","signingAlgorithm":"secp256k1Digest","secretEncoding":"hex","trimSigning":false}}"#).unwrap();
    let (provider, identities, _) = safe_cex_crypto::signer::LocalSigner::from_json_with_facts(
        serde_json::json!({"primary":{"secret":format!("0x{}", "ab".repeat(32))}}).to_string(),
        policy,
        false,
    )
    .unwrap();
    (std::sync::Arc::new(provider), identities)
}

struct Harness {
    now: f64,
    e: Engine<Derive>,
    actions: Vec<Action>,
    requests: Vec<HttpRequest>,
}

impl Harness {
    fn new(subaccount_id: Option<u64>) -> Self {
        Self::with(subaccount_id, None)
    }
    /// With a claimed session key address, which startup checks against the verified key.
    fn with(subaccount_id: Option<u64>, session_key: Option<&str>) -> Self {
        Self::build(subaccount_id, session_key, session_key.is_some(), false)
    }
    /// `verify` runs address setup before start; without it the signing address stays unverified.
    fn build(
        subaccount_id: Option<u64>,
        session_key: Option<&str>,
        verify: bool,
        enable_option_markets: bool,
    ) -> Self {
        let (provider, identities) = signer();
        let mut e = safe_cex_engine::test_support::seeded_engine(Derive::new(Options {
            wallet: Some(WALLET.into()),
            credentials: identities.primary.clone(),
            subaccount_id,
            enable_option_markets,
            session_key: session_key.map(Into::into),
            ..Default::default()
        }));
        e.set_signer(Some(provider)).unwrap();
        e.set_identities(identities).unwrap();
        if verify {
            e.initialize_address_nonce(NOW - 1.).unwrap();
        }
        e.start(NOW);
        let mut h = Self {
            e,
            now: NOW,
            actions: vec![],
            requests: vec![],
        };
        h.collect();
        h
    }
    fn collect(&mut self) {
        for a in safe_cex_engine::test_support::prepared_actions(&mut self.e, self.now) {
            match a {
                Action::Http(r) => self.requests.push(r),
                a => self.actions.push(a),
            }
        }
    }
    fn reply(&mut self, needle: &str, body: &str) -> HttpRequest {
        let i = self
            .requests
            .iter()
            .position(|r| r.url.ends_with(needle))
            .unwrap_or_else(|| panic!("no request {needle}"));
        let request = self.requests.remove(i);
        self.e.handle(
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
        self.collect();
        request
    }
    /// Answers with a rate-limit refusal and returns the timer that ends the wait.
    fn limit(&mut self, needle: &str, response: Response<'_>, wait: f64) -> TimerId {
        let i = self
            .requests
            .iter()
            .position(|r| r.url.ends_with(needle))
            .unwrap_or_else(|| panic!("no request {needle}"));
        let request = self.requests.remove(i);
        self.actions.clear();
        self.e.handle(
            NOW,
            Event::HttpResponse {
                request: request.id,
                response,
            },
        );
        self.collect();
        self.actions
            .iter()
            .find_map(|a| match a {
                Action::SetTimer { timer, at_ms } if *at_ms == NOW + wait => Some(*timer),
                _ => None,
            })
            .unwrap_or_else(|| panic!("no timer in {wait} ms"))
    }
    fn seed_public(&mut self) {
        let body = format!(
            r#"{{"result":{{"instruments":[{MARKET}],"pagination":{{"count":1,"num_pages":1}}}}}}"#
        );
        self.reply("/public/get_all_instruments", &body);
        self.reply(
            "/public/get_tickers",
            r#"{"result":{"tickers":{"ETH-PERP":{"t":1796221963877,"b":"1669.57","a":"1669.58","M":"1669","I":"1668","f":"0.0000125","minp":"1600","maxp":"1740","stats":{"p":"-0.018"}}}}}"#,
        );
    }
    fn sockets(&self) -> Vec<(SocketId, String)> {
        self.actions
            .iter()
            .filter_map(|a| match a {
                Action::WsConnect { socket, url, .. } => Some((*socket, url.clone())),
                _ => None,
            })
            .collect()
    }
    fn sent(&self, socket: SocketId) -> Vec<&str> {
        self.actions
            .iter()
            .filter_map(|a| match a {
                Action::WsSend { socket: s, text } if *s == socket => Some(text.as_str()),
                _ => None,
            })
            .collect()
    }
    fn ws(&mut self, socket: SocketId, text: &str) {
        self.e.handle(NOW, Event::WsMessage { socket, text });
        self.collect();
    }
    fn open(&mut self, socket: SocketId) {
        self.e.handle(NOW, Event::WsOpened { socket });
        self.collect();
    }
}

fn header<'a>(request: &'a HttpRequest, name: &str) -> &'a str {
    request
        .headers
        .iter()
        .find(|(n, _)| *n == name)
        .map(|(_, v)| v.as_str())
        .unwrap_or_else(|| panic!("missing header {name}"))
}

fn assert_login_headers(request: &HttpRequest) {
    assert_eq!(header(request, "X-DeriveWallet"), WALLET);
    let stamp: u64 = header(request, "X-DeriveTimestamp").parse().unwrap();
    let signature = header(request, "X-DeriveSignature");
    let raw = signature.strip_prefix("0x").unwrap();
    let bytes: Vec<u8> = (0..raw.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&raw[i..i + 2], 16).unwrap())
        .collect();
    assert_eq!(bytes.len(), 65);
    assert!(matches!(bytes[64], 27 | 28));
    assert!(safe_cex_crypto::ethereum::signed_by(
        &login_digest(stamp),
        &bytes,
        &safe_cex_crypto::ethereum::get_address(SESSION_KEY).unwrap()
    ));
}

fn snapshot(orders: &str, positions: &str) -> String {
    format!(
        r#"{{"result":{{"subaccount_id":9,"subaccount_value":"10250.5","initial_margin":"8000","maintenance_margin":"9000","collaterals":[],"positions":[{positions}],"open_orders":[{orders}],"label":"","currency":"USDC","margin_type":"SM","is_under_liquidation":false}}}}"#
    )
}

const POSITION: &str = r#"{"instrument_name":"ETH-PERP","instrument_type":"perp","amount":"-2","average_price":"1700","mark_price":"1669","mark_value":"-3338","unrealized_pnl":"62","liquidation_price":"2400","leverage":"3.1","initial_margin":"-500"}"#;

#[test]
fn single_subaccount_snapshot_and_signed_reads() {
    let mut h = Harness::new(None);
    h.seed_public();
    let request = h.reply(
        "/private/get_subaccounts",
        r#"{"result":{"subaccount_ids":[9],"wallet":"0x1111111111111111111111111111111111111111"}}"#,
    );
    assert_eq!(
        request.body.as_deref(),
        Some(r#"{"wallet":"0x1111111111111111111111111111111111111111"}"#)
    );
    assert_login_headers(&request);
    let trigger = h.reply(
        "/private/get_trigger_orders",
        r#"{"result":{"subaccount_id":9,"orders":[]}}"#,
    );
    assert_eq!(trigger.body.as_deref(), Some(r#"{"subaccount_id":9}"#));
    let request = h.reply("/private/get_subaccount", &snapshot(ORDER, POSITION));
    assert_eq!(request.body.as_deref(), Some(r#"{"subaccount_id":9}"#));
    assert_login_headers(&request);
    let store = h.e.store();
    assert!(store.loaded().balance && store.loaded().orders && store.loaded().positions);
    let balance = store.balance();
    assert_eq!(
        (balance.total, balance.free, balance.upnl),
        (10250.5, 8000., 62.)
    );
    let position = &store.positions()[0];
    assert_eq!(position.symbol, "ETHUSDC");
    assert_eq!(position.side, PositionSide::Short);
    assert_eq!(
        (position.contracts, position.notional, position.entry_price),
        (2., 3338., 1700.)
    );
    assert_eq!(
        (position.leverage, position.liquidation_price),
        (3.1, 2400.)
    );
    let setting = store
        .setting("ETHUSDC")
        .expect("position leverage is the market setting");
    assert_eq!(
        (setting.leverage, setting.margin_type),
        (3.1, Some(safe_cex_engine::model::MarginType::Cross))
    );
    let order = &store.orders()[0];
    assert_eq!(
        (order.id.as_str(), order.side, order.kind),
        ("o-1", OrderSide::Buy, OrderType::Limit)
    );
    assert_eq!(
        (order.amount, order.filled, order.remaining),
        (1.5, 0.5, 1.)
    );
    assert_eq!(order.client_order_id.as_deref(), Some("caller-1"));
}

const SEVERAL: &str = r#"{"result":{"subaccount_ids":[8,9,10],"wallet":"0x1111111111111111111111111111111111111111"}}"#;

fn portfolios(rows: &[(u64, u64, bool)]) -> String {
    let rows: Vec<String> = rows
        .iter()
        .map(|(id, universe, failed)| {
            format!(
                r#"{{"subaccount_id":{id},"risk_universe_id":{universe},"failed_to_fetch":{failed},"positions":[],"open_orders":[]}}"#
            )
        })
        .collect();
    format!(r#"{{"result":[{}]}}"#, rows.join(","))
}

fn startup_failure(h: &Harness) -> Option<&str> {
    h.actions.iter().find_map(|a| match a {
        Action::Notice(Notice::StartupFailed { error, .. }) => Some(error.message.as_str()),
        _ => None,
    })
}

#[test]
fn the_fallback_subaccount_every_wallet_has_is_never_a_choice() {
    let mut h = Harness::new(None);
    h.seed_public();
    h.reply(
        "/private/get_subaccounts",
        r#"{"result":{"subaccount_ids":[8,9],"wallet":"0x1111111111111111111111111111111111111111"}}"#,
    );
    let request = h.reply(
        "/private/get_all_portfolios",
        &portfolios(&[(8, 0, false), (9, 1, false)]),
    );
    assert_eq!(
        request.body.as_deref(),
        Some(r#"{"wallet":"0x1111111111111111111111111111111111111111"}"#)
    );
    assert_login_headers(&request);
    assert_eq!(startup_failure(&h), None);
    let read = h.reply(
        "/private/get_trigger_orders",
        r#"{"result":{"subaccount_id":9,"orders":[]}}"#,
    );
    assert_eq!(read.body.as_deref(), Some(r#"{"subaccount_id":9}"#));
}

#[test]
fn several_tradable_subaccounts_refuse_startup_and_name_the_choices() {
    // A placeholder row's universe is not the subaccount's, and a refused read names none:
    // neither may drop a subaccount from the choice.
    let refused = r#"{"error":{"code":14031,"message":"Unauthorized Key Scope","data":null}}"#;
    for (reply, choices) in [
        (
            portfolios(&[(8, 0, false), (9, 1, false), (10, 4, false)]),
            "9, 10",
        ),
        (
            portfolios(&[(8, 0, false), (9, 1, false), (10, 0, true)]),
            "9, 10",
        ),
        (refused.to_owned(), "8, 9, 10"),
    ] {
        let mut h = Harness::new(None);
        h.seed_public();
        h.reply("/private/get_subaccounts", SEVERAL);
        h.reply("/private/get_all_portfolios", &reply);
        assert_eq!(
            startup_failure(&h),
            Some(
                format!(
                    "Derive wallet has several subaccounts ({choices}); enter one in the account's Subaccount field"
                )
                .as_str()
            )
        );
        assert!(
            h.requests
                .iter()
                .all(|r| !r.url.ends_with("/private/get_trigger_orders"))
        );
    }
}

#[test]
fn a_refused_account_read_says_why() {
    // A blocked account ends startup; anything else is reported and read again.
    for (code, message, ends) in [
        (14026, "Session key not found", true),
        (16000, "You are in a restricted region", true),
        (-32602, "Invalid params", true),
        (-32603, "Internal error", false),
        (9002, "Backend temporarily unavailable, retry", false),
    ] {
        let mut h = Harness::new(None);
        h.seed_public();
        h.reply(
            "/private/get_subaccounts",
            &format!(r#"{{"error":{{"code":{code},"message":"{message}","data":null}}}}"#),
        );
        let expected = format!("Derive subaccount read refused: {message}");
        assert_eq!(startup_failure(&h), ends.then_some(expected.as_str()));
        assert!(
            h.actions
                .iter()
                .any(|a| matches!(a, Action::Notice(Notice::Event(e)) if e.message == expected)),
            "{code}"
        );
    }
}

#[test]
fn a_market_list_refused_for_good_ends_the_account_check_with_the_reason() {
    for (code, message, ends) in [
        (16000, "You are in a restricted region", true),
        (9002, "Backend temporarily unavailable, retry", false),
    ] {
        let mut h = Harness::new(None);
        h.reply(
            "/public/get_all_instruments",
            &format!(r#"{{"error":{{"code":{code},"message":"{message}","data":null}}}}"#),
        );
        let expected = format!("Derive read refused: {message}");
        assert_eq!(startup_failure(&h), ends.then_some(expected.as_str()));
        assert!(
            h.actions
                .iter()
                .any(|a| matches!(a, Action::Notice(Notice::Event(e)) if e.message == expected)),
            "{code}"
        );
        let retries = h
            .actions
            .iter()
            .any(|a| matches!(a, Action::Notice(Notice::Event(e)) if e.message == "Startup read failed; retry scheduled"));
        assert_eq!(retries, !ends, "{code}");
    }
}

#[test]
fn a_session_key_address_must_name_the_signing_key() {
    // The public disposable signing-vector key's address, the same without `0x`, then
    // another address; an unverified signing address proves no mismatch.
    for (claimed, verify, starts) in [
        ("0xe239cdc5fbe977a8a141B72194D3CF8c41bC5BC6", true, true),
        ("e239cdc5fbe977a8a141b72194d3cf8c41bc5bc6", true, true),
        ("0x2222222222222222222222222222222222222222", true, false),
        ("0x2222222222222222222222222222222222222222", false, true),
    ] {
        let mut h = Harness::build(Some(9), Some(claimed), verify, false);
        h.seed_public();
        let failed = h
            .actions
            .iter()
            .any(|a| matches!(a, Action::Notice(Notice::StartupFailed { .. })));
        assert_eq!(!failed, starts, "{claimed} verified: {verify}");
        assert_eq!(
            h.requests
                .iter()
                .any(|r| r.url.ends_with("/private/get_trigger_orders")),
            starts,
            "{claimed} verified: {verify}"
        );
    }
}

#[test]
fn login_frame_then_stream_orders_and_fills() {
    let mut h = Harness::new(Some(9));
    h.seed_public();
    assert!(
        h.requests
            .iter()
            .all(|r| !r.url.ends_with("/private/get_subaccounts"))
    );
    h.reply(
        "/private/get_trigger_orders",
        r#"{"result":{"subaccount_id":9,"orders":[]}}"#,
    );
    h.reply("/private/get_subaccount", &snapshot("", ""));
    let sockets: Vec<_> = h.sockets().into_iter().map(|(s, _)| s).collect();
    assert_eq!(sockets.len(), 2, "public and private sockets");
    let private = sockets[1];
    h.open(private);
    let login: serde_json::Value = serde_json::from_str(h.sent(private)[0]).unwrap();
    assert_eq!(login["id"], "login");
    assert_eq!(login["method"], "public/login");
    assert_eq!(login["params"]["wallet"], WALLET);
    h.ws(private, r#"{"id":"login","result":[9]}"#);
    assert!(h.sent(private).contains(
        &r#"{"id":1,"method":"subscribe","params":{"channels":["9.balances","9.orders","9.trades"]}}"#
    ));
    h.ws(
        private,
        &format!(
            r#"{{"method":"subscription","params":{{"channel":"9.orders","data":[{ORDER}]}}}}"#
        ),
    );
    assert_eq!(h.e.store().orders()[0].status, OrderStatus::Open);
    let filled = ORDER.replace(r#""order_status":"open""#, r#""order_status":"filled""#);
    h.ws(
        private,
        &format!(
            r#"{{"method":"subscription","params":{{"channel":"9.orders","data":[{filled}]}}}}"#
        ),
    );
    assert!(h.e.store().orders().is_empty());
    let trade = r#"{"trade_id":"t-1","order_id":"o-1","subaccount_id":9,"instrument_name":"ETH-PERP","direction":"buy","trade_price":"1600","trade_amount":"1.5","trade_fee":"0.73","realized_pnl":"0","liquidity_role":"maker","timestamp":1796221964000,"mark_price":"1600","index_price":"1600","is_transfer":false,"tx_hash":null,"expected_rebate":"0","extra_fee":"0","op_uuid":"x","quote_id":null,"rfq_id":null,"block_trade_id":null}"#;
    let frame = format!(
        r#"{{"method":"subscription","params":{{"channel":"9.trades","data":[{trade}]}}}}"#
    );
    h.ws(private, &frame);
    h.ws(private, &frame);
    let fills = safe_cex_engine::wire::fills(h.e.take_frame(NOW).unwrap()).unwrap_or_default();
    assert_eq!(fills.len(), 1, "a replayed trade is one fill");
    assert_eq!((fills[0].order_id.as_str(), fills[0].amount), ("o-1", 1.5));
    assert!(
        h.requests
            .iter()
            .any(|r| r.url.ends_with("/private/get_trigger_orders"))
    );
}

#[test]
fn option_catalogue_uses_the_selected_subaccounts_risk_universe() {
    use serde_json::{Value, json};
    let mut h = Harness::build(Some(9), None, false, true);
    h.seed_public();
    assert!(
        !h.requests
            .iter()
            .any(|request| request.url.ends_with("/public/get_all_instruments"))
    );
    let mut account: Value = serde_json::from_str(&snapshot("", "")).unwrap();
    account["result"]["risk_universe_id"] = json!(3);
    h.reply("/private/get_trigger_orders", NO_STOPS);
    h.reply("/private/get_subaccount", &account.to_string());

    let tape: Value = serde_json::from_str(include_str!("fixtures/mainnet-options.json")).unwrap();
    let response = json!({
        "result": {
            "instruments": tape["instruments"],
            "pagination": { "count": 5, "num_pages": 1 },
        },
    });
    let request = h.reply("/public/get_all_instruments", &response.to_string());
    assert_eq!(
        serde_json::from_str::<Value>(request.body.as_deref().unwrap()).unwrap()["risk_universe_id"],
        3
    );
    assert!(
        !request
            .headers
            .iter()
            .any(|(name, _)| name.starts_with("X-Derive"))
    );
    assert_eq!(
        h.e.store()
            .markets()
            .iter()
            .map(|market| market.id.as_str())
            .collect::<Vec<_>>(),
        ["ETH-PERP", "ZEC-20261218-700-C"]
    );

    // A resting option order is never listed, and never keeps the account re-reading.
    let snapshots = |h: &Harness| {
        h.requests
            .iter()
            .filter(|request| request.url.contains("/private/get_"))
            .count()
    };
    h.e.handle(
        NOW,
        Event::Command(safe_cex_engine::Command::Venue {
            command: 903,
            action: safe_cex_engine::VenueAction::RefreshOrdersWithToken {
                symbols: Some(vec!["ETHUSDC".into()]),
                token: "01234567-89ab-4def-8123-456789abcdef-000000000003".into(),
            },
        }),
    );
    h.collect();
    h.reply("/private/get_trigger_orders", NO_STOPS);
    let resting = ORDER
        .replace("ETH-PERP", "ZEC-20261218-700-C")
        .replace("o-1", "opt-1");
    h.reply("/private/get_subaccount", &snapshot(&resting, ""));
    assert!(h.e.store().order("opt-1").is_none());
    assert!(covered(&mut h));
    assert_eq!(snapshots(&h), 0, "nothing is read again");
}

const STOP: &str = r#"{"result":{"subaccount_id":9,"orders":[{"order_id":"t-1","instrument_name":"ETH-PERP","direction":"sell","order_type":"market","order_status":"untriggered","time_in_force":"gtc","amount":"1","filled_amount":"0","limit_price":"1500","trigger_price":"1550","trigger_type":"stoploss","last_update_timestamp":1796221963000}]}}"#;
const NO_STOPS: &str = r#"{"result":{"subaccount_id":9,"orders":[]}}"#;

fn covered(h: &mut Harness) -> bool {
    use safe_cex_engine::wire::{section, sections};
    sections(h.e.snapshot_frame(NOW)).any(|(kind, _)| kind == section::ORDERS_READ_TOKEN)
}
/// A loaded account with a causal ask out; only a pair released after it can answer.
fn asked() -> Harness {
    let mut h = Harness::new(Some(9));
    h.seed_public();
    h.reply("/private/get_trigger_orders", NO_STOPS);
    h.reply("/private/get_subaccount", &snapshot("", ""));
    assert!(!covered(&mut h));
    h.e.handle(
        NOW,
        Event::Command(safe_cex_engine::Command::Venue {
            command: 900,
            action: safe_cex_engine::VenueAction::RefreshOrdersWithToken {
                symbols: Some(vec!["ETHUSDC".into()]),
                token: "01234567-89ab-4def-8123-456789abcdef-000000000001".into(),
            },
        }),
    );
    h.collect();
    h
}
#[test]
fn book_and_trigger_orders_together_answer_a_causal_ask() {
    let mut h = asked();
    h.reply("/private/get_trigger_orders", STOP);
    assert!(!covered(&mut h), "the book orders are still out");
    h.reply("/private/get_subaccount", &snapshot(ORDER, ""));
    assert!(h.e.store().order("o-1").is_some());
    assert_eq!(h.e.store().order("t-1").unwrap().kind, OrderType::StopLoss);
    assert!(covered(&mut h));
}
/// `STOP`'s row as a stop-limit, with the given status.
fn stop_limit(status: &str) -> String {
    let start = STOP.find("[{").unwrap() + 1;
    STOP[start..STOP.len() - "]}}".len()]
        .replace(r#""order_type":"market""#, r#""order_type":"limit""#)
        .replace("untriggered", status)
}
/// No frame reports the fire, as in a stream gap. A trigger only ever moves to the book, so
/// reading the trigger list first finds it in at least one of the two.
#[test]
fn a_stop_limit_that_fires_between_the_two_reads_is_never_missed() {
    let mut h = asked();
    let trigger_list = STOP.replace(r#""order_type":"market""#, r#""order_type":"limit""#);
    h.reply("/private/get_trigger_orders", &trigger_list);
    let fired = stop_limit("open").replace(
        r#""last_update_timestamp":1796221963000"#,
        r#""last_update_timestamp":1796221963500"#,
    );
    h.reply("/private/get_subaccount", &snapshot(&fired, ""));
    assert!(covered(&mut h));
    let rows: Vec<_> =
        h.e.store()
            .orders()
            .iter()
            .filter(|o| o.id == "t-1")
            .collect();
    assert_eq!(rows.len(), 1, "listed twice, kept once");
    assert_eq!(rows[0].last_update, 1_796_221_963_500., "the book row wins");

    // It fired before the trigger list went out: only the book has it.
    let mut h = asked();
    h.reply("/private/get_trigger_orders", NO_STOPS);
    h.reply(
        "/private/get_subaccount",
        &snapshot(&stop_limit("open"), ""),
    );
    assert!(covered(&mut h));
    assert!(h.e.store().order("t-1").is_some());
}
/// A held stop in neither list has ended: with the trigger list read first, it had nowhere else
/// to go. The cover says so, or a fired and filled stop would block the market for good.
#[test]
fn a_held_stop_in_neither_list_has_ended_and_the_market_is_covered() {
    let mut h = asked();
    h.reply("/private/get_trigger_orders", STOP);
    h.reply("/private/get_subaccount", &snapshot("", ""));
    assert!(h.e.store().order("t-1").is_some());
    h.e.handle(
        NOW,
        Event::Command(safe_cex_engine::Command::Venue {
            command: 902,
            action: safe_cex_engine::VenueAction::RefreshOrdersWithToken {
                symbols: Some(vec!["ETHUSDC".into()]),
                token: "01234567-89ab-4def-8123-456789abcdef-000000000002".into(),
            },
        }),
    );
    h.collect();
    h.reply("/private/get_trigger_orders", NO_STOPS);
    h.reply("/private/get_subaccount", &snapshot("", ""));
    assert!(h.e.store().order("t-1").is_none());
    assert!(covered(&mut h));
}
/// Neither the rest of the pair nor a read asked for meanwhile goes out during the wait.
#[test]
fn a_rate_limited_read_waits_out_its_retry_delay_before_the_next_pair() {
    // The documented reply; its HTTP status is not documented.
    let named = r#"{"jsonrpc":"2.0","id":42,"error":{"code":-32000,"message":"Rate limit exceeded","data":"Retry after 3120 ms"}}"#;
    let unnamed = r#"{"error":{"code":-32000,"message":"Rate limit exceeded"}}"#;
    let first = "/private/get_trigger_orders";
    let second = "/private/get_subaccount";
    for (failed, status, headers, body, wait) in [
        (first, 200, "", named, 3_120.),
        (second, 429, "", named, 3_120.),
        (first, 200, "", unnamed, 10_000.),
        (second, 429, "Retry-After: 30", "", 30_000.),
        (first, 429, "", "", 10_000.),
    ] {
        let mut h = asked();
        if failed == second {
            h.reply(first, STOP);
        }
        let timer = h.limit(
            failed,
            Response {
                status,
                headers,
                body,
            },
            wait,
        );
        h.e.handle(
            NOW,
            Event::Command(safe_cex_engine::Command::Venue {
                command: 903,
                action: safe_cex_engine::VenueAction::RefreshOrders { symbols: None },
            }),
        );
        h.collect();
        let reads = |h: &Harness| {
            let reads = h.requests.iter().filter(|r| r.url.contains("/private/"));
            reads.count()
        };
        assert_eq!(reads(&h), 0, "{failed}");
        assert!(!covered(&mut h), "{failed}");

        h.e.handle(NOW, Event::TimerFired { timer });
        h.collect();
        assert_eq!(reads(&h), 1, "{failed}");
        h.reply("/private/get_trigger_orders", STOP);
        h.reply("/private/get_subaccount", &snapshot(ORDER, ""));
        assert!(covered(&mut h), "{failed}");
        assert_eq!(h.e.store().orders().len(), 2, "{failed}");
    }
}
/// The order of release is the whole guarantee, so it is pinned.
#[test]
fn the_book_is_read_only_after_the_trigger_list_answers() {
    let mut h = asked();
    let out = |h: &Harness, path: &str| h.requests.iter().any(|r| r.url.ends_with(path));
    assert!(out(&h, "/private/get_trigger_orders"));
    assert!(!out(&h, "/private/get_subaccount"));
    h.reply("/private/get_trigger_orders", NO_STOPS);
    assert!(out(&h, "/private/get_subaccount"));
}
#[test]
fn a_failed_or_partly_unreadable_list_never_covers() {
    let refused = r#"{"error":{"code":-32603,"message":"unavailable"}}"#;
    let odd = STOP.replace("untriggered", "unheard_of");
    for body in [refused, "{}", odd.as_str()] {
        let mut h = asked();
        h.reply("/private/get_trigger_orders", body);
        h.reply("/private/get_subaccount", &snapshot(ORDER, POSITION));
        assert!(!covered(&mut h), "{body}");
        assert_eq!(h.e.store().positions().len(), 1, "positions still land");
    }
    let mut h = asked();
    h.reply("/private/get_trigger_orders", STOP);
    h.reply("/private/get_subaccount", refused);
    assert!(!covered(&mut h));
}
/// Without the trigger list the book alone would drop every resting stop.
#[test]
fn a_failed_trigger_list_keeps_the_stored_orders() {
    let mut h = asked();
    h.reply("/private/get_trigger_orders", STOP);
    h.reply("/private/get_subaccount", &snapshot("", ""));
    assert!(h.e.store().order("t-1").is_some());
    h.e.handle(
        NOW,
        Event::Command(safe_cex_engine::Command::Venue {
            command: 901,
            action: safe_cex_engine::VenueAction::RefreshOrders { symbols: None },
        }),
    );
    h.collect();
    h.reply("/private/get_trigger_orders", "{}");
    h.reply("/private/get_subaccount", &snapshot(ORDER, ""));
    assert!(h.e.store().order("t-1").is_some());
    assert!(h.e.store().order("o-1").is_none());
}
#[test]
fn a_loaded_account_reads_its_positions_past_a_refused_trigger_request() {
    let mut h = asked();
    h.reply("/private/get_trigger_orders", NO_STOPS);
    h.reply("/private/get_subaccount", &snapshot("", ""));
    h.e.handle(
        NOW,
        Event::Command(safe_cex_engine::Command::Venue {
            command: 901,
            action: safe_cex_engine::VenueAction::RefreshOrders { symbols: None },
        }),
    );
    h.collect();
    h.reply(
        "/private/get_trigger_orders",
        r#"{"error":{"code":-32602,"message":"Invalid params","data":null}}"#,
    );
    assert_eq!(startup_failure(&h), None);
    h.reply("/private/get_subaccount", &snapshot("", POSITION));
    assert_eq!(h.e.store().positions().len(), 1);
}
#[test]
fn an_order_placed_after_the_pair_went_out_is_covered_only_by_the_next_pair() {
    let mut h = Harness::new(Some(9));
    h.seed_public();
    h.reply("/private/get_trigger_orders", NO_STOPS);
    h.reply("/private/get_subaccount", &snapshot("", ""));
    let socket = h
        .sockets()
        .into_iter()
        .map(|(socket, _)| socket)
        .collect::<Vec<_>>();
    socket.iter().for_each(|socket| h.open(*socket));
    h.e.handle(
        NOW,
        Event::Command(safe_cex_engine::Command::Venue {
            command: 900,
            action: safe_cex_engine::VenueAction::RefreshOrdersWithToken {
                symbols: Some(vec!["ETHUSDC".into()]),
                token: "01234567-89ab-4def-8123-456789abcdef-000000000001".into(),
            },
        }),
    );
    h.collect();
    h.reply("/private/get_trigger_orders", NO_STOPS);
    let update = format!(
        r#"{{"method":"subscription","params":{{"channel":"9.orders","data":[{ORDER}]}}}}"#
    );
    socket.iter().for_each(|socket| h.ws(*socket, &update));
    h.reply("/private/get_subaccount", &snapshot("", ""));
    assert!(h.e.store().order("o-1").is_some());
    assert!(!covered(&mut h));
    h.reply("/private/get_trigger_orders", NO_STOPS);
    h.reply("/private/get_subaccount", &snapshot(ORDER, ""));
    assert!(covered(&mut h));
}
/// The cover speaks only for carried markets; a row naming none might be on a carried one.
#[test]
fn an_uncarried_market_leaves_the_carried_ones_covered_and_an_unnamed_one_does_not() {
    for (name, proves) in [
        ("DOGE-PERP", true),
        ("ETH-20261225-2000-C", true),
        ("", false),
    ] {
        let mut h = asked();
        h.reply(
            "/private/get_trigger_orders",
            &STOP.replace("ETH-PERP", name),
        );
        h.reply("/private/get_subaccount", &snapshot(ORDER, ""));
        assert_eq!(covered(&mut h), proves, "{name}");
        assert!(h.e.store().order("o-1").is_some());
        assert!(h.e.store().order("t-1").is_none(), "never claimed");
    }
}

const REFUSED: &str = r#"{"error":{"code":-32603,"message":"unavailable"}}"#;
const LONG: &str = r#"{"instrument_name":"ETH-PERP","instrument_type":"perp","amount":"0.5","average_price":"1600","mark_price":"1669","mark_value":"834.5","unrealized_pnl":"34.5","liquidation_price":"0","leverage":"2","initial_margin":"-50"}"#;

/// The table's rows and whether a missing one proves flat, as the engine and as a host read it.
fn held(h: &mut Harness) -> (usize, bool) {
    use safe_cex_engine::wire::{section, sections};
    const COMPLETE: u32 = 1 << 5;
    let status = sections(h.e.snapshot_frame(NOW))
        .find(|(kind, _)| *kind == section::STATUS)
        .map(|(_, body)| u32::from_le_bytes(body[..4].try_into().unwrap()))
        .expect("status section");
    let store = h.e.store();
    assert_eq!(status & COMPLETE != 0, store.positions_complete());
    (store.positions().len(), store.positions_complete())
}
fn loaded(positions: &str) -> Harness {
    let mut h = Harness::new(Some(9));
    h.seed_public();
    assert!(!held(&mut h).1, "nothing read yet");
    h.reply("/private/get_trigger_orders", NO_STOPS);
    h.reply("/private/get_subaccount", &snapshot("", positions));
    h
}
/// Fires the 10 s refresh, which starts the next pair of reads.
fn refresh(h: &mut Harness) {
    let timer = h
        .actions
        .iter()
        .rev()
        .find_map(|a| match a {
            Action::SetTimer { timer, at_ms } if *at_ms == NOW + 10_000. => Some(*timer),
            _ => None,
        })
        .expect("refresh timer");
    h.e.handle(NOW, Event::TimerFired { timer });
    h.collect();
}
/// Opens the private socket (the newest one), logs in and returns it.
fn log_in(h: &mut Harness) -> SocketId {
    let socket = h.sockets().last().unwrap().0;
    h.open(socket);
    h.ws(socket, r#"{"id":"login","result":[9]}"#);
    socket
}
fn stream(h: &mut Harness, socket: SocketId, channel: &str, data: &str) {
    h.ws(
        socket,
        &format!(
            r#"{{"method":"subscription","params":{{"channel":"9.{channel}","data":{data}}}}}"#
        ),
    );
}
const BOUGHT: &str = r#"[{"trade_id":"t-9","order_id":"o-9","subaccount_id":9,"instrument_name":"ETH-PERP","direction":"buy","trade_price":"1600","trade_amount":"0.5","trade_fee":"0.1","realized_pnl":"0"}]"#;
const LIQUIDATED: &str = r#"[{"name":"ETH-PERP","new_balance":"0","previous_balance":"0.5","update_type":"liquidation"}]"#;

#[test]
fn a_complete_position_list_proves_a_missing_row_flat() {
    assert_eq!(held(&mut loaded("")), (0, true));
    assert_eq!(held(&mut loaded(LONG)), (1, true));
    let closed = LONG
        .replace(r#""amount":"0.5""#, r#""amount":"0""#)
        .replace("834.5", "0");
    assert_eq!(held(&mut loaded(&closed)), (0, true));
}
/// Exposure the table cannot show must not read as flat.
#[test]
fn a_list_with_a_row_the_table_cannot_show_is_not_complete() {
    for (odd, missing) in [
        (LONG.replace("ETH-PERP", "DOGE-PERP"), "DOGE-PERP"),
        (
            LONG.replace("ETH-PERP", "ETH-20261225-2000-C")
                .replace(r#""perp""#, r#""option""#),
            "ETH-20261225-2000-C",
        ),
        (LONG.replace(r#""amount":"0.5""#, r#""amount":"0""#), ""),
    ] {
        let mut h = loaded(&odd);
        assert_eq!(held(&mut h), (0, false), "{odd}");
        assert_eq!(h.e.store().positions_complete_except().join(","), missing);
        // Each of these rows was read, so none is told as unreadable (TEAL-1557).
        assert!(h.e.unreadable_events().is_empty(), "{odd}");
        assert_eq!(
            held(&mut loaded(&format!("{POSITION},{odd}"))),
            (1, false),
            "{odd}"
        );
    }
}
#[test]
fn a_failed_or_partial_read_keeps_the_rows_and_withdraws_the_proof() {
    let empty = snapshot("", "");
    for body in [
        REFUSED.to_string(),
        "{}".into(),
        "not json".into(),
        empty.replace(r#""positions":[],"#, ""),
        empty.replace(r#""positions":[]"#, r#""positions":null"#),
        snapshot("", &LONG.replace(r#""amount":"0.5","#, "")),
        empty.replace(r#""subaccount_id":9"#, r#""subaccount_id":10"#),
        empty.replace(r#""label":"""#, r#""label":"","failed_to_fetch":true"#),
    ] {
        let mut h = loaded(LONG);
        refresh(&mut h);
        h.reply("/private/get_trigger_orders", NO_STOPS);
        h.reply("/private/get_subaccount", &body);
        assert_eq!(held(&mut h), (1, false), "{body}");
        refresh(&mut h);
        h.reply("/private/get_trigger_orders", NO_STOPS);
        h.reply("/private/get_subaccount", &empty);
        assert_eq!(held(&mut h), (0, true), "{body}");
    }
}
#[test]
fn a_read_that_never_answers_or_is_rate_limited_withdraws_the_proof() {
    let mut h = loaded("");
    refresh(&mut h);
    h.reply("/private/get_trigger_orders", NO_STOPS);
    let i = h
        .requests
        .iter()
        .position(|r| r.url.ends_with("/private/get_subaccount"))
        .unwrap();
    let request = h.requests.remove(i).id;
    h.e.handle(
        NOW,
        Event::HttpFailed {
            request,
            error: "timeout",
        },
    );
    assert_eq!(held(&mut h), (0, false));

    for needle in ["/private/get_trigger_orders", "/private/get_subaccount"] {
        let mut h = loaded("");
        refresh(&mut h);
        if needle.ends_with("subaccount") {
            h.reply("/private/get_trigger_orders", NO_STOPS);
        }
        let limited = Response {
            status: 429,
            headers: "",
            body: "",
        };
        h.limit(needle, limited, 10_000.);
        assert_eq!(held(&mut h), (0, false), "{needle}");
    }
}
/// Listing the option gives it a market, but still no row in the table.
#[test]
fn a_held_option_is_not_complete_once_the_option_list_has_loaded() {
    use serde_json::{Value, json};
    const OPTION: &str = "ETH-20261218-1200-C";
    let option = LONG
        .replace("ETH-PERP", OPTION)
        .replace(r#""perp""#, r#""option""#);
    let mut h = Harness::build(Some(9), None, false, true);
    h.seed_public();
    let mut account: Value = serde_json::from_str(&snapshot("", &option)).unwrap();
    account["result"]["risk_universe_id"] = json!(1);
    h.reply("/private/get_trigger_orders", NO_STOPS);
    h.reply("/private/get_subaccount", &account.to_string());
    assert_eq!(held(&mut h), (0, false), "option not listed yet");
    let tape: Value = serde_json::from_str(include_str!("fixtures/mainnet-options.json")).unwrap();
    let page = json!({
        "result": {
            "instruments": tape["instruments"],
            "pagination": { "count": 5, "num_pages": 1 },
        },
    });
    h.reply("/public/get_all_instruments", &page.to_string());
    assert!(h.e.store().market_by_id(OPTION).is_some());
    assert_eq!(held(&mut h), (0, false), "listing it proves nothing");
    for (positions, expected) in [
        (option.clone(), (0, false)),
        (format!("{LONG},{option}"), (1, false)),
        (LONG.to_string(), (1, true)),
        (String::new(), (0, true)),
    ] {
        refresh(&mut h);
        h.reply("/private/get_trigger_orders", NO_STOPS);
        h.reply("/private/get_subaccount", &snapshot("", &positions));
        assert_eq!(held(&mut h), expected, "{positions}");
    }
}
/// The trigger list says nothing about positions.
#[test]
fn a_failed_trigger_list_does_not_withhold_the_position_proof() {
    let mut h = Harness::new(Some(9));
    h.seed_public();
    h.reply("/private/get_trigger_orders", REFUSED);
    h.reply("/private/get_subaccount", &snapshot("", ""));
    assert_eq!(held(&mut h), (0, true));
}
#[test]
fn a_position_closing_while_subscribed_is_proven_closed_by_the_next_read() {
    for (channel, data) in [
        ("trades", BOUGHT.replace(r#""buy""#, r#""sell""#)),
        ("balances", LIQUIDATED.into()),
        ("trades", "[{}]".into()),
    ] {
        let mut h = loaded(LONG);
        let socket = log_in(&mut h);
        h.reply("/private/get_trigger_orders", NO_STOPS);
        h.reply("/private/get_subaccount", &snapshot("", LONG));
        assert_eq!(held(&mut h), (1, true));
        stream(&mut h, socket, channel, &data);
        assert_eq!(held(&mut h), (1, false), "{channel} {data}");
        h.reply("/private/get_trigger_orders", NO_STOPS);
        h.reply("/private/get_subaccount", &snapshot("", ""));
        assert_eq!(held(&mut h), (0, true), "{channel} {data}");
    }
}
/// The read left before the fill, so its empty list is older than the position.
#[test]
fn an_empty_list_overtaken_by_a_fill_does_not_prove_flat() {
    let mut h = loaded("");
    let socket = log_in(&mut h);
    h.reply("/private/get_trigger_orders", NO_STOPS);
    stream(&mut h, socket, "trades", BOUGHT);
    h.reply("/private/get_subaccount", &snapshot("", ""));
    assert_eq!(held(&mut h), (0, false));
    h.reply("/private/get_trigger_orders", NO_STOPS);
    h.reply("/private/get_subaccount", &snapshot("", LONG));
    assert_eq!(held(&mut h), (1, true));
}
/// The close happened while the stream was down, so only the read after login can tell.
#[test]
fn a_position_closed_during_a_disconnect_is_proven_closed_after_the_reconnect() {
    for fails in [false, true] {
        let mut h = loaded(LONG);
        let socket = log_in(&mut h);
        h.reply("/private/get_trigger_orders", NO_STOPS);
        h.reply("/private/get_subaccount", &snapshot("", LONG));
        h.actions.clear();
        h.e.handle(NOW, Event::WsClosed { socket, code: 1006 });
        h.collect();
        let timer = h
            .actions
            .iter()
            .filter_map(|a| match a {
                Action::SetTimer { timer, at_ms } => Some((*timer, *at_ms)),
                _ => None,
            })
            .min_by(|a, b| a.1.total_cmp(&b.1))
            .expect("reconnect timer");
        h.e.handle(timer.1, Event::TimerFired { timer: timer.0 });
        h.collect();
        log_in(&mut h);
        h.reply("/private/get_trigger_orders", NO_STOPS);
        if fails {
            h.reply("/private/get_subaccount", REFUSED);
            assert_eq!(held(&mut h), (1, false));
        } else {
            h.reply("/private/get_subaccount", &snapshot("", ""));
            assert_eq!(held(&mut h), (0, true));
        }
    }
}

#[test]
fn one_option_catalogue_read_keeps_the_universe_it_started_with() {
    use serde_json::{Value, json};
    let mut h = Harness::build(Some(9), None, false, true);
    h.seed_public();
    let mut account: Value = serde_json::from_str(&snapshot("", "")).unwrap();
    account["result"]["risk_universe_id"] = json!(3);
    h.reply("/private/get_trigger_orders", NO_STOPS);
    h.reply("/private/get_subaccount", &account.to_string());
    // A later snapshot that names no universe lands between the two pages.
    h.e.handle(
        NOW,
        Event::Command(safe_cex_engine::Command::Venue {
            command: 904,
            action: safe_cex_engine::VenueAction::RefreshOrdersWithToken {
                symbols: Some(vec!["ETHUSDC".into()]),
                token: "01234567-89ab-4def-8123-456789abcdef-000000000004".into(),
            },
        }),
    );
    h.collect();
    h.reply("/private/get_trigger_orders", NO_STOPS);
    h.reply("/private/get_subaccount", &snapshot("", ""));
    let tape: Value = serde_json::from_str(include_str!("fixtures/mainnet-options.json")).unwrap();
    let page = json!({
        "result": {
            "instruments": tape["instruments"],
            "pagination": { "count": 5, "num_pages": 2 },
        },
    });
    // Public reads are paced, so the second page needs a later clock.
    h.now += 251.;
    h.reply("/public/get_all_instruments", &page.to_string());
    let mut last = page;
    last["result"]["instruments"] = json!([]);
    let request = h.reply("/public/get_all_instruments", &last.to_string());
    let body: Value = serde_json::from_str(request.body.as_deref().unwrap()).unwrap();
    assert_eq!(
        (&body["page"], &body["risk_universe_id"]),
        (&json!(2), &json!(3))
    );
    assert_eq!(
        h.e.store().markets().len(),
        2,
        "one perp, one option of universe 3"
    );
}

/// TEAL-1296: a position message the SDK cannot decode is an update it lost.
#[test]
fn an_undecodable_position_update_has_the_list_read_again() {
    for channel in ["trades", "balances"] {
        let mut h = loaded("");
        let socket = log_in(&mut h);
        h.reply("/private/get_trigger_orders", NO_STOPS);
        h.reply("/private/get_subaccount", &snapshot("", ""));
        assert_eq!(held(&mut h), (0, true));
        let frame = format!(r#"{{"method":7,"params":{{"channel":"9.{channel}","data":[]}}}}"#);
        h.ws(socket, &frame);
        assert_eq!(held(&mut h), (0, false), "{channel}");
        h.reply("/private/get_trigger_orders", NO_STOPS);
        h.reply("/private/get_subaccount", &snapshot("", LONG));
        assert_eq!(held(&mut h), (1, true), "{channel}");
    }
}
