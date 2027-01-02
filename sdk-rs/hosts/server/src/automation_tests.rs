use super::*;
use safe_cex_engine::model::{Limits as MarketLimits, Min, MinMax, PlaceOrderOpts, Precision};

const SEED: [u8; 32] = [7; 32];
const NOW: u64 = 1_790_000_000_000;

fn key() -> [u8; 32] {
    safe_cex_crypto::ed25519::public_key(&SEED).unwrap()
}

/// A UUIDv7 minted `age_ms` before `NOW`.
fn intent(age_ms: u64) -> String {
    let ms = format!("{:012x}", NOW - age_ms);
    format!("{}-{}-7000-8000-000000000001", &ms[..8], &ms[8..])
}

fn market(symbol: &str, contract_size: f64, inverse: bool) -> Market {
    Market {
        id: symbol.into(),
        symbol: symbol.into(),
        pretty_symbol: None,
        base: symbol
            .trim_end_matches("USDT")
            .trim_end_matches("USD")
            .into(),
        quote: if inverse { "USD" } else { "USDT" }.into(),
        active: true,
        precision: Precision {
            amount: 0.001,
            price: 0.1,
        },
        limits: MarketLimits {
            amount: MinMax {
                min: 0.001,
                max: 1000.,
            },
            leverage: MinMax { min: 1., max: 100. },
            price: Some(Min { min: 0.1 }),
        },
        contract_size: Some(contract_size),
        is_expiring: Some(false),
        is_inverse: Some(inverse),
        is_spot: None,
        is_perpetual: Some(true),
        is_read_only: None,
        isolated_only: None,
        reduce_only_market: false,
        taker_fee: None,
        maker_fee: None,
    }
}

fn ticker(symbol: &str, last: f64) -> Ticker {
    Ticker {
        symbol: symbol.into(),
        last,
        bid: last - 0.5,
        ask: last + 0.5,
        mark: last,
        index: last,
        ..Ticker::default()
    }
}

fn position(symbol: &str, side: PositionSide, contracts: f64, price: f64) -> Position {
    Position {
        id: format!("{symbol}-{side:?}"),
        symbol: symbol.into(),
        side,
        entry_price: price,
        notional: contracts * price,
        leverage: 5.,
        margin_type: None,
        position_mode: None,
        unrealized_pnl: 0.,
        realized_pnl: None,
        contracts,
        liquidation_price: 0.,
        margin_size: None,
        last_update: None,
    }
}

fn label(market: u32, symbol_type: &str) -> InstrumentClassification {
    InstrumentClassification {
        market,
        symbol_type: Some(symbol_type.into()),
        market_region: None,
        underlying_ticker: None,
    }
}

struct Book {
    markets: Vec<Market>,
    labels: Vec<InstrumentClassification>,
    tickers: Vec<Ticker>,
    positions: Vec<Position>,
    balance: Balance,
    currencies: Vec<CurrencyBalance>,
    /// Whether the venue holds a reduce-only order to reducing.
    enforced: bool,
    positions_stale: bool,
    currencies_current: bool,
}

impl Book {
    fn new() -> Self {
        Self {
            markets: vec![
                market("BTCUSDT", 1., false),
                market("ETHUSDT", 1., false),
                market("BTCUSD", 1., true),
            ],
            labels: Vec::new(),
            tickers: vec![
                ticker("BTCUSDT", 50_000.),
                ticker("ETHUSDT", 2_500.),
                ticker("BTCUSD", 50_000.),
            ],
            positions: Vec::new(),
            balance: Balance {
                free: 1_000.,
                ..Balance::default()
            },
            currencies: Vec::new(),
            enforced: true,
            positions_stale: false,
            currencies_current: true,
        }
    }

