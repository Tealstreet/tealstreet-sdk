use safe_cex_engine::signing::{Identities, Provider};
use safe_cex_engine::{Action, Command, Engine, Event, HttpRequest, Notice, Query, Response};
use safe_cex_venue_derive::{Derive, Options};
use serde_json::{Value, json};

const NOW: f64 = 1_796_221_963_877.;
const WALLET: &str = "0x1111111111111111111111111111111111111111";
const MARKET: &str = r#"{"instrument_type":"perp","instrument_name":"ETH-PERP","is_active":true,"tick_size":"0.01","minimum_amount":"0.01","maximum_amount":"10000","amount_step":"0.001","maker_fee_rate":"0.0001","taker_fee_rate":"0.0003","base_fee":"0.01","base_currency":"ETH","quote_currency":"USDC","perp_details":{"srm_perp_margin_requirements":{"im_perp_req":"0.066","max_leverage":"15.15"}},"base_asset_address":"0xAf65752C4643E25C02F693f9D4FE19cF23a095E3","base_asset_sub_id":"0"}"#;

fn signer() -> (Provider, Identities) {
    let policy = serde_json::from_str(r#"{"primary":{"source":"scalarOnly","signingAlgorithm":"secp256k1Digest","secretEncoding":"hex","trimSigning":false}}"#).unwrap();
    let (provider, identities, _) = safe_cex_crypto::signer::LocalSigner::from_json_with_facts(
        json!({"primary":{"secret":format!("0x{}", "ab".repeat(32))}}).to_string(),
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
        let (provider, identities) = signer();
        let mut e = safe_cex_engine::test_support::seeded_engine(Derive::new(Options {
            wallet: Some(WALLET.into()),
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
        h.reply(
            "/public/get_tickers",
            r#"{"result":{"tickers":{"ETH-PERP":{"t":1796221963877,"b":"2999","a":"3001","M":"3000","I":"3000","f":"0.0000125","minp":"2940","maxp":"3060","stats":{"p":"0.01"}}}}}"#,
        );
        h.reply(
            "/private/get_subaccount",
            r#"{"result":{"subaccount_id":9,"subaccount_value":"10000","initial_margin":"8000","positions":[],"open_orders":[]}}"#,
        );
        h.reply(
            "/private/get_trigger_orders",
            r#"{"result":{"subaccount_id":9,"orders":[]}}"#,
        );
        h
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
            .unwrap_or_else(|| panic!("no request {needle}: {:?}", self.actions));
        self.requests.remove(i)
    }
    fn reply(&mut self, needle: &str, body: &str) -> Value {
        let request = self.take(needle);
        self.e.handle(
            NOW,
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
        if needle.starts_with("/private") {
            assert!(
                request
                    .headers
                    .iter()
                    .any(|(name, value)| *name == "X-DeriveWallet" && value == WALLET),
                "private reads carry the session login"
            );
        }
        serde_json::from_str(request.body.as_deref().unwrap_or("null")).unwrap()
    }
    fn query(&mut self, command: u32, query: Query) {
        self.e
            .handle(NOW, Event::Command(Command::Query { command, query }));
        self.collect();
    }
    fn done(&self, id: u32) -> Value {
        self.actions
            .iter()
            .find_map(|a| match a {
                Action::Notice(Notice::CommandDone { command, result }) if *command == id => {
                    Some(serde_json::from_str(result).unwrap())
                }
                _ => None,
            })
            .unwrap_or_else(|| panic!("command {id} not done: {:?}", self.actions))
    }
    fn failed(&self, id: u32) -> &safe_cex_engine::VenueError {
        self.actions
            .iter()
            .find_map(|a| match a {
                Action::Notice(Notice::CommandFailed { command, error }) if *command == id => {
                    Some(error)
                }
                _ => None,
            })
            .unwrap_or_else(|| panic!("command {id} not failed: {:?}", self.actions))
    }
}

fn trade(id: &str, t: f64, fee: &str, pnl: &str, role: &str) -> Value {
    json!({
        "trade_id": id, "order_id": "o-1", "subaccount_id": 9, "instrument_name": "ETH-PERP",
        "direction": "sell", "trade_price": "3000", "trade_amount": "0.5", "trade_fee": fee,
        "realized_pnl": "0", "realized_pnl_excl_fees": pnl, "liquidity_role": role,
        "timestamp": t as u64, "mark_price": "3000", "index_price": "3000", "is_transfer": false,
        "label": "", "op_uuid": "op", "quote_id": null, "rfq_id": null, "block_trade_id": null,
        "expected_rebate": "0", "extra_fee": "0"
    })
}
fn page(field: &str, rows: Vec<Value>, num_pages: u32) -> String {
    let mut result = json!({field: rows, "pagination": {"count": 0, "num_pages": num_pages}});
    // Funding pages name the subaccount on each event, never on the page.
    if field != "events" {
        result["subaccount_id"] = json!(9);
    }
    json!({ "result": result }).to_string()
}

#[test]
fn fills_walk_numbered_pages_under_the_window_end_fixed_at_the_first() {
    let mut h = Harness::new();
    let from = NOW - 60_000.;
    h.query(
        7,
        Query::Fills {
            symbol: Some("ETHUSDC".into()),
            order_id: None,
            from_ms: Some(from),
            to_ms: None,
            limit: None,
        },
    );
    let first = h.reply(
        "/private/get_trade_history",
        &page(
            "trades",
            vec![trade("t-2", NOW - 1_000., "0.45", "12.5", "taker")],
            2,
        ),
    );
    assert_eq!(
        first,
        json!({"subaccount_id": 9, "instrument_name": "ETH-PERP", "from_timestamp": from as u64,
            "to_timestamp": NOW as u64, "page": 1, "page_size": 1000})
    );
    // The same execution repeated on the next page is one fill.
    let second = h.reply(
        "/private/get_trade_history",
        &page(
            "trades",
            vec![
                trade("t-2", NOW - 1_000., "0.45", "12.5", "taker"),
                trade("t-1", NOW - 2_000., "-0.05", "0", "maker"),
            ],
            2,
        ),
    );
    assert_eq!(
        (&second["page"], &second["to_timestamp"]),
        (&json!(2), &json!(NOW as u64))
    );
    assert!(h.requests.is_empty());
    let fills = h.done(7);
    assert_eq!(fills.as_array().unwrap().len(), 2);
    assert_eq!(
        fills[0],
        json!({"id": "t-2", "timestamp": ((NOW as u64 - 1_000) / 1000) as f64, "symbol": "ETHUSDC",
            "orderId": "o-1", "price": 3000.0, "qty": 0.5, "side": "sell", "commission": 0.45,
            "commissionAsset": "USDC", "realizedPnl": 12.5, "maker": false})
    );
    assert_eq!(
        (&fills[1]["id"], &fills[1]["maker"]),
        (&json!("t-1"), &json!(true))
    );
}

#[test]
fn income_reads_pnl_and_fees_from_trades_then_funding() {
    let mut h = Harness::new();
    h.query(
        8,
        Query::Income {
            symbol: None,
            kind: None,
            from_ms: Some(NOW - 60_000.),
            to_ms: Some(NOW),
            limit: None,
        },
    );
    h.reply(
        "/private/get_trade_history",
        &page(
            "trades",
            vec![
                trade("t-2", NOW - 1_000., "0.45", "12.5", "taker"),
                trade("t-1", NOW - 2_000., "-0.05", "0", "maker"),
            ],
            1,
        ),
    );
    let funding = h.reply(
        "/private/get_funding_history",
        &page(
            "events",
            vec![
                json!({"batch_uuid": "b-1", "instrument_name": "ETH-PERP", "funding": "-0.3", "pnl": "4",
                    "subaccount_id": 9, "timestamp": NOW as u64 - 500, "batch_status": "Settled"}),
                json!({"batch_uuid": "b-0", "instrument_name": "ETH-PERP", "funding": "0", "pnl": "0",
                    "subaccount_id": 9, "timestamp": NOW as u64 - 3_600_000, "batch_status": "Settled"}),
                // Funding still settling, or whose batch failed, has not reached the account.
                json!({"batch_uuid": "b-2", "instrument_name": "ETH-PERP", "funding": "-0.2", "pnl": "0",
                    "subaccount_id": 9, "timestamp": NOW as u64 - 400, "batch_status": "Settling",
                    "tx_hash": null}),
                json!({"batch_uuid": "b-3", "instrument_name": "ETH-PERP", "funding": "-0.1", "pnl": "0",
                    "subaccount_id": 9, "timestamp": NOW as u64 - 300, "batch_status": "SettlingError"}),
            ],
            1,
        ),
    );
    assert_eq!(
        funding,
        json!({"subaccount_id": 9, "start_timestamp": NOW as u64 - 60_000,
            "end_timestamp": NOW as u64, "page": 1, "page_size": 1000})
    );
    let income = h.done(8);
    let kinds: Vec<(&str, f64, &str)> = income
        .as_array()
        .unwrap()
        .iter()
        .map(|r| {
            (
                r["incomeType"].as_str().unwrap(),
                r["income"].as_f64().unwrap(),
                r["tranId"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        kinds,
        vec![
            (
                "FUNDING_FEE",
                -0.3,
                format!("b-1:ETH-PERP:{}", NOW as u64 - 500).as_str()
            ),
            ("COMMISSION", -0.45, "t-2:fee"),
            ("REALIZED_PNL", 12.5, "t-2:pnl"),
            ("REBATE", 0.05, "t-1:fee"),
        ]
    );
    assert_eq!(income[0]["category"], "funding");
    assert_eq!(income[3]["category"], "rebate");

    // Asking for funding alone skips the trade walk.
    h.query(
        9,
        Query::Income {
            symbol: Some("ETHUSDC".into()),
            kind: Some("FUNDING_FEE".into()),
            from_ms: None,
            to_ms: Some(NOW),
            limit: Some(5),
        },
    );
    let only = h.reply("/private/get_funding_history", &page("events", vec![], 1));
    assert_eq!(only["instrument_name"], "ETH-PERP");
    assert!(only.get("start_timestamp").is_none());
    assert_eq!(h.done(9), json!([]));

    // An event for another subaccount means the page is not this account's.
    h.query(
        10,
        Query::Income {
            symbol: None,
            kind: Some("FUNDING_FEE".into()),
            from_ms: None,
            to_ms: Some(NOW),
            limit: None,
        },
    );
    h.reply(
        "/private/get_funding_history",
        &page(
            "events",
            vec![
                json!({"batch_uuid": "b-9", "instrument_name": "ETH-PERP", "funding": "-0.3",
                "pnl": "0", "subaccount_id": 10, "timestamp": NOW as u64 - 500,
                "batch_status": "Settled"}),
            ],
            1,
        ),
    );
    assert!(
        h.failed(10)
            .message
            .contains("Malformed Derive history page")
    );
}

#[test]
fn order_history_keeps_the_symbol_locally_and_a_refusal_fails_the_read() {
    let mut h = Harness::new();
    assert!(h.e.capabilities().reject_order_history_filters);
    h.query(
        10,
        Query::OrderHistory {
            symbol: Some("ETHUSDC".into()),
            from_ms: None,
            to_ms: None,
            limit: Some(10),
        },
    );
    let order = |id: &str, instrument: &str, status: &str| {
        json!({"order_id": id, "subaccount_id": 9, "instrument_name": instrument, "direction": "buy",
            "order_type": "limit", "order_status": status, "time_in_force": "gtc", "amount": "1",
            "filled_amount": if status == "filled" { "1" } else { "0" }, "limit_price": "2900",
            "average_price": if status == "filled" { "2899.5" } else { "0" }, "label": "",
            "trigger_price": null, "trigger_type": null, "creation_timestamp": NOW as u64 - 5_000,
            "last_update_timestamp": NOW as u64 - 4_000, "order_fee": "0.87", "max_fee": "2",
            "nonce": "1", "signer": WALLET, "signature": "0x", "signature_expiry_sec": 1,
            "mmp": false, "is_transfer": false, "extra_fee": "0", "quote_id": null,
            "replaced_order_id": null, "signed_limit_price": null, "cancel_reason": ""})
    };
    let body = h.reply(
        "/private/get_order_history",
        &page(
            "orders",
            vec![
                order("o-1", "ETH-PERP", "filled"),
                order("o-2", "BTC-PERP", "cancelled"),
                order("o-3", "ETH-PERP", "cancelled"),
            ],
            1,
        ),
    );
    assert!(body.get("instrument_name").is_none());
    let orders = h.done(10);
    let ids: Vec<&str> = orders
        .as_array()
        .unwrap()
        .iter()
        .map(|o| o["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, vec!["o-1", "o-3"]);
    assert_eq!(
        (
            &orders[0]["status"],
            &orders[0]["averagePrice"],
            &orders[0]["fees"]
        ),
        (&json!("closed"), &json!(2899.5), &json!(0.87))
    );
    assert!(orders[1].get("averagePrice").is_none());

    h.query(
        11,
        Query::Fills {
            symbol: None,
            order_id: Some("o-1".into()),
            from_ms: None,
            to_ms: None,
            limit: None,
        },
    );
    let refused = h.reply(
        "/private/get_trade_history",
        r#"{"error":{"code":14014,"message":"Signature invalid"}}"#,
    );
    assert_eq!(refused["order_id"], "o-1");
    let error = h.failed(11);
    assert_eq!(error.venue_code.as_deref(), Some("14014"));
}

#[test]
fn income_counts_each_stage_against_the_limit_on_its_own() {
    let mut h = Harness::new();
    h.query(
        10,
        Query::Income {
            symbol: None,
            kind: None,
            from_ms: None,
            to_ms: Some(NOW),
            limit: Some(2),
        },
    );
    // The trade stage alone already holds more rows than the limit.
    h.reply(
        "/private/get_trade_history",
        &page(
            "trades",
            vec![
                trade("t-2", NOW - 1_000., "0.45", "12.5", "taker"),
                trade("t-1", NOW - 2_000., "0.05", "3", "taker"),
            ],
            1,
        ),
    );
    let event = |id: &str, t: u64| {
        json!({"batch_uuid": id, "instrument_name": "ETH-PERP", "funding": "-0.3", "pnl": "0",
            "subaccount_id": 9, "timestamp": t, "batch_status": "Settled"})
    };
    h.reply(
        "/private/get_funding_history",
        &page("events", vec![event("b-2", NOW as u64 - 500)], 2),
    );
    // Funding has one row of its own, under the limit, so its walk continues.
    let second = h.reply(
        "/private/get_funding_history",
        &page("events", vec![event("b-1", NOW as u64 - 700)], 2),
    );
    assert_eq!(second["page"], 2);
    assert_eq!(h.done(10).as_array().unwrap().len(), 2);
}