    fn view(&self, venue: &'static str) -> View<'_> {
        View {
            venue,
            markets: &self.markets,
            labels: &self.labels,
            tickers: &self.tickers,
            positions: &self.positions,
            balance: Some(&self.balance),
            markets_loaded: true,
            positions_loaded: true,
            positions_stale: self.positions_stale,
            currencies: &self.currencies,
            currencies_current: self.currencies_current,
            reduce_only_enforced: if self.enforced { &|_| true } else { &|_| false },
        }
    }
}

/// A cap no test order reaches: an opening needs one.
fn roomy() -> Limits {
    Limits {
        max_order_usd: Some(1e9),
        symbols: None,
    }
}

fn action(value: Value) -> Action {
    serde_json::from_value(value).unwrap()
}

fn buy_usd(symbol: &str, usd: f64) -> Action {
    action(
        json!({"kind":"order","side":"buy","symbol":symbol,"size":{"kind":"usd","usd":usd},
        "entry":{"kind":"market"},"reduceOnly":false,"postOnly":false}),
    )
}

fn orders(plan: &Plan) -> &[Value] {
    match &plan.work {
        Work::Orders(orders) => orders,
        other => panic!("expected orders, got {other:?}"),
    }
}

fn signed(dispatch: &Value) -> Vec<u8> {
    let envelope = serde_json::to_vec(dispatch).unwrap();
    let message = [ENVELOPE_DOMAIN, &envelope].concat();
    let signature = safe_cex_crypto::ed25519::sign(&message, &SEED).unwrap();
    let standard = base64::engine::general_purpose::STANDARD;
    serde_json::to_vec(&json!({
        "envelope": standard.encode(envelope),
        "signature": standard.encode(signature),
    }))
    .unwrap()
}

fn dispatch_json(action: Value) -> Value {
    let intent_id = intent(1_000);
    json!({
        "v": 1,
        "owner": "user-1",
        "accountDigest": "ab".repeat(32),
        "venue": "bybit",
        "triggerId": "trg_01",
        "automationId": "auto_01",
        "source": "webhook",
        "intentId": intent_id,
        "fingerprint": fingerprint(&intent_id, "bybit", &action).unwrap(),
        "limits": {"maxOrderUsd": 500},
        "riskRevision": 3,
        "expiresAtMs": NOW + 5_000,
        "action": action,
    })
}

fn market_buy() -> Value {
    json!({"kind":"order","side":"buy","symbol":"BYBIT:BTCUSDT.P","size":{"kind":"usd","usd":100},
        "entry":{"kind":"market"},"reduceOnly":false,"postOnly":false})
}

#[test]
fn a_router_signed_envelope_verifies_with_its_action() {
    let (dispatch, action) = verify(&signed(&dispatch_json(market_buy())), &key(), NOW).unwrap();
    assert_eq!(dispatch.trigger_id, "trg_01");
    assert_eq!(dispatch.limits.max_order_usd, Some(500.));
    assert_eq!(dispatch.source, Source::Webhook);
    assert!(matches!(
        action,
        Action::Order {
            side: Side::Buy,
            ..
        }
    ));
}

#[test]
fn an_envelope_another_key_signed_or_one_altered_after_signing_is_refused() {
    let body = signed(&dispatch_json(market_buy()));
    let other = safe_cex_crypto::ed25519::public_key(&[9; 32]).unwrap();
    assert_eq!(
        verify(&body, &other, NOW).unwrap_err(),
        Reason::BadSignature
    );

    let mut tampered: Value = serde_json::from_slice(&body).unwrap();
    let standard = base64::engine::general_purpose::STANDARD;
    let mut envelope: Value = serde_json::from_slice(
        &standard
            .decode(tampered["envelope"].as_str().unwrap())
            .unwrap(),
    )
    .unwrap();
    envelope["limits"]["maxOrderUsd"] = 1_000_000.into();
    tampered["envelope"] = standard
        .encode(serde_json::to_vec(&envelope).unwrap())
        .into();
    assert_eq!(
        verify(&serde_json::to_vec(&tampered).unwrap(), &key(), NOW).unwrap_err(),
        Reason::BadSignature
    );
    assert_eq!(
        verify(b"{}", &key(), NOW).unwrap_err(),
        Reason::InvalidEnvelope
    );
}

#[test]
fn an_expired_or_far_future_envelope_and_an_old_intent_are_refused() {
    let mut expired = dispatch_json(market_buy());
    expired["expiresAtMs"] = NOW.into();
    assert_eq!(
        verify(&signed(&expired), &key(), NOW).unwrap_err(),
        Reason::Expired
    );
    let mut far = dispatch_json(market_buy());
    far["expiresAtMs"] = (NOW + ENVELOPE_TTL_MS + 1).into();
    assert_eq!(
        verify(&signed(&far), &key(), NOW).unwrap_err(),
        Reason::Expired
    );

    let mut old = dispatch_json(market_buy());
    let stale = intent(11_000);
    old["fingerprint"] = fingerprint(&stale, "bybit", &market_buy()).unwrap().into();
    old["intentId"] = stale.into();
    assert_eq!(
        verify(&signed(&old), &key(), NOW).unwrap_err(),
        Reason::Expired
    );
}

#[test]
fn a_fingerprint_that_is_not_the_actions_own_is_refused() {
    let mut other = dispatch_json(market_buy());
    other["action"]["size"]["usd"] = 101.into();
    assert_eq!(
        verify(&signed(&other), &key(), NOW).unwrap_err(),
        Reason::FingerprintDiffers
    );
    let mut moved = dispatch_json(market_buy());
    moved["venue"] = "binance".into();
    assert_eq!(
        verify(&signed(&moved), &key(), NOW).unwrap_err(),
        Reason::FingerprintDiffers
    );
}

/// `fingerprints` in the shared fixture is computed by the TypeScript canonical form the router
/// uses, and its first row is the literal the router's own test pins.
#[test]
fn the_fingerprint_matches_the_routers_byte_for_byte() {
    let fixture: Value =
        serde_json::from_str(include_str!("../tests/data/automation-dispatch-v1.json")).unwrap();
    let rows = fixture["fingerprints"].as_array().unwrap();
    assert!(rows.len() >= 4);
    for row in rows {
        assert_eq!(
            fingerprint(
                row["intentId"].as_str().unwrap(),
                row["venue"].as_str().unwrap(),
                &row["action"]
            )
            .as_deref(),
            Ok(row["fingerprint"].as_str().unwrap()),
            "{row}"
        );
    }
}

/// The router's own rows (`automationSymbols.fixture.json`, copied unchanged): what each symbol
/// names on the box, and which stored ones equal the account's market, as the allowlist needs.
#[test]
fn the_routers_symbol_rows_name_the_same_markets_here() {
    let fixture: Value =
        serde_json::from_str(include_str!("../tests/data/automation-symbols.json")).unwrap();
    let named = |row: &Value| {
        let (venue, symbol) = (
            row["venue"].as_str().unwrap(),
            row["symbol"].as_str().unwrap(),
        );
        let action = json!({"kind":"close","target":{"kind":"symbol","symbol":symbol}});
        let mut envelope = dispatch_json(action.clone());
        envelope["venue"] = venue.into();
        envelope["fingerprint"] = fingerprint(&intent(1_000), venue, &action).unwrap().into();
        verify(&signed(&envelope), &key(), NOW).unwrap_or_else(|reason| panic!("{reason:?} {row}"));
        let listed = fixture["markets"][venue].as_array().unwrap();
        let labels: Vec<_> = (0..)
            .zip(listed)
            .filter_map(|(index, listed)| Some(label(index, listed["symbolType"].as_str()?)))
            .collect();
        let markets: Vec<Market> = listed
            .iter()
            .map(|listed| {
                let text = |name: &str| listed[name].as_str().unwrap().to_owned();
                Market {
                    id: text("id"),
                    base: text("base"),
                    quote: text("quote"),
                    ..market(&text("symbol"), 1., listed["inverse"] == true)
                }
            })
            .collect();
        use crate::symbols::UnnamedMarket::*;
        let names = |found: Vec<&Market>| -> Vec<String> {
            found.iter().map(|market| market.symbol.clone()).collect()
        };
        match crate::symbols::named_account_market(symbol, venue, &markets, &labels) {
            Ok((market, _)) => (Some(market.symbol.clone()), Value::Null, Vec::new()),
            Err(NoMarket(near)) => (None, "noMarket".into(), names(near)),
            Err(NoStockMarket) => (None, "noStockMarket".into(), Vec::new()),
            Err(Ambiguous(found)) => (None, "ambiguousSymbol".into(), names(found)),
            Err(Multiplier(found)) => (None, "contractMultiplier".into(), names(found)),
        }
    };
    let (written, stored) = (
        fixture["written"].as_array().unwrap(),
        fixture["stored"].as_array().unwrap(),
    );
    assert!(written.len() >= 22 && stored.len() >= 22);
    for row in written {
        let (market, reason, choices) = named(row);
        assert_eq!(market.as_deref(), row["market"].as_str(), "{row}");
        assert_eq!(reason, row["reason"], "{row}");
        let listed = row.get("choices").cloned().unwrap_or_else(|| json!([]));
        assert_eq!(json!(choices), listed, "{row}");
    }
    for row in stored {
        let exact = named(row).0.as_deref() == row["symbol"].as_str();
        assert_eq!(Some(exact), row["exact"].as_bool(), "{row}");
    }
}

#[test]
fn an_allowlisted_builder_market_passes_and_other_characters_stay_refused() {
    let mut book = Book::new();
    book.markets.push(market("XYZ|TSLA-PERP", 1., false));
    book.tickers.push(ticker("XYZ|TSLA-PERP", 400.));
    let limits = Limits {
        max_order_usd: Some(100.),
        symbols: Some(vec!["XYZ|TSLA-PERP".into()]),
    };
    let planned = plan(
        &buy_usd("XYZ|TSLA-PERP", 40.),
        &limits,
        &book.view("hyperliquid"),
    );
    assert_eq!(planned.unwrap().market.unwrap().symbol, "XYZ|TSLA-PERP");
    for symbol in ["XYZ\\TSLA", "XYZ TSLA", "XYZ;TSLA", ""] {
        let mut action = market_buy();
        action["symbol"] = symbol.into();
        assert_eq!(
            verify(&signed(&dispatch_json(action)), &key(), NOW).unwrap_err(),
            Reason::InvalidEnvelope,
            "{symbol}"
        );
    }
}

#[test]
fn an_envelope_naming_no_account_digest_or_carrying_unknown_fields_is_refused() {
    let mut short = dispatch_json(market_buy());
    short["accountDigest"] = "ab".into();
    assert_eq!(
        verify(&signed(&short), &key(), NOW).unwrap_err(),
        Reason::InvalidEnvelope
    );
    let mut anywhere = dispatch_json(market_buy());
    anywhere.as_object_mut().unwrap().remove("venue");
    assert_eq!(
        verify(&signed(&anywhere), &key(), NOW).unwrap_err(),
        Reason::InvalidEnvelope
    );
    let mut extra = dispatch_json(market_buy());
    extra["accountName"] = "Main".into();
    assert_eq!(
        verify(&signed(&extra), &key(), NOW).unwrap_err(),
        Reason::InvalidEnvelope
    );
}

#[test]
fn the_fingerprint_is_canonical_and_binds_intent_and_action() {
    let id = intent(0);
    let reordered: Value = serde_json::from_str(
        r#"{"postOnly":false,"reduceOnly":false,"entry":{"kind":"market"},"size":{"usd":100,"kind":"usd"},"symbol":"BYBIT:BTCUSDT.P","side":"buy","kind":"order"}"#,
    )
    .unwrap();
    assert_eq!(
        fingerprint(&id, "bybit", &market_buy()),
        fingerprint(&id, "bybit", &reordered)
    );
    assert_ne!(
        fingerprint(&id, "bybit", &market_buy()),
        fingerprint(&intent(1), "bybit", &market_buy())
    );
    assert_ne!(
        fingerprint(&id, "bybit", &market_buy()),
        fingerprint(&id, "binance", &market_buy())
    );
    assert!(fingerprint("not-a-uuid", "bybit", &market_buy()).is_err());
}

#[test]
fn a_dispatch_key_must_be_a_32_byte_ed25519_point() {
    let standard = base64::engine::general_purpose::STANDARD;
    assert_eq!(parse_key(Some(&standard.encode(key()))), Some(key()));
    assert_eq!(parse_key(Some(&standard.encode([1u8; 31]))), None);
    assert_eq!(parse_key(Some("not base64")), None);
    assert_eq!(parse_key(None), None);
}

#[test]
fn enforced_risk_interim_refuses_automated_openings_with_a_named_reason() {
    assert_eq!(risk_gate(None, 0), Err(Reason::RiskPolicyStale));
    assert_eq!(risk_gate(Some((2, false)), 3), Err(Reason::RiskPolicyStale));
    assert_eq!(risk_gate(Some((3, true)), 3), Err(Reason::EnforcedRiskOn));
    assert_eq!(risk_gate(Some((4, false)), 3), Ok(()));
}

#[test]
fn a_usd_size_converts_like_the_cli_including_base_to_native_contracts() {
    let mut book = Book::new();
    let linear = plan(&buy_usd("BTCUSDT", 100.), &roomy(), &book.view("bybit")).unwrap();
    assert_eq!(orders(&linear)[0]["amount"], 0.002);
    assert!(linear.opening);

    // OKX-shaped linear contract: 0.01 BTC each, so $100 at 50,000 is 0.2 contracts.
    book.markets[0].contract_size = Some(0.01);
    let okx = plan(&buy_usd("BTCUSDT", 100.), &roomy(), &book.view("okx")).unwrap();
    assert_eq!(orders(&okx)[0]["amount"], 0.2);

    // Inverse: $1 contracts, the notional divided by contract size, no price.
    let inverse = plan(&buy_usd("BTCUSD", 100.), &roomy(), &book.view("bybit")).unwrap();
    assert_eq!(orders(&inverse)[0]["amount"], 100.);
}

#[test]
fn percent_sizes_follow_the_cli_scopes() {
    let mut book = Book::new();
    // 10% of 1,000 free at 1x (no position) at 50,000.
    let balance = action(json!({"kind":"order","side":"buy","symbol":"BTCUSDT",
        "size":{"kind":"percent","percent":10,"scope":"balance","defaultScope":"balance"},
        "entry":{"kind":"market"},"reduceOnly":false,"postOnly":false}));
    let sized = plan(&balance, &roomy(), &book.view("bybit")).unwrap();
    assert_eq!(orders(&sized)[0]["amount"], 0.002);

    // With a 5x position open the balance notional uses its leverage.
    book.positions = vec![position("BTCUSDT", PositionSide::Short, 0.5, 50_000.)];
    let levered = plan(&balance, &roomy(), &book.view("bybit")).unwrap();
    assert_eq!(orders(&levered)[0]["amount"], 0.01);

    // A reduce-only buy sizes a bare % off the short it reduces and floors to the step.
    let reduce = action(json!({"kind":"order","side":"buy","symbol":"BTCUSDT",
        "size":{"kind":"percent","percent":33,"scope":"position","defaultScope":"position"},
        "entry":{"kind":"market"},"reduceOnly":true,"postOnly":false}));
    let reduced = plan(&reduce, &roomy(), &book.view("bybit")).unwrap();
    assert_eq!(orders(&reduced)[0]["amount"], 0.165);
    assert_eq!(orders(&reduced)[0]["reduceOnly"], true);
    assert!(!reduced.opening);

    let no_leg = action(json!({"kind":"order","side":"sell","symbol":"BTCUSDT",
        "size":{"kind":"percent","percent":50,"scope":"position","defaultScope":"position"},
        "entry":{"kind":"market"},"reduceOnly":true,"postOnly":false}));
    assert_eq!(
        plan(&no_leg, &roomy(), &book.view("bybit"))
            .unwrap_err()
            .reason,
        Reason::NoPosition
    );
}

#[test]
fn the_resident_resolves_the_symbol_and_records_input_and_market() {
    let book = Book::new();
    let planned = plan(
        &buy_usd("BYBIT:BTCUSDT.P", 100.),
        &roomy(),
        &book.view("bybit"),
    )
    .unwrap();
    assert_eq!(planned.symbol_input.as_deref(), Some("BYBIT:BTCUSDT.P"));
    let market = planned.market.unwrap();
    assert_eq!(market.symbol, "BTCUSDT");
    assert_eq!(
        market.to_json(),
        json!({"symbol":"BTCUSDT","step":"tradingView"})
    );

    let refused = plan(&buy_usd("DOGEUSDT", 100.), &roomy(), &book.view("bybit")).unwrap_err();
    assert_eq!(refused.reason, Reason::NoMarket);
    assert_eq!(refused.symbol_input.as_deref(), Some("DOGEUSDT"));
    assert_eq!(refused.market, None);
}

#[test]
fn every_action_takes_the_market_its_symbol_means_or_names_why_not() {
    let mut book = Book::new();
    // Bybit lists the coin W and a stock the same way; only its label tells them apart.
    for (symbol, price) in [("WUSDT", 0.1), ("NVDAUSDT", 200.)] {
        book.markets.push(market(symbol, 1., false));
        book.tickers.push(ticker(symbol, price));
    }
    book.labels = vec![label(3, ""), label(4, "stock")];
    book.positions = vec![position("BTCUSDT", PositionSide::Long, 0.01, 50_000.)];
    let actions = |symbol: &str| {
        let close = action(json!({"kind":"close","target":{"kind":"symbol","symbol":symbol}}));
        let chase = action(json!({"kind":"chase","side":"buy","symbol":symbol,
            "size":{"kind":"usd","usd":100},"reduceOnly":false,"maxAttempts":3}));
        [buy_usd(symbol, 100.), close, chase]
    };
    for symbol in [
        "BINANCE:BTCUSDT.P",
        "SOMEFEED:BTCUSDT",
        "BTC",
        "COINBASE:BTCUSD",
        "BYBIT:BTCUSDT",
        "BTCUSDC",
    ] {
        for action in actions(symbol) {
            let planned = plan(&action, &roomy(), &book.view("bybit")).unwrap();
            assert_eq!(planned.symbol_input.as_deref(), Some(symbol));
            assert_eq!(planned.market.unwrap().symbol, "BTCUSDT", "{symbol}");
        }
    }
    let nvda = plan(&buy_usd("NASDAQ:NVDA", 100.), &roomy(), &book.view("bybit")).unwrap();
    assert_eq!(nvda.market.unwrap().symbol, "NVDAUSDT");
    for (symbol, reason, choices) in [
        ("NYSE:W", Reason::NoStockMarket, vec![]),
        ("SOMEFEED:W", Reason::NoMarket, vec!["WUSDT"]),
        ("HIP3XYZ:NVDAUSDC.P", Reason::NoMarket, vec!["NVDAUSDT"]),
        ("DOGEUSDT", Reason::NoMarket, vec![]),
        ("BTC/USDT:BTC", Reason::NoMarket, vec![]),
        ("BTCUSDT-26MAR27", Reason::NoMarket, vec![]),
        ("1000ETHUSDT", Reason::ContractMultiplier, vec!["ETHUSDT"]),
    ] {
        for action in actions(symbol) {
            let refused = plan(&action, &roomy(), &book.view("bybit")).unwrap_err();
            assert_eq!(refused.reason, reason, "{symbol}");
            assert_eq!(refused.symbol_input.as_deref(), Some(symbol));
            assert_eq!(refused.market, None);
            assert_eq!(refused.choices, choices, "{symbol}");
        }
    }
}

/// The receipt and the audit line both name the markets a refused symbol could have meant.
#[test]
fn a_symbol_refusal_names_a_bounded_list_of_choices() {
    let mut book = Book::new();
    for dex in ["XYZ", "FLX", "VNTL", "HYNA", "KM", "CASH", "PARA"] {
        book.markets
            .push(market(&format!("{dex}|TSLA-PERP"), 1., false));
    }
    let refused = plan(&buy_usd("TSLA", 100.), &roomy(), &book.view("hyperliquid")).unwrap_err();
    assert_eq!(refused.reason, Reason::AmbiguousSymbol);
    assert_eq!(refused.choices.len(), CHOICES_MAX);
    let (dispatch, _) = verify(&signed(&dispatch_json(market_buy())), &key(), NOW).unwrap();
    let data = Receipt {
        dispatch: &dispatch,
        symbol_input: Some("TSLA"),
        market: None,
        choices: &refused.choices,
        cap: CapRecord::default(),
    }
    .refused(refused.reason);
    assert_eq!(data["error"]["reason"], "ambiguousSymbol");
    assert_eq!(data["error"]["outcome"], "notSent");
    assert_eq!(data["error"]["choices"][0], "XYZ|TSLA-PERP");
    assert_eq!(data["error"]["choices"][4], "KM|TSLA-PERP");
}

#[test]
fn the_allowlist_holds_resolved_markets_and_is_checked_before_the_size() {
    let book = Book::new();
    let only_eth = Limits {
        max_order_usd: Some(1.),
        symbols: Some(vec!["ETHUSDT".into()]),
    };
    let refused = plan(&buy_usd("BTCUSDT.P", 100.), &only_eth, &book.view("bybit")).unwrap_err();
    assert_eq!(refused.reason, Reason::SymbolNotAllowed);
    assert_eq!(refused.market.unwrap().symbol, "BTCUSDT");
    let allowed = Limits {
        max_order_usd: Some(1_000.),
        symbols: Some(vec!["BTCUSDT".into()]),
    };
    assert!(plan(&buy_usd("BTCUSDT.P", 100.), &allowed, &book.view("bybit")).is_ok());
}

#[test]
fn the_size_cap_refuses_rather_than_shrinks_on_the_converted_order() {
    let book = Book::new();
    let cap = |usd| Limits {
        max_order_usd: Some(usd),
        symbols: None,
    };
    let at_cap = plan(&buy_usd("BTCUSDT", 100.), &cap(100.), &book.view("bybit")).unwrap();
    assert_eq!(orders(&at_cap)[0]["amount"], 0.002);
    let over = plan(&buy_usd("BTCUSDT", 100.), &cap(99.), &book.view("bybit")).unwrap_err();
    assert_eq!(over.reason, Reason::OverSizeCap);
    // A balance percent is compared once converted: 50% of 1,000 is $500 of BTC.
    let half = action(json!({"kind":"order","side":"buy","symbol":"BTCUSDT",
        "size":{"kind":"percent","percent":50,"scope":"balance","defaultScope":"balance"},
        "entry":{"kind":"market"},"reduceOnly":false,"postOnly":false}));
    assert_eq!(
        plan(&half, &cap(400.), &book.view("bybit"))
            .unwrap_err()
            .reason,
        Reason::OverSizeCap
    );
    // Inverse contracts are USD: 600 of them is $600.
    assert_eq!(
        plan(&buy_usd("BTCUSD", 600.), &cap(500.), &book.view("bybit"))
            .unwrap_err()
            .reason,
        Reason::OverSizeCap
    );
}

/// A cap every order in the tests below is over.
fn small() -> Limits {
    Limits {
        max_order_usd: Some(100.),
        symbols: None,
    }
}

fn refusal(action: &Action, book: &Book) -> Option<Reason> {
    plan(action, &small(), &book.view("bybit"))
        .err()
        .map(|refusal| refusal.reason)
}

#[test]
fn a_close_goes_over_the_cap_on_a_current_list_or_where_the_venue_holds_it_to_reducing() {
    let mut book = Book::new();
    book.positions = vec![
        position("ETHUSDT", PositionSide::Long, 0.01, 2_500.),
        position("BTCUSDT", PositionSide::Long, 1., 50_000.),
    ];
    let symbol = action(json!({"kind":"close","target":{"kind":"symbol","symbol":"BTCUSDT"}}));
    let longs = action(json!({"kind":"close","target":{"kind":"longs"}}));
    let part = action(
        json!({"kind":"close","target":{"kind":"symbol","symbol":"BTCUSDT"},
        "size":{"kind":"usd","usd":1e6}}),
    );
    for (enforced, stale, refused) in [
        (true, false, None),
        (true, true, None),
        (false, false, None),
        // Only the list stands between this close and the other side.
        (false, true, Some(Reason::PositionsStale)),
    ] {
        book.enforced = enforced;
        book.positions_stale = stale;
        for close in [&symbol, &longs, &part] {
            assert_eq!(
                refusal(close, &book),
                refused,
                "{enforced} {stale} {close:?}"
            );
        }
    }
    book.positions_stale = false;
    for close in [&symbol, &part] {
        let planned = plan(close, &small(), &book.view("bybit")).unwrap();
        assert_eq!(
            orders(&planned)[0]["amount"],
            1.,
            "never more than the position"
        );
        assert_eq!(orders(&planned)[0]["reduceOnly"], true);
    }
    let planned = plan(&longs, &small(), &book.view("bybit")).unwrap();
    assert_eq!(orders(&planned).len(), 2);

    // Within the cap an out-of-date list changes nothing: $25 of ETH.
    book.positions_stale = true;
    let eth = action(json!({"kind":"close","target":{"kind":"symbol","symbol":"ETHUSDT"}}));
    assert_eq!(refusal(&eth, &book), None);
}

#[test]
fn a_reduce_only_order_goes_over_the_cap_only_where_the_venue_enforces_it() {
    let sell_all = |reduce_only| sell("BTCUSDT", 40_000., reduce_only);
    let mut chase = chase("sell", true);
    let Action::Chase { size, .. } = &mut chase else {
        unreachable!()
    };
    *size = OrderSize::Usd { usd: 40_000. };
    let mut book = Book::new();
    book.positions = vec![position("BTCUSDT", PositionSide::Long, 1., 50_000.)];
    assert_eq!(refusal(&sell_all(true), &book), None);
    assert_eq!(refusal(&chase, &book), None);
    // The same order without reduce-only can open a short, so it keeps the cap.
    assert_eq!(refusal(&sell_all(false), &book), Some(Reason::OverSizeCap));
    book.enforced = false;
    assert_eq!(refusal(&sell_all(true), &book), Some(Reason::OverSizeCap));
    assert_eq!(refusal(&chase, &book), Some(Reason::OverSizeCap));
}

#[test]
fn a_reduce_only_order_over_the_cap_is_never_more_than_the_position() {
    let amount = |book: &Book| {
        let planned = plan(
            &sell("BTCUSDT", 100_000., true),
            &small(),
            &book.view("bybit"),
        );
        orders(&planned.unwrap())[0]["amount"].clone()
    };
    let mut book = Book::new();
    book.positions = vec![
        position("BTCUSDT", PositionSide::Short, 9., 50_000.),
        position("BTCUSDT", PositionSide::Long, 0.5, 50_000.),
    ];
    assert_eq!(amount(&book), 0.5, "a sell reduces the long");
    // An old size could be too small, so the venue alone holds the order to the position.
    book.positions_stale = true;
    assert_eq!(amount(&book), 2.);
}

#[test]
fn a_spot_sell_of_held_coins_goes_over_the_cap_and_one_of_more_does_not() {
    let mut book = Book {
        enforced: false,
        ..Book::new()
    };
    for market in &mut book.markets {
        market.is_spot = Some(true);
    }
    let coins = |free: f64| CurrencyBalance {
        currency: "BTC".into(),
        balance: Balance {
            free,
            total: 5.,
            ..Balance::default()
        },
    };
    // $50,000 is one BTC.
    let one = sell("BTCUSDT", 50_000., false);
    assert_eq!(
        refusal(&one, &book),
        Some(Reason::OverSizeCap),
        "none reported"
    );
    book.currencies = vec![coins(1.)];
    assert_eq!(refusal(&one, &book), None);
    book.currencies = vec![coins(0.9)];
    assert_eq!(refusal(&one, &book), Some(Reason::OverSizeCap));
    book.currencies = vec![coins(1.)];
    let buy = buy_usd("BTCUSDT", 50_000.);
    assert_eq!(refusal(&buy, &book), Some(Reason::OverSizeCap));

    // An out-of-date balance proves neither that the coins are held nor that they are not.
    book.currencies_current = false;
    for free in [1., 0.9] {
        book.currencies = vec![coins(free)];
        assert_eq!(refusal(&one, &book), Some(Reason::BalancesStale), "{free}");
    }
    assert_eq!(refusal(&buy, &book), Some(Reason::OverSizeCap));
    let within = sell("BTCUSDT", 50., false);
    assert_eq!(refusal(&within, &book), None, "within the cap");
}

#[test]
fn a_plan_records_what_let_it_over_the_cap_and_whether_it_was_cut() {
    use CapExempt::*;
    let mut book = Book::new();
    book.positions = vec![position("BTCUSDT", PositionSide::Long, 1., 50_000.)];
    let close = |usd: Option<f64>| {
        let mut close = json!({"kind":"close","target":{"kind":"symbol","symbol":"BTCUSDT"}});
        if let Some(usd) = usd {
            close["size"] = json!({"kind":"usd","usd":usd});
        }
        action(close)
    };
    let record = |action: &Action, book: &Book| {
        let cap = plan(action, &small(), &book.view("bybit")).unwrap().cap;
        (cap.exempt, cap.capped)
    };
    let reduce = |usd| sell("BTCUSDT", usd, true);
    // Within the cap nothing is exempt.
    assert_eq!(record(&reduce(50.), &book), (None, false));
    assert_eq!(record(&close(Some(50.)), &book), (None, false));

    let enforced = Some(ReduceOnlyEnforced);
    assert_eq!(record(&reduce(40_000.), &book), (enforced, false));
    assert_eq!(record(&reduce(100_000.), &book), (enforced, true));
    let mut chase = chase("sell", true);
    let Action::Chase { size, .. } = &mut chase else {
        unreachable!()
    };
    *size = OrderSize::Usd { usd: 100_000. };
    assert_eq!(record(&chase, &book), (enforced, true));
    let current = Some(CloseCurrentList);
    assert_eq!(record(&close(None), &book), (current, false));
    assert_eq!(record(&close(Some(1e6)), &book), (current, true));
    let longs = action(json!({"kind":"close","target":{"kind":"longs"}}));
    assert_eq!(record(&longs, &book), (current, false));
    book.positions_stale = true;
    assert_eq!(record(&close(None), &book), (Some(CloseEnforced), false));
    // Not compared with an old size, so not cut to it.
    assert_eq!(record(&reduce(100_000.), &book), (enforced, false));

    for market in &mut book.markets {
        market.is_spot = Some(true);
    }
    book.currencies = vec![CurrencyBalance {
        currency: "BTC".into(),
        balance: Balance {
            free: 1.,
            ..Balance::default()
        },
    }];
    let sale = sell("BTCUSDT", 50_000., false);
    assert_eq!(record(&sale, &book), (Some(SpotHeld), false));
}

/// Closing a long is measured at the bid; the last price must not let it through or stop it.
#[test]
fn a_close_on_an_out_of_date_list_is_measured_against_the_cap_at_the_bid() {
    let mut book = Book {
        enforced: false,
        positions_stale: true,
        ..Book::new()
    };
    book.positions = vec![position("BTCUSDT", PositionSide::Long, 0.002, 50_000.)];
    let close = action(json!({"kind":"close","target":{"kind":"all"}}));
    for (bid, last, refused) in [
        (49_000., 60_000., None),
        (60_000., 49_000., Some(Reason::PositionsStale)),
    ] {
        (book.tickers[0].bid, book.tickers[0].last) = (bid, last);
        assert_eq!(refusal(&close, &book), refused, "{bid} {last}");
    }
}

#[test]
fn a_cap_is_not_compared_with_a_notional_in_a_non_usd_quote() {
    let mut book = Book::new();
    let mut ethbtc = market("ETHBTC", 1., false);
    ethbtc.quote = "BTC".into();
    book.markets.push(ethbtc);
    book.tickers.push(ticker("ETHBTC", 0.05));
    let buy = action(json!({"kind":"order","side":"buy","symbol":"ETHBTC",
        "size":{"kind":"percent","percent":10,"scope":"balance","defaultScope":"balance"},
        "entry":{"kind":"market"},"reduceOnly":false,"postOnly":false}));
    book.positions = vec![position("ETHBTC", PositionSide::Short, 10., 0.05)];
    assert_eq!(refusal(&buy, &book), Some(Reason::SizeUnavailable));
    // A close needs no comparison.
    let close = action(json!({"kind":"close","target":{"kind":"shorts"}}));
    assert_eq!(refusal(&close, &book), None);
}

#[test]
fn a_limit_with_a_relative_stop_is_a_venue_valid_place_order() {
    let book = Book::new();
    let limit = action(json!({"kind":"order","side":"buy","symbol":"BTCUSDT.P",
        "size":{"kind":"usd","usd":100},
        "entry":{"kind":"limit","price":{"kind":"absolute","price":48210.5}},
        "reduceOnly":false,"postOnly":true,
        "stopLoss":{"kind":"relative","anchor":"last","offset":{"kind":"percent","percent":-1}}}));
    let planned = plan(&limit, &roomy(), &book.view("bybit")).unwrap();
    let order = &orders(&planned)[0];
    assert_eq!(order["type"], "limit");
    assert_eq!(order["price"], 48210.5);
    assert_eq!(order["timeInForce"], "PostOnly");
    assert_eq!(order["stopLoss"], 49500.);
    // $100 converts at the limit price, as `parseSizeAndConvertIfUsd` does with `price`.
    assert_eq!(order["amount"], 0.002);
    let typed: PlaceOrderOpts = serde_json::from_value(order.clone()).unwrap();
    assert_eq!(typed.symbol, "BTCUSDT");
}

#[test]
fn best_entry_rests_at_the_sides_best_price() {
    let book = Book::new();
    let best = action(
        json!({"kind":"order","side":"sell","symbol":"ETHUSDT","size":{"kind":"usd","usd":100},
        "entry":{"kind":"best"},"reduceOnly":false,"postOnly":false}),
    );
    let planned = plan(&best, &roomy(), &book.view("bybit")).unwrap();
    assert_eq!(orders(&planned)[0]["price"], 2500.5);
}

#[test]
fn close_longs_is_one_action_expanded_per_position_and_flat_is_a_no_op() {
    let mut book = Book::new();
    let longs = action(json!({"kind":"close","target":{"kind":"longs"}}));
    let flat = plan(&longs, &roomy(), &book.view("bybit")).unwrap();
    assert_eq!(flat.work, Work::Nothing);
    assert!(!flat.opening);
    assert_eq!(flat.symbol_input, None);

    book.positions = vec![
        position("BTCUSDT", PositionSide::Long, 0.01, 50_000.),
        position("ETHUSDT", PositionSide::Long, 0.4, 2_500.),
        position("BTCUSDT", PositionSide::Short, 0.02, 50_000.),
    ];
    let planned = plan(&longs, &roomy(), &book.view("bybit")).unwrap();
    let sent = orders(&planned);
    assert_eq!(sent.len(), 2);
    assert!(
        sent.iter()
            .all(|order| order["side"] == "sell" && order["reduceOnly"] == true)
    );
    assert_eq!(sent[1]["amount"], 0.4);

    // An allowlist limits every global close to the markets it names; with none of them
    // open there is nothing to close.
    let closed = |target: &str, symbols: &[&str]| {
        let limits = Limits {
            max_order_usd: roomy().max_order_usd,
            symbols: Some(symbols.iter().map(|&symbol| symbol.into()).collect()),
        };
        let close = action(json!({"kind":"close","target":{"kind":target}}));
        let planned = plan(&close, &limits, &book.view("bybit")).unwrap();
        match &planned.work {
            Work::Nothing => Vec::new(),
            _ => orders(&planned)
                .iter()
                .map(|order| {
                    let field = |name: &str| order[name].as_str().unwrap().to_owned();
                    (field("symbol"), field("side"))
                })
                .collect(),
        }
    };
    let leg = |symbol: &str, side: &str| (symbol.to_owned(), side.to_owned());
    assert_eq!(closed("longs", &["BTCUSDT"]), [leg("BTCUSDT", "sell")]);
    assert_eq!(closed("shorts", &["BTCUSDT"]), [leg("BTCUSDT", "buy")]);
    assert_eq!(closed("shorts", &["ETHUSDT"]), []);
    assert_eq!(
        closed("all", &["BTCUSDT"]),
        [leg("BTCUSDT", "sell"), leg("BTCUSDT", "buy")]
    );
    assert_eq!(closed("all", &["ETHUSDT"]), [leg("ETHUSDT", "sell")]);
    assert_eq!(closed("all", &["SOLUSDT"]), []);
}

#[test]
fn a_sized_symbol_close_needs_a_side_when_both_legs_are_open() {
    let mut book = Book::new();
    book.positions = vec![
        position("BTCUSDT", PositionSide::Long, 0.01, 50_000.),
        position("BTCUSDT", PositionSide::Short, 0.02, 50_000.),
    ];
    let half = action(
        json!({"kind":"close","target":{"kind":"symbol","symbol":"BTCUSDT"},
        "size":{"kind":"percent","percent":50,"scope":"position","defaultScope":"position"}}),
    );
    assert_eq!(
        plan(&half, &roomy(), &book.view("bybit"))
            .unwrap_err()
            .reason,
        Reason::AmbiguousClose
    );
    let short_half = action(
        json!({"kind":"close","target":{"kind":"symbol","symbol":"BTCUSDT","side":"short"},
        "size":{"kind":"percent","percent":50,"scope":"position","defaultScope":"position"}}),
    );
    let planned = plan(&short_half, &roomy(), &book.view("bybit")).unwrap();
    assert_eq!(
        orders(&planned)[0],
        json!({"symbol":"BTCUSDT","type":"market","side":"buy",
        "amount":0.01,"reduceOnly":true})
    );
    // A USD close is capped at the position (`capCloseAmount`).
    let all_usd = action(
        json!({"kind":"close","target":{"kind":"symbol","symbol":"BTCUSDT","side":"long"},
        "size":{"kind":"usd","usd":100000}}),
    );
    let capped = plan(&all_usd, &roomy(), &book.view("bybit")).unwrap();
    assert_eq!(orders(&capped)[0]["amount"], 0.01);
}

#[test]
fn a_store_still_loading_refuses_before_resolving() {
    let book = Book::new();
    let mut view = book.view("bybit");
    view.markets_loaded = false;
    assert_eq!(
        plan(&buy_usd("BTCUSDT", 100.), &roomy(), &view)
            .unwrap_err()
            .reason,
        Reason::NotLoaded
    );
    let mut view = book.view("bybit");
    view.positions_loaded = false;
    let longs = action(json!({"kind":"close","target":{"kind":"longs"}}));
    assert_eq!(
        plan(&longs, &roomy(), &view).unwrap_err().reason,
        Reason::NotLoaded
    );
}

#[test]
fn a_chase_start_is_sized_at_its_best_price_and_capped() {
    let book = Book::new();
    let chase = action(json!({"kind":"chase","side":"buy","symbol":"ETHUSDT",
        "size":{"kind":"usd","usd":100},"reduceOnly":false,"maxAttempts":20}));
    let planned = plan(&chase, &roomy(), &book.view("bybit")).unwrap();
    let Work::Chase(options) = &planned.work else {
        panic!("expected a chase")
    };
    assert_eq!(options["size"], 0.04);
    assert_eq!(options["symbol"], "ETHUSDT");
    let parsed: safe_cex_chaser::ChaserOptions = serde_json::from_value(options.clone()).unwrap();
    assert_eq!(parsed.max_attempts, 20.);
    assert!(planned.opening);
    let capped = Limits {
        max_order_usd: Some(50.),
        symbols: None,
    };
    assert_eq!(
        plan(&chase, &capped, &book.view("bybit"))
            .unwrap_err()
            .reason,
        Reason::OverSizeCap
    );
}

#[test]
fn receipts_carry_the_trigger_input_market_and_a_named_refusal() {
    let (dispatch, _) = verify(&signed(&dispatch_json(market_buy())), &key(), NOW).unwrap();
    let market = Resolved {
        symbol: "BTCUSDT".into(),
        step: crate::symbols::MatchStep::TradingView,
    };
    let receipt = Receipt {
        dispatch: &dispatch,
        symbol_input: Some("BYBIT:BTCUSDT.P"),
        market: Some(&market),
        choices: &[],
        cap: CapRecord::default(),
    };
    let stale = receipt.refused(Reason::RiskPolicyStale);
    assert_eq!(stale["outcome"], "refused");
    assert_eq!(stale["triggerId"], "trg_01");
    assert_eq!(stale["symbolInput"], "BYBIT:BTCUSDT.P");
    assert_eq!(stale["market"]["symbol"], "BTCUSDT");
    assert_eq!(stale["error"]["outcome"], "notSent");
    assert_eq!(stale["error"]["reason"], "riskPolicyStale");
    assert_eq!(stale["error"]["revision"], 3);

    let none = Receipt {
        dispatch: &dispatch,
        symbol_input: Some("DOGE"),
        market: None,
        choices: &[],
        cap: CapRecord::default(),
    }
    .refused(Reason::NoMarket);
    assert_eq!(none["market"], Value::Null);
    assert_eq!(none["error"]["reason"], "noMarket");
    assert_eq!(none["error"].get("choices"), None);

    let started = receipt.started("chase-7");
    assert_eq!(
        (&started["outcome"], &started["jobId"]),
        (&json!("started"), &json!("chase-7"))
    );

    let fields = receipt.audit_fields();
    assert_eq!(fields["capExempt"], Value::Null);
    assert_eq!(fields["capped"], false);
    let over = Receipt {
        cap: CapRecord {
            exempt: Some(CapExempt::ReduceOnlyEnforced),
            capped: true,
        },
        ..receipt
    }
    .audit_fields();
    assert_eq!(over["capExempt"], "reduceOnlyEnforced");
    assert_eq!(over["capped"], true);
    assert_eq!(fields["source"], "webhook");
    assert_eq!(fields["automationId"], "auto_01");
    assert_eq!(fields["symbolInput"], "BYBIT:BTCUSDT.P");
    assert_eq!(fields["market"]["step"], "tradingView");
}

#[test]
fn several_closes_are_applied_only_when_every_one_placed() {
    let (dispatch, _) = verify(&signed(&dispatch_json(market_buy())), &key(), NOW).unwrap();
    let receipt = Receipt {
        dispatch: &dispatch,
        symbol_input: None,
        market: None,
        choices: &[],
        cap: CapRecord::default(),
    };
    let placed = json!({"outcome":"placed","venueOrderId":"1","error":null});
    let not_sent = json!({"outcome":"refused","venueOrderId":null,
        "error":{"message":"no","outcome":"notSent"}});
    let unknown = json!({"outcome":"unknown","venueOrderId":null,
        "error":{"message":"maybe","outcome":"unknown"}});
    assert_eq!(
        receipt.closes(vec![placed.clone(), placed.clone()])["outcome"],
        "applied"
    );
    assert_eq!(receipt.closes(vec![not_sent.clone()])["outcome"], "refused");
    let mixed = receipt.closes(vec![placed, unknown]);
    assert_eq!(mixed["outcome"], "unknown");
    assert_eq!(mixed["error"]["message"], "maybe");
    assert_eq!(mixed["orders"][0]["venueOrderId"], "1");
    assert_eq!(receipt.nothing()["outcome"], "applied");
}

/// The DO's parse (`cli-core` `classifyOrderCommand`) over every TEAL-566 example, recorded by
/// `orderCommandAllowlist.dispatchFixture.test.ts`: each action is one this route runs.
#[test]
fn every_classified_teal_566_example_is_an_action_the_resident_runs() {
    let fixture: Value =
        serde_json::from_str(include_str!("../tests/data/automation-dispatch-v1.json")).unwrap();
    let examples = fixture["examples"].as_array().unwrap();
    assert!(examples.len() >= 20);
    let book = Book::new();
    for example in examples {
        let actions = example["actions"].as_array().unwrap();
        for value in actions {
            let parsed: Action = serde_json::from_value(value.clone())
                .unwrap_or_else(|e| panic!("{}: {e}", example["command"]));
            assert!(fingerprint(&intent(0), "bybit", value).is_ok());
            let planned = plan(&parsed, &roomy(), &book.view("bybit"));
            planned.unwrap_or_else(|e| panic!("{}: {:?}", example["command"], e.reason));
        }
    }
}

/// A fold route that answers every label with the price folded, and keeps each request.
fn acknowledging() -> (
    crate::farthest_brackets::Folder,
    std::sync::Arc<std::sync::Mutex<Vec<Value>>>,
) {
    let seen: std::sync::Arc<std::sync::Mutex<Vec<Value>>> = Default::default();
    let log = seen.clone();
    let transport: crate::farthest_brackets::Transport = std::sync::Arc::new(move |body, _| {
        let request: Value = serde_json::from_slice(&body).unwrap();
        let other = if request["side"] == "long" {
            "short"
        } else {
            "long"
        };
        let records: Vec<Value> = request["labels"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|label| {
                [
                    json!({"account": label, "symbol": request["symbol"], "side": request["side"],
                        "price": request["price"], "version": "1", "generation": "0"}),
                    json!({"account": label, "symbol": request["symbol"], "side": other,
                        "price": null, "version": "0", "generation": "0"}),
                ]
            })
            .collect();
        log.lock().unwrap().push(request);
        let answer = serde_json::to_vec(&json!({ "records": records })).unwrap();
        Box::pin(async move { Ok((200, answer)) })
    });
    (crate::farthest_brackets::Folder::new(transport), seen)
}

fn who() -> crate::audit::Who {
    crate::audit::Who {
        user: "user-1".into(),
        account: "Main".into(),
        venue: "binance".into(),
    }
}

fn stopped_buy() -> Work {
    Work::Orders(vec![
        json!({"symbol": "BTCUSDT", "type": "market", "side": "buy",
        "amount": 0.001, "stopLoss": 90_000.0}),
    ])
}

#[tokio::test]
async fn a_governed_opening_waits_for_every_labels_fold_under_the_routers_own_envelope() {
    let body = signed(&dispatch_json(market_buy()));
    let (dispatch, _) = verify(&body, &key(), NOW).unwrap();
    let labels = vec!["Main".to_owned(), "Phone".to_owned()];
    let (folder, seen) = acknowledging();
    let folded = fold_brackets(
        Some(&folder),
        &body,
        &dispatch,
        &labels,
        &stopped_buy(),
        &who(),
        NOW,
    )
    .await
    .unwrap()
    .expect("an opening asks");
    assert_eq!((folded.labels, folded.farthest), (2, Some(90_000.0)));
    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 1);
    // The route verifies the router's signature itself: the box forwards both unchanged.
    let sent: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(seen[0]["envelope"], sent["envelope"]);
    assert_eq!(seen[0]["signature"], sent["signature"]);
    assert_eq!(seen[0]["labels"], json!(["Main", "Phone"]));
    assert_eq!(seen[0]["price"], 90_000.0);
}

#[tokio::test]
async fn an_unacknowledged_fold_refuses_the_opening_not_sent() {
    let body = signed(&dispatch_json(market_buy()));
    let (dispatch, _) = verify(&body, &key(), NOW).unwrap();
    let labels = vec!["Main".to_owned()];
    let (who, stopped) = (who(), stopped_buy());
    let refused: crate::farthest_brackets::Transport =
        std::sync::Arc::new(|_, _| Box::pin(async { Ok((503, b"{}".to_vec())) }));
    let refusing = crate::farthest_brackets::Folder::new(refused);
    for folder in [None, Some(&refusing)] {
        let reason = fold_brackets(folder, &body, &dispatch, &labels, &stopped, &who, NOW)
            .await
            .unwrap_err();
        assert_eq!(reason, Reason::BracketUnacknowledged);
    }
    let (folder, seen) = acknowledging();
    // Past the envelope's expiry nothing is asked, and the refusal says so.
    let late = NOW + 5_000;
    let expired = fold_brackets(
        Some(&folder),
        &body,
        &dispatch,
        &labels,
        &stopped,
        &who,
        late,
    );
    assert_eq!(expired.await.unwrap_err(), Reason::Expired);
    // A stop the box cannot read refuses rather than going out unfolded.
    let unreadable = Work::Orders(vec![
        json!({"symbol": "BTCUSDT", "side": "buy", "amount": 1,
        "stopLoss": "90000"}),
    ]);
    let unread = fold_brackets(
        Some(&folder),
        &body,
        &dispatch,
        &labels,
        &unreadable,
        &who,
        NOW,
    );
    assert_eq!(unread.await.unwrap_err(), Reason::BracketUnacknowledged);
    assert!(seen.lock().unwrap().is_empty());

    let receipt = Receipt {
        dispatch: &dispatch,
        symbol_input: Some("BYBIT:BTCUSDT.P"),
        market: None,
        choices: &[],
        cap: CapRecord::default(),
    }
    .refused(Reason::BracketUnacknowledged);
    assert_eq!(receipt["outcome"], "refused");
    assert_eq!(receipt["error"]["outcome"], "notSent");
    assert_eq!(receipt["error"]["reason"], "bracketUnacknowledged");
}

#[tokio::test]
async fn an_opening_without_a_stop_reads_a_chase_refuses_and_a_close_asks_nothing() {
    let body = signed(&dispatch_json(market_buy()));
    let (dispatch, _) = verify(&body, &key(), NOW).unwrap();
    let labels = vec!["Main".to_owned()];
    let who = who();
    let (folder, seen) = acknowledging();
    let bare = Work::Orders(vec![
        json!({"symbol": "BTCUSDT", "side": "buy", "amount": 0.001}),
    ]);
    let read = fold_brackets(Some(&folder), &body, &dispatch, &labels, &bare, &who, NOW);
    assert_eq!(read.await.unwrap().unwrap().farthest, None);
    let requests = seen.lock().unwrap().clone();
    assert_eq!(requests.len(), 1);
    assert_eq!(
        (&requests[0]["side"], &requests[0]["price"]),
        (&json!("long"), &Value::Null)
    );
    // A governed chase start has no record to decide on: refused, not sent unread.
    let chase = Work::Chase(json!({"symbol": "BTCUSDT", "side": "sell", "size": 1,
        "reduceOnly": false}));
    let refused = fold_brackets(Some(&folder), &body, &dispatch, &labels, &chase, &who, NOW);
    assert_eq!(refused.await, Err(Reason::BracketUnacknowledged));
    let closing_chase = Work::Chase(json!({"symbol": "BTCUSDT", "side": "sell", "size": 1,
        "reduceOnly": true}));
    let close = Work::Orders(vec![
        json!({"symbol": "BTCUSDT", "side": "sell", "amount": 1,
        "reduceOnly": true}),
    ]);
    for work in [closing_chase, close, Work::Nothing] {
        // Even with no route configured: nothing opening is not a refusal.
        let none = fold_brackets(None, &body, &dispatch, &labels, &work, &who, NOW);
        assert_eq!(none.await, Ok(None));
    }
    assert_eq!(seen.lock().unwrap().len(), 1);
}

fn sell(symbol: &str, usd: f64, reduce_only: bool) -> Action {
    action(
        json!({"kind":"order","side":"sell","symbol":symbol,"size":{"kind":"usd","usd":usd},
        "entry":{"kind":"market"},"reduceOnly":reduce_only,"postOnly":false}),
    )
}

fn chase(side: &str, reduce_only: bool) -> Action {
    action(json!({"kind":"chase","side":side,"symbol":"BTCUSDT",
        "size":{"kind":"usd","usd":100},"reduceOnly":reduce_only,"maxAttempts":5}))
}

#[test]
fn an_order_or_chase_opens_unless_its_venue_enforces_reduce_only() {
    for (enforced, reduce_only, opening) in [
        (true, true, false),
        (false, true, true),
        (true, false, true),
        (false, false, true),
    ] {
        let book = Book {
            enforced,
            ..Book::new()
        };
        for action in [
            sell("BTCUSDT", 100., reduce_only),
            chase("sell", reduce_only),
        ] {
            let planned = plan(&action, &roomy(), &book.view("bybit")).unwrap();
            assert_eq!(
                planned.opening, opening,
                "{enforced} {reduce_only} {action:?}"
            );
        }
    }
    // A close is sized from the position the box just read.
    let mut book = Book {
        enforced: false,
        ..Book::new()
    };
    book.positions = vec![position("BTCUSDT", PositionSide::Long, 0.01, 50_000.)];
    let close = action(json!({"kind":"close","target":{"kind":"all"}}));
    let planned = plan(&close, &roomy(), &book.view("bybit")).unwrap();
    assert!(!planned.opening && planned.work != Work::Nothing);
}

#[test]
fn spot_is_judged_as_a_hand_placed_order_and_held_coins_can_be_sold() {
    let mut book = Book {
        enforced: false,
        ..Book::new()
    };
    for market in &mut book.markets {
        market.is_spot = Some(true);
    }
    let view = book.view("bybitspot");
    // Enforced risk covers no spot order, hand-placed or automated.
    for action in [sell("BTCUSDT", 100., false), buy_usd("BTCUSDT", 100.)] {
        assert!(!plan(&action, &roomy(), &view).unwrap().opening);
    }
    // Selling coins opens nothing, so it needs no cap; a buy does.
    assert!(plan(&sell("BTCUSDT", 100., false), &Limits::default(), &view).is_ok());
    let uncapped = plan(&buy_usd("BTCUSDT", 100.), &Limits::default(), &view);
    assert_eq!(uncapped.unwrap_err().reason, Reason::OverSizeCap);
}

#[test]
fn a_spot_buy_needs_a_cap_even_when_it_is_reduce_only() {
    for enforced in [false, true] {
        let mut book = Book {
            enforced,
            ..Book::new()
        };
        for market in &mut book.markets {
            market.is_spot = Some(true);
        }
        let view = book.view("bybitspot");
        let mut buy = market_buy();
        buy["symbol"] = "BTCUSDT".into();
        buy["reduceOnly"] = true.into();
        for buy in [action(buy), chase("buy", true)] {
            let uncapped = plan(&buy, &Limits::default(), &view).unwrap_err();
            assert_eq!(uncapped.reason, Reason::OverSizeCap);
            // With one it runs, outside enforced risk like every spot order.
            assert!(!plan(&buy, &roomy(), &view).unwrap().opening);
        }
    }
}

#[test]
fn an_opening_without_a_cap_is_refused_and_a_reduction_is_not() {
    let mut book = Book::new();
    book.positions = vec![position("BTCUSDT", PositionSide::Long, 0.01, 50_000.)];
    let none = Limits::default();
    for action in [buy_usd("BTCUSDT", 100.), chase("buy", false)] {
        let refused = plan(&action, &none, &book.view("bybit")).unwrap_err();
        assert_eq!(refused.reason, Reason::OverSizeCap);
    }
    let close = action(json!({"kind":"close","target":{"kind":"longs"}}));
    for action in [sell("BTCUSDT", 100., true), chase("sell", true), close] {
        assert!(plan(&action, &none, &book.view("bybit")).is_ok());
    }
}

#[test]
fn a_sell_is_capped_at_the_higher_of_its_limit_and_the_bid() {
    let limit = |side: &str, price: f64| {
        action(json!({"kind":"order","side":side,"symbol":"BTCUSDT",
            "size":{"kind":"usd","usd":100},"entry":{"kind":"limit","price":{"kind":"absolute","price":price}},
            "reduceOnly":false,"postOnly":false}))
    };
    let cap = Limits {
        max_order_usd: Some(150.),
        symbols: None,
    };
    let reason = |action: &Action, book: &Book| {
        plan(action, &cap, &book.view("bybit"))
            .err()
            .map(|refusal| refusal.reason)
    };
    let mut book = Book::new();
    // 100 USD at 25,000 is 0.004 BTC, worth about 200 at the bid.
    assert_eq!(
        reason(&limit("sell", 25_000.), &book),
        Some(Reason::OverSizeCap)
    );
    assert_eq!(reason(&limit("buy", 25_000.), &book), None);
    assert_eq!(reason(&limit("sell", 100_000.), &book), None);
    // Without a bid the last price counts; without either nothing is sent.
    book.tickers[0].bid = 0.;
    assert_eq!(
        reason(&limit("sell", 25_000.), &book),
        Some(Reason::OverSizeCap)
    );
    book.tickers[0].last = 0.;
    assert_eq!(
        reason(&limit("sell", 25_000.), &book),
        Some(Reason::SizeUnavailable)
    );
    book.tickers.clear();
    assert_eq!(
        reason(&limit("sell", 100_000.), &book),
        Some(Reason::SizeUnavailable)
    );
}

#[test]
fn an_action_with_a_field_this_box_does_not_know_is_an_invalid_envelope() {
    let limit = json!({"kind":"order","side":"buy","symbol":"BTCUSDT",
        "size":{"kind":"percent","percent":10,"scope":"balance","defaultScope":"balance"},
        "entry":{"kind":"limit","price":{"kind":"relative","anchor":"last","offset":{"kind":"percent","percent":-1}}},
        "reduceOnly":false,"postOnly":false,"stopLoss":{"kind":"absolute","price":40_000}});
    let close = json!({"kind":"close","target":{"kind":"symbol","symbol":"BTCUSDT"},"size":{"kind":"usd","usd":5}});
    let chase = json!({"kind":"chase","side":"buy","symbol":"BTCUSDT","size":{"kind":"usd","usd":5},
        "reduceOnly":false,"maxAttempts":5});
    let all = json!({"kind":"close","target":{"kind":"all"}});
    let check = |action: Value| verify(&signed(&dispatch_json(action)), &key(), NOW).err();
    for (action, places) in [
        (
            limit,
            vec![
                "",
                "/size",
                "/entry",
                "/entry/price",
                "/entry/price/offset",
                "/stopLoss",
            ],
        ),
        (market_buy(), vec!["", "/size", "/entry"]),
        (close, vec!["", "/target", "/size"]),
        (all, vec!["", "/target"]),
        (chase, vec!["", "/size"]),
    ] {
        assert_eq!(check(action.clone()), None, "{action}");
        for place in places {
            let mut extra = action.clone();
            extra.pointer_mut(place).unwrap()["later"] = json!(1);
            assert_eq!(
                check(extra),
                Some(Reason::InvalidEnvelope),
                "{action} {place}"
            );
        }
    }
}

#[tokio::test]
async fn an_out_of_date_list_is_read_again_once_before_the_close_is_refused() {
    let stale = || Refusal {
        reason: Reason::PositionsStale,
        symbol_input: None,
        market: None,
        choices: Vec::new(),
    };
    let closed = || Plan {
        symbol_input: None,
        market: None,
        opening: false,
        work: Work::Nothing,
        cap: CapRecord::default(),
    };
    let other = || Refusal {
        reason: Reason::NoMarket,
        ..stale()
    };
    let balances = || Refusal {
        reason: Reason::BalancesStale,
        ..stale()
    };
    let unpriced = || Refusal {
        reason: Reason::SizeUnavailable,
        ..stale()
    };
    let fenced = || Refusal {
        reason: Reason::Fenced,
        ..stale()
    };
    // What each plan answers, what a read in between is for and how it ends, and the result.
    let (positions, coins) = (Some(Reason::PositionsStale), Some(Reason::BalancesStale));
    let price = Some(Reason::SizeUnavailable);
    for (first, second, asked, reread, result) in [
        (Ok(closed()), Err(other()), None, Ok(()), Ok(closed())),
        (Err(other()), Ok(closed()), None, Ok(()), Err(other())),
        (Err(stale()), Ok(closed()), positions, Ok(()), Ok(closed())),
        (Err(stale()), Err(stale()), positions, Ok(()), Err(stale())),
        (Err(balances()), Ok(closed()), coins, Ok(()), Ok(closed())),
        (
            Err(balances()),
            Err(balances()),
            coins,
            Ok(()),
            Err(balances()),
        ),
        (Err(unpriced()), Ok(closed()), price, Ok(()), Ok(closed())),
        (
            Err(unpriced()),
            Err(unpriced()),
            price,
            Ok(()),
            Err(unpriced()),
        ),
        // The fence is the reason, not the list it kept from being read.
        (
            Err(stale()),
            Ok(closed()),
            positions,
            Err(Reason::Fenced),
            Err(fenced()),
        ),
    ] {
        let read = std::cell::Cell::new(None);
        let answers = std::cell::RefCell::new(vec![second, first]);
        let planned = plan_current(
            || std::future::ready(Ok(answers.borrow_mut().pop().unwrap())),
            |stale| {
                assert_eq!(read.replace(Some(stale.reason)), None, "once");
                std::future::ready(reread)
            },
        )
        .await;
        assert_eq!(planned, Ok(result));
        assert_eq!(read.get(), asked);
    }
}

fn synthetic_account(
    registry: &crate::accounts::Registry,
) -> std::sync::Arc<crate::accounts::Account> {
    let init = crate::envelope::InitPayload {
        account_name: "main".into(),
        exchange_name: "bybit".into(),
        key: "synthetic-key".into(),
        ..Default::default()
    };
    crate::accounts::testing::trading_account(registry, "A", &init)
}

/// Lets the box act for account "A" for the next second.
fn grant_lease(registry: &crate::accounts::Registry) {
    let now = crate::accounts::now_ms();
    registry
        .router_leases
        .accept(&crate::router_lease::Heartbeat {
            r#box: "01".into(),
            issued_at: now,
            users: vec![crate::router_lease::Assertion {
                user_id: "A".into(),
                owner_epoch: 1,
                sequence: 1,
                not_after: now + 1_000,
            }],
        })
        .unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_read_that_brings_nothing_logs_why_and_only_a_fence_is_the_reason() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let registry = std::sync::Arc::into_inner(crate::accounts::tests::registry())
                .unwrap()
                .with_router_lease(crate::router_lease::Config {
                    box_id: Some("01".into()),
                    enforce: true,
                    ..Default::default()
                });
            grant_lease(&registry);
            let account = synthetic_account(&registry);
            let capture = crate::state::log_capture::capture();
            // The algo host's answer comes back with the venue's own refusal: this one reads none.
            let refused = reread(&account, Reason::PositionsStale).await;
            // The lease runs on the paused clock, so the unanswered wait below outlives it.
            let fenced = reread(&account, Reason::BalancesStale).await;
            let dropped = reread(&account, Reason::PositionsStale).await;
            assert_eq!(refused, Ok(()), "the next plan judges the store as it is");
            assert_eq!(
                (fenced, dropped),
                (Err(Reason::Fenced), Err(Reason::Fenced))
            );

            let unleased = crate::accounts::tests::registry();
            let account = synthetic_account(&unleased);
            assert_eq!(reread(&account, Reason::BalancesStale).await, Ok(()));
            let lines = capture.finish();
            let logged: Vec<_> = lines
                .iter()
                .filter_map(|line| line.split_once("automation re-read for "))
                .map(|(_, cause)| cause)
                .collect();
            let causes = [
                "positionsStale failed: This action is not supported on this venue",
                "balancesStale failed: the box no longer holds this account's lease",
                "positionsStale failed: the box no longer holds this account's lease",
                "balancesStale failed: no answer within 5 s",
            ];
            assert_eq!(logged.len(), causes.len(), "{lines:?}");
            for (logged, cause) in logged.iter().zip(causes) {
                assert!(logged.starts_with(cause), "{logged}");
            }
        })
        .await;
}
