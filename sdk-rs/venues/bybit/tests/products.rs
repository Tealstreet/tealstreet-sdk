//! Combined Bybit products use native V5 categories on one account connection.
mod support;
use safe_cex_engine::model::{
    OptionChainQuery, OptionRight, OrderSide, OrderType, PlaceOrderOpts, ProductKind,
};
use safe_cex_engine::{Command, Event, Query};
use safe_cex_venue_bybit::Variant;
use support::Harness;
use support::Options;

const EMPTY: &str = r#"{"retCode":0,"retMsg":"OK","result":{"list":[],"nextPageCursor":""}}"#;
const OPTION: &str = "BTC-25DEC26-100000-C-USDT";
const OPTIONS: &str = r#"{"retCode":0,"retMsg":"OK","result":{"list":[{"symbol":"BTC-25DEC26-100000-C-USDT","status":"Trading","baseCoin":"BTC","quoteCoin":"USDT","settleCoin":"USDT","optionsType":"Call","deliveryTime":"1798185600000","lotSizeFilter":{"qtyStep":"0.01","minOrderQty":"0.01","maxOrderQty":"100"},"priceFilter":{"tickSize":"5","minPrice":"5"}},{"symbol":"ETH-25DEC26-3000-P-USDT","status":"Trading","baseCoin":"ETH","quoteCoin":"USDT","settleCoin":"USDT","optionsType":"Put","deliveryTime":"1798185600000","lotSizeFilter":{"qtyStep":"0.1","minOrderQty":"0.1","maxOrderQty":"100"},"priceFilter":{"tickSize":"0.5","minPrice":"0.5"}}],"nextPageCursor":""}}"#;
const QUOTE: &str = r#"{"retCode":0,"retMsg":"OK","result":{"list":[{"symbol":"BTC-25DEC26-100000-C-USDT","bid1Price":"1000","bid1Size":"1.5","ask1Price":"1010","ask1Size":"2","markPrice":"1005","indexPrice":"98950","lastPrice":"1000","markIv":"0.5","bid1Iv":"0.49","ask1Iv":"0","underlyingPrice":"99000","openInterest":"12","volume24h":"3","turnover24h":"297000","change24h":"-0.05","delta":"0.4","gamma":"0.01","vega":"12","theta":"-8"}]}}"#;

#[test]
fn unified_inverse_public_pnl_uses_mark_and_preserves_coin_pnl() {
    let mut h = ready(true);
    h.message("/private", r#"{"topic":"position","data":[{"category":"inverse","symbol":"BTCUSD","positionIdx":0,"side":"Buy","size":"1000","avgPrice":"49000","markPrice":"50000","positionValue":"0.02","leverage":"10","unrealisedPnl":"-0.002"}]}"#);
    let mut tickers = h.engine.store().tickers().to_vec();
    let ticker = tickers.iter_mut().find(|t| t.symbol == "BTCUSD").unwrap();
    ticker.mark = 60_000.0;
    ticker.last = 90_000.0;
    h.engine.store_mut().set_tickers(tickers);
    let store = h.engine.store();
    let index = store
        .positions()
        .iter()
        .position(|p| p.symbol == "BTCUSD")
        .unwrap();
    assert_eq!(store.public_unrealized_pnl(index), Some(-120.0));
    assert_eq!(store.public_positions()[index].unrealized_pnl, -120.0);
    assert_eq!(
        store.position_output_extras(index).unwrap()[1],
        Some(-0.002)
    );
}

#[test]
fn after_failure_option_rejection_keeps_the_later_option() {
    // TS catches special-order refusal: reference/bybit/bybit.exchange.ts:2969-2985.
    // KNOWN-ISSUE: see ~/agent-reports/known-issues-for-sam.txt row: bybit | regular Linear/Inverse create-batch runtime continuation and fallback
    let mut h = ready(true);
    let mut first = order(OPTION, 0.1);
    first.client_order_id = Some("refused-option".into());
    let mut second = order(OPTION, 0.1);
    second.client_order_id = Some("later-option".into());
    h.command(Command::PlaceOrders {
        command: 170,
        orders: vec![first, second],
    });
    let first = h.take("/v5/order/create");
    assert!(first.body.as_deref().unwrap().contains("refused-option"));
    h.reply(
        first.id,
        200,
        r#"{"retCode":110007,"retMsg":"option refused"}"#,
    );
    let second = h.take("/v5/order/create");
    assert!(second.body.as_deref().unwrap().contains("later-option"));
    h.reply(
        second.id,
        200,
        r#"{"retCode":0,"result":{"orderId":"accepted-option","orderLinkId":"later-option"}}"#,
    );
    assert!(!h.has_request("/v5/order/create"));
    assert!(h.result(170).is_some());
    let elements = h
        .notices
        .iter()
        .find_map(|notice| match notice {
            safe_cex_engine::Notice::CommandFailed {
                command: 170,
                error,
            } => error.elements.as_ref(),
            _ => None,
        })
        .expect("option outcomes after continuation");
    use safe_cex_engine::write_plan::ElementResult;
    assert_eq!(elements.len(), 2);
    assert!(matches!(
        elements[0].result,
        ElementResult::NotSent { error: Some(_) }
    ));
    assert!(
        matches!(&elements[1].result, ElementResult::Placed { order_ids } if order_ids == &["accepted-option"])
    );
}

#[test]
fn option_seed_envelope_limit_preserves_reset_headers_and_retries_after_reset() {
    let mut h = Harness::started(options(false));
    respond(&mut h, "instruments-info", "option", None, OPTIONS);
    let index = h
        .requests
        .iter()
        .position(|r| r.url.contains("tickers") && r.url.contains("baseCoin=BTC"))
        .unwrap();
    let request = h.requests.remove(index);
    let headers = format!(
        "X-Bapi-Limit-Reset-Timestamp: {}",
        h.engine.signing_clock(h.now).0 + 60_000.0
    );
    h.event(Event::HttpResponse {
        request: request.id,
        response: safe_cex_engine::Response {
            status: 200,
            headers: &headers,
            body: r#"{"retCode":10006,"retMsg":"Too many visits!","result":{}}"#,
        },
    });
    h.advance(59_999.0);
    assert!(
        !h.requests
            .iter()
            .any(|r| r.url.contains("baseCoin=BTC") && r.url.contains("tickers"))
    );
    h.advance(1.0);
    respond(&mut h, "tickers", "option", Some("baseCoin=BTC"), QUOTE);
}

fn inverse_instruments() -> String {
    support::INSTRUMENTS
        .replace("BTCUSDT", "BTCUSD")
        .replace("ETHUSDT", "ETHUSD")
        .replace("LinearPerpetual", "InversePerpetual")
        .replace("\"USDT\"", "\"USD\"")
        .replace("1190.000", "10000")
        .replace("0.001", "1")
}

fn options(private: bool) -> Options {
    Options {
        enable_inverse_markets: true,
        enable_option_markets: true,
        public_data_only: !private,
        key: private.then(|| "key".into()),
        secret: private.then(|| "secret".into()),
        ..Options::default()
    }
}

fn respond(h: &mut Harness, path: &str, category: &str, extra: Option<&str>, body: &str) {
    let index = h
        .requests
        .iter()
        .position(|request| {
            request.url.contains(path)
                && request.url.contains(&format!("category={category}"))
                && extra.is_none_or(|extra| request.url.contains(extra))
        })
        .unwrap_or_else(|| panic!("missing {path} {category} {extra:?}: {:?}", h.paths()));
    let request = h.requests.remove(index);
    h.reply(request.id, 200, body);
}

fn ready(private: bool) -> Harness {
    ready_with(private, OPTIONS)
}

fn ready_with(private: bool, option_catalogue: &str) -> Harness {
    let mut h = Harness::started(options(private));
    if private {
        h.respond("/v5/account/info", 200, support::ACCOUNT_INFO);
    }
    for category in ["linear", "inverse"] {
        respond(
            &mut h,
            "instruments-info",
            category,
            Some("status=PreLaunch"),
            EMPTY,
        );
        if private {
            respond(&mut h, "fee-rate", category, None, EMPTY);
        }
    }
    respond(&mut h, "instruments-info", "option", None, option_catalogue);
    respond(
        &mut h,
        "instruments-info",
        "inverse",
        None,
        &inverse_instruments(),
    );
    assert!(!h.engine.store().loaded().markets);
    let linear = support::INSTRUMENTS.replace(
        "\"symbolType\":\"\"",
        "\"symbolType\":\"xstock\",\"marketRegion\":\"US\",\"underlyingTicker\":\"BTC\"",
    );
    respond(&mut h, "instruments-info", "linear", None, &linear);
    assert!(h.engine.store().loaded().markets);
    assert_eq!(
        h.engine.store().markets().len(),
        4 + option_catalogue.matches("\"optionsType\"").count()
    );
    respond(&mut h, "tickers", "option", Some("baseCoin=ETH"), EMPTY);
    respond(
        &mut h,
        "tickers",
        "inverse",
        None,
        &support::TICKERS
            .replace("BTCUSDT", "BTCUSD")
            .replace("ETHUSDT", "ETHUSD"),
    );
    respond(&mut h, "tickers", "linear", None, support::TICKERS);
    assert!(!h.engine.store().loaded().tickers);
    respond(&mut h, "tickers", "option", Some("baseCoin=BTC"), QUOTE);
    assert!(h.engine.store().loaded().tickers);
    for category in ["linear", "inverse", "option"] {
        let socket = h.socket(&format!("public/{category}")).unwrap();
        h.event(Event::WsOpened { socket });
    }
    if private {
        assert_eq!(
            h.sockets
                .iter()
                .filter(|(_, url)| url.ends_with("/private"))
                .count(),
            1
        );
        let socket = h.socket("/private").unwrap();
        h.event(Event::WsOpened { socket });
        h.message("/private", r#"{"op":"auth","success":true}"#);
        h.message("/private", r#"{"op":"subscribe","success":true}"#);
    }
    h
}

fn order(symbol: &str, amount: f64) -> PlaceOrderOpts {
    PlaceOrderOpts {
        symbol: symbol.into(),
        kind: OrderType::Limit,
        side: OrderSide::Buy,
        amount,
        price: Some(1000.0),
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
    }
}

#[test]
fn discovery_is_atomic_across_categories_and_preserves_classification_and_option_terms() {
    let h = ready(false);
    let store = h.engine.store();
    let by_symbol = |symbol: &str| {
        store
            .instrument_classifications()
            .unwrap()
            .iter()
            .find(|row| store.markets()[row.market as usize].symbol == symbol)
            .unwrap()
    };
    assert_eq!(by_symbol("BTCUSDT").symbol_type.as_deref(), Some("xstock"));
    assert_eq!(by_symbol("BTCUSDT").market_region.as_deref(), Some("US"));
    assert_eq!(by_symbol("BTCUSD").symbol_type.as_deref(), Some(""));
    let product = store
        .derivative_products()
        .unwrap()
        .iter()
        .find(|row| store.markets()[row.market as usize].symbol == OPTION)
        .unwrap();
    assert_eq!(product.kind, ProductKind::Call);
    assert_eq!(product.strike, Some(100000.0));
    assert_eq!(product.settlement_asset.as_deref(), Some("USDT"));
    assert_eq!(product.chain.as_deref(), Some("BTCUSDT"));
    assert_eq!(product.index.as_deref(), Some("BTCUSDT"));
    assert_eq!(product.settlement_price, None);
    assert_eq!(store.market(OPTION).unwrap().limits.leverage.max, 1.0);
    assert_eq!(store.market(OPTION).unwrap().is_inverse, Some(false));
    assert!(
        store
            .derivative_products()
            .unwrap()
            .iter()
            .filter(|row| row.kind == ProductKind::Future)
            .all(|row| row.chain.is_none() && row.index.is_none())
    );
    assert_eq!(store.market("BTCUSD").unwrap().is_inverse, Some(true));
    assert!(
        h.sent_on("public/option")
            .iter()
            .all(|message| !message.contains("BTCUSDT"))
    );
    assert!(
        h.sent_on("public/linear")
            .iter()
            .all(|message| !message.contains(OPTION))
    );
}

#[test]
fn native_options_chain_expiries_greeks_and_iv_order_keep_their_wire_contract() {
    let mut h = ready(true);
    h.command(Command::FetchOptionChain {
        command: 51,
        query: OptionChainQuery {
            underlying: "BTC".into(),
            chain: None,
            expiry: None,
            right: Some(OptionRight::Call),
            strike_min: Some(90000.0),
            strike_max: Some(110000.0),
        },
    });
    respond(&mut h, "tickers", "option", Some("baseCoin=BTC"), QUOTE);
    let chain: Vec<serde_json::Value> =
        serde_json::from_str(h.result(51).unwrap().as_ref().unwrap()).unwrap();
    assert_eq!(chain.len(), 1);
    assert_eq!(chain[0]["market"]["option"]["right"], "call");
    assert_eq!(chain[0]["market"]["option"]["chain"], "BTCUSDT");
    assert_eq!(chain[0]["market"]["option"]["index"], "BTCUSDT");
    assert!(chain[0]["market"]["option"]["settlementPrice"].is_null());
    assert_eq!(chain[0]["market"]["isInverse"], false);
    // A chain row is a market and an ordinary ticker carrying `option`.
    assert!(chain[0].get("quote").is_none());
    assert_eq!(
        chain[0]["ticker"],
        serde_json::json!({
            "id":"BTC-25DEC26-100000-C-USDT", "symbol":"BTC-25DEC26-100000-C-USDT",
            "bid":1000.0, "ask":1010.0, "last":1000.0, "mark":1005.0, "index":98950.0,
            "percentage":-5.0, "openInterest":12.0, "fundingRate":0.0, "fundingTime":0.0,
            "volume":3.0, "quoteVolume":297000.0,
            "option":{
                // Bybit's "0" ask IV is no quote, never a zero volatility.
                "markIv":0.5, "bidIv":0.49, "askIv":null, "bidSize":1.5, "askSize":2.0,
                "underlyingPrice":99000.0, "forwardPrice":null, "minPrice":null, "maxPrice":null,
                "greeks":{"delta":0.4, "gamma":0.01, "vega":12.0, "theta":-8.0, "rho":null,
                    "convention":"bsQuote",
                    "units":"Black-Scholes per 1 unit of the underlying, in the premium asset: vega per 1 vol point, theta per calendar day"}
            }
        })
    );
    h.command(Command::FetchOptionChains { command: 52 });
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(h.result(52).unwrap().as_ref().unwrap()).unwrap(),
        serde_json::json!([
            {"chain":"BTCUSDT","underlying":"BTC","index":"BTCUSDT","premiumAsset":"USDT","settleAsset":"USDT","expiries":[1798185600000.0]},
            {"chain":"ETHUSDT","underlying":"ETH","index":"ETHUSDT","premiumAsset":"USDT","settleAsset":"USDT","expiries":[1798185600000.0]},
        ])
    );
    h.command(Command::FetchAccountGreeks { command: 53 });
    let request = h.take("/v5/asset/coin-greeks");
    assert!(Harness::header(&request, "X-BAPI-SIGN").is_some());
    h.reply(request.id, 200, r#"{"retCode":0,"result":{"list":[{"baseCoin":"BTC","totalDelta":"1","totalGamma":"2","totalVega":"3","totalTheta":"-4"}]}}"#);
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(h.result(53).unwrap().as_ref().unwrap()).unwrap(),
        serde_json::json!([{"underlying":"BTC", "delta":1.0, "gamma":2.0, "vega":3.0, "theta":-4.0,
            "rho":null, "convention":"unmeasured",
            "units":"As /v5/asset/coin-greeks reports them; scale not measured"}])
    );
    let mut opts = order(OPTION, 0.12);
    opts.price = None;
    opts.implied_volatility = Some(0.6);
    opts.client_order_id = Some("option-caller".into());
    h.command(Command::PlaceOrders {
        command: 54,
        orders: vec![opts],
    });
    let request = h.take("/v5/order/create");
    let body = request.body.unwrap();
    assert!(body.contains("\"category\":\"option\""));
    assert!(body.contains("\"orderIv\":\"0.6\""));
    assert!(!body.contains("\"price\""));
    assert!(!body.contains("positionIdx"));
    assert!(body.contains("option-caller"));
    h.reply(
        request.id,
        200,
        r#"{"retCode":0,"result":{"orderId":"option-order"}}"#,
    );
    assert_eq!(
        h.result(54).unwrap().as_ref().unwrap(),
        "[\"option-order\"]"
    );
}

#[test]
fn malformed_option_stream_greeks_preserve_proven_position_and_frame_values() {
    let mut h = ready(true);
    let row = r#"{"category":"option","symbol":"BTC-25DEC26-100000-C-USDT","side":"Buy","size":"0.2","avgPrice":"1000","positionValue":"200","unrealisedPnl":"3","delta":"0.4","gamma":"0.01","vega":"12","theta":"-8"}"#;
    let message = |row: &str| format!(r#"{{"topic":"position","data":[{row}]}}"#);
    h.message("/private", &message(row));
    let positions = h.engine.store().positions().to_vec();
    let greeks = h.engine.store().position_options().unwrap().to_vec();
    assert_eq!(positions.len(), 1);
    assert_eq!(greeks.len(), 1);
    for (field, original) in [
        ("delta", "0.4"),
        ("gamma", "0.01"),
        ("vega", "12"),
        ("theta", "-8"),
    ] {
        for invalid in ["bad", "NaN", "inf"] {
            let malformed = row
                .replace(
                    &format!(r#""{field}":"{original}""#),
                    &format!(r#""{field}":"{invalid}""#),
                )
                .replace(r#""size":"0.2""#, r#""size":"0.3""#);
            h.message("/private", &message(&malformed));
            assert_eq!(h.engine.store().positions(), positions, "{field}={invalid}");
            assert_eq!(h.engine.store().position_options().unwrap(), greeks);
            let frame = h.engine.snapshot_frame(h.now);
            let section = safe_cex_engine::wire::sections(frame)
                .find(|(kind, _)| *kind == safe_cex_engine::wire::section::POSITION_GREEKS)
                .unwrap()
                .1;
            assert_eq!(u32::from_le_bytes(section[..4].try_into().unwrap()), 1);
            let positions = safe_cex_engine::wire::sections(frame)
                .find(|(kind, _)| *kind == safe_cex_engine::wire::section::POSITIONS)
                .unwrap()
                .1;
            // Revision 2: count/market/enums/padding + eleven f64 columns,
            // followed by its exact ID, matching the Greek metadata reference.
            assert_eq!(&positions[104..108], &section[4..8]);
            let values: [f64; 4] = std::array::from_fn(|index| {
                let at = 16 + index * 8;
                f64::from_le_bytes(section[at..at + 8].try_into().unwrap())
            });
            assert_eq!(values, [0.4, 0.01, 12.0, -8.0]);
        }
    }
    // An empty greek is unpublished: unknown, never zero.
    h.message(
        "/private",
        &message(&row.replace(r#""gamma":"0.01""#, r#""gamma":"""#)),
    );
    assert_eq!(
        h.engine.store().position_options().unwrap()[0]
            .greeks
            .as_ref()
            .unwrap()
            .gamma,
        None
    );
    h.message("/private", &message(row));
    assert_eq!(h.engine.store().position_options().unwrap(), greeks);
}

/// Each position's frame notional, in store order; NaN is unknown.
fn frame_notionals(h: &mut Harness) -> Vec<f64> {
    let frame = h.engine.snapshot_frame(h.now);
    let (_, positions) = safe_cex_engine::wire::sections(frame)
        .find(|(kind, _)| *kind == safe_cex_engine::wire::section::POSITIONS)
        .unwrap();
    let count = u32::from_le_bytes(positions[..4].try_into().unwrap()) as usize;
    // Revision 2: count, markets, enums, padding, then entry price and notional columns.
    let notional = (4 + count * 8).next_multiple_of(8) + count * 8;
    (0..count)
        .map(|i| {
            let at = notional + i * 8;
            f64::from_le_bytes(positions[at..at + 8].try_into().unwrap())
        })
        .collect()
}

#[test]
fn option_positions_carry_premium_value_margin_and_settlement_and_unknown_is_never_zero() {
    let mut h = ready(true);
    let message = |row: &str| format!(r#"{{"topic":"position","data":[{row}]}}"#);
    // A short call: valued at its own premium mark, with venue margin and no liquidation price.
    let short = r#"{"category":"option","symbol":"BTC-25DEC26-100000-C-USDT","side":"Sell","size":"0.2","avgPrice":"1000","markPrice":"1250","positionValue":"250","positionIM":"","positionMM":"1500","unrealisedPnl":"-50","liqPrice":"","delta":"-0.08","gamma":"-0.002","vega":"-2.4","theta":"1.6"}"#;
    h.message("/private", &message(short));
    let position = h.engine.store().positions()[0].clone();
    assert_eq!(
        position.notional,
        0.2 * 1250.0,
        "premium value, not exposure"
    );
    assert_eq!(position.leverage, 1.0);
    assert_eq!(
        position.liquidation_price, 0.0,
        "unpublished, written as null"
    );
    let option = h.engine.store().position_options().unwrap()[0].clone();
    assert_eq!(option.position_id, position.id);
    assert_eq!(option.maintenance_margin, Some(1500.0));
    assert_eq!(option.mark_iv, None, "Bybit publishes no position IV");
    assert_eq!(option.mark, Some(1250.0));
    assert_eq!(option.settlement, None, "live");
    assert_eq!(option.greeks.as_ref().unwrap().delta, Some(-0.08));
    assert_eq!(frame_notionals(&mut h), [250.0]);

    // No mark: the value is unknown, never zero, while a published "0" margin is a real zero.
    let unmarked = short
        .replace(r#""markPrice":"1250","#, "")
        .replace(r#""positionMM":"1500""#, r#""positionMM":"0""#);
    h.message("/private", &message(&unmarked));
    let option = h.engine.store().position_options().unwrap()[0].clone();
    assert_eq!(option.mark, None);
    assert_eq!(option.maintenance_margin, Some(0.0));
    let notionals = frame_notionals(&mut h);
    assert!(
        notionals[0].is_nan(),
        "unknown premium value: {notionals:?}"
    );
    // An empty margin is unpublished.
    h.message(
        "/private",
        &message(&short.replace(r#""positionMM":"1500""#, r#""positionMM":"""#)),
    );
    assert_eq!(
        h.engine.store().position_options().unwrap()[0].maintenance_margin,
        None
    );

    // Past its delivery time the position is awaiting settlement until Bybit removes it.
    // The listing's delivery time moves to the harness clock rather than the clock years on.
    let store = h.engine.store_mut();
    let mut products = store.derivative_products().unwrap().to_vec();
    let market = store.market_index(OPTION).unwrap();
    for product in products.iter_mut().filter(|p| p.market == market) {
        assert_eq!(product.expiry, Some(1_798_185_600_000.0));
        product.expiry = Some(h.now);
    }
    store.set_derivative_products(products);
    h.message("/private", &message(short));
    let settlement = h.engine.store().position_options().unwrap()[0]
        .settlement
        .clone()
        .expect("expired");
    assert_eq!(
        settlement.status,
        safe_cex_engine::model::OptionSettlementStatus::Pending
    );
    assert_eq!(settlement.price, None);
}

#[test]
fn category_snapshots_and_private_rows_preserve_siblings_and_native_inverse_sizing() {
    let mut h = ready(true);
    for category in ["option", "inverse", "linear"] {
        while h.requests.iter().any(|request| {
            request.url.contains("order/realtime")
                && request.url.contains(&format!("category={category}"))
        }) {
            respond(&mut h, "order/realtime", category, None, EMPTY);
        }
        while h.requests.iter().any(|request| {
            request.url.contains("position/list")
                && request.url.contains(&format!("category={category}"))
        }) {
            respond(&mut h, "position/list", category, None, EMPTY);
        }
    }
    assert!(h.engine.store().loaded().orders);
    assert!(h.engine.store().loaded().positions);
    h.message("/private", r#"{"topic":"position","data":[{"category":"linear","symbol":"BTCUSDT","side":"Buy","size":"1","avgPrice":"50000","positionValue":"50000","unrealisedPnl":"2","leverage":"10","positionIdx":0},{"category":"inverse","symbol":"BTCUSD","side":"Buy","size":"1000","avgPrice":"50000","unrealisedPnl":"0.01","leverage":"10","positionIdx":0},{"category":"option","symbol":"BTC-25DEC26-100000-C-USDT","side":"Buy","size":"0.2","avgPrice":"1000","positionValue":"200","unrealisedPnl":"3","delta":"0.4","gamma":"0.01","vega":"12","theta":"-8"}]}"#);
    assert_eq!(h.engine.store().positions().len(), 3);
    let inverse = h
        .engine
        .store()
        .positions()
        .iter()
        .find(|row| row.symbol == "BTCUSD")
        .unwrap();
    assert_eq!(inverse.notional, 1000.0);
    assert!((inverse.contracts - 0.01500002).abs() < 0.000001);
    let greek = &h.engine.store().position_options().unwrap()[0];
    assert_eq!(greek.greeks.as_ref().unwrap().delta, Some(0.4));
    assert_eq!(
        greek.greeks.as_ref().unwrap().convention,
        safe_cex_engine::model::GreekConvention::Unmeasured,
        "position totals are not the measured per-unit figures"
    );
    let opts = order("BTCUSD", 42.6);
    h.command(Command::PlaceOrders {
        command: 71,
        orders: vec![opts],
    });
    let request = h.take("/v5/order/create-batch");
    let body = request.body.unwrap();
    assert!(body.contains("\"category\":\"inverse\""));
    assert!(body.contains("\"qty\":\"43\""));
}

#[test]
fn product_toggles_are_disabled_on_demo_and_standalone_variants() {
    for variant in [Variant::Demo, Variant::Inverse, Variant::Spot] {
        let mut opts = options(false);
        opts.variant = variant;
        let h = Harness::started(opts);
        assert!(
            h.requests
                .iter()
                .all(|request| !request.url.contains("category=option"))
        );
        if variant != Variant::Inverse {
            assert!(
                h.requests
                    .iter()
                    .all(|request| !request.url.contains("category=inverse"))
            );
        }
    }
}

#[test]
fn the_option_record_follows_the_toggle_and_refuses_triggers_before_any_write() {
    use safe_cex_engine::model::TimeInForce;
    use safe_cex_engine::{ErrorKind, Notice, OptionGreeksSource, OptionRfq, Outcome, Venue};
    let mut demo = options(false);
    demo.variant = Variant::Demo;
    assert!(
        Harness::started(demo)
            .engine
            .venue()
            .capabilities()
            .options
            .is_none()
    );
    let mut h = ready(true);
    let record = h.engine.venue().capabilities().options.expect("options on");
    assert!(record.chain && record.iv_orders && record.market_orders);
    assert_eq!(record.account_greeks, OptionGreeksSource::Venue);
    assert!(!record.trigger_orders);
    assert!(record.resting_reduce_only && record.native_amend);
    assert_eq!(
        record.time_in_force,
        [
            TimeInForce::GoodTillCancel,
            TimeInForce::ImmediateOrCancel,
            TimeInForce::FillOrKill,
            TimeInForce::PostOnly
        ]
    );
    assert_eq!(record.rfq, OptionRfq::None);
    let trigger = PlaceOrderOpts {
        trigger_price: Some(900.0),
        ..order(OPTION, 1.0)
    };
    h.command(Command::PlaceOrders {
        command: 91,
        orders: vec![order("BTCUSDT", 1.0), trigger],
    });
    let error = h
        .notices
        .iter()
        .find_map(|notice| match notice {
            Notice::CommandFailed { command: 91, error } => Some(error),
            _ => None,
        })
        .expect("refused");
    assert_eq!(
        error.message,
        "Bybit options accept no trigger, stop-loss or take-profit order"
    );
    assert_eq!(error.kind, Some(ErrorKind::Unsupported));
    assert_eq!(error.outcome, Some(Outcome::NotSent));
    assert!(
        h.requests
            .iter()
            .all(|request| request.method != safe_cex_engine::Method::Post)
    );
}

#[test]
fn invalid_option_in_a_mixed_batch_fails_before_any_native_write() {
    let mut h = ready(true);
    let mut invalid = order(OPTION, 1.0);
    invalid.stop_loss = Some(500.0);
    h.command(Command::PlaceOrders {
        command: 81,
        orders: vec![invalid, order("BTCUSDT", 1.0)],
    });
    assert!(h.result(81).unwrap().is_err());
    assert!(
        h.requests
            .iter()
            .all(|request| request.method != safe_cex_engine::Method::Post)
    );
}

#[test]
fn account_wide_histories_visit_enabled_categories_and_symbol_queries_route_directly() {
    let mut h = ready(true);
    h.command(Command::Query {
        command: 91,
        query: Query::OrderHistory {
            symbol: None,
            from_ms: None,
            to_ms: None,
            limit: Some(10),
        },
    });
    for category in ["linear", "inverse", "option"] {
        h.advance(250.0);
        respond(&mut h, "order/history", category, None, EMPTY);
        for status in ["Cancelled", "Rejected", "Deactivated"] {
            let request = h.take(&format!("orderStatus={status}"));
            assert!(request.url.contains(&format!("category={category}")));
            assert!(!request.url.contains("cursor="));
            h.reply(request.id, 200, EMPTY);
        }
    }
    assert_eq!(h.result(91).unwrap().as_ref().unwrap(), "[]");
    h.command(Command::Query {
        command: 92,
        query: Query::Fills {
            symbol: Some(OPTION.into()),
            order_id: None,
            from_ms: None,
            to_ms: None,
            limit: Some(10),
        },
    });
    respond(&mut h, "execution/list", "option", None, EMPTY);
    assert_eq!(h.result(92).unwrap().as_ref().unwrap(), "[]");
}

#[test]
fn failed_inverse_poll_preserves_all_categories_and_stale_option_snapshot_keeps_stream_rows() {
    let mut h = ready(true);
    for category in ["linear", "inverse", "option"] {
        while h.requests.iter().any(|request| {
            request.url.contains("order/realtime")
                && request.url.contains(&format!("category={category}"))
        }) {
            respond(&mut h, "order/realtime", category, None, EMPTY);
        }
        while h.requests.iter().any(|request| {
            request.url.contains("position/list")
                && request.url.contains(&format!("category={category}"))
        }) {
            respond(&mut h, "position/list", category, None, EMPTY);
        }
    }
    h.advance(5000.0);
    h.message("/private", r#"{"topic":"position","data":[{"category":"linear","symbol":"BTCUSDT","side":"Buy","size":"1","avgPrice":"50000","positionValue":"50000","unrealisedPnl":"2","leverage":"10","positionIdx":1},{"category":"inverse","symbol":"BTCUSD","side":"Buy","size":"1000","avgPrice":"50000","unrealisedPnl":"0.01","leverage":"10","positionIdx":0},{"category":"option","symbol":"BTC-25DEC26-100000-C-USDT","side":"Buy","size":"0.2","avgPrice":"1000","positionValue":"200","unrealisedPnl":"3","delta":"0.4","gamma":"0.01","vega":"12","theta":"-8"}]}"#);
    let index = h
        .requests
        .iter()
        .position(|request| {
            request.url.contains("position/list") && request.url.contains("category=inverse")
        })
        .unwrap();
    let inverse = h.requests.remove(index);
    h.reply(
        inverse.id,
        503,
        r#"{"retCode":10000,"retMsg":"temporary error"}"#,
    );
    respond(&mut h, "position/list", "option", None, EMPTY);
    while h.requests.iter().any(|request| {
        request.url.contains("position/list") && request.url.contains("category=linear")
    }) {
        respond(&mut h, "position/list", "linear", None, EMPTY);
    }
    assert_eq!(h.engine.store().positions().len(), 3);
    assert!(h.engine.store().hedged());
    assert_eq!(h.engine.store().position_options().unwrap().len(), 1);
}

#[test]
fn malformed_option_queries_fail_instead_of_succeeding_with_partial_rows() {
    let mut h = ready(true);
    h.command(Command::FetchAccountGreeks { command: 101 });
    h.respond("coin-greeks", 200, r#"{"retCode":0,"result":{"list":[{"baseCoin":"BTC","totalDelta":"1","totalGamma":"2","totalVega":"3","totalTheta":"-4"},{"baseCoin":"ETH","totalDelta":"bad"}]}}"#);
    assert!(h.result(101).unwrap().is_err());
    h.command(Command::FetchOptionChain {
        command: 102,
        query: OptionChainQuery {
            underlying: "BTC".into(),
            chain: None,
            expiry: None,
            right: None,
            strike_min: None,
            strike_max: None,
        },
    });
    respond(
        &mut h,
        "tickers",
        "option",
        None,
        r#"{"retCode":0,"result":{"list":[{"symbol":4}]}}"#,
    );
    assert!(h.result(102).unwrap().is_err());
}

#[test]
fn account_history_limit_is_applied_after_every_category_returns_its_newest_rows() {
    let mut h = ready(true);
    h.command(Command::Query {
        command: 111,
        query: Query::Fills {
            symbol: None,
            order_id: None,
            from_ms: None,
            to_ms: None,
            limit: Some(1),
        },
    });
    for (category, symbol, id, time) in [
        ("linear", "BTCUSDT", "old", 1760000000000u64),
        ("inverse", "BTCUSD", "new", 1760000001000),
        ("option", OPTION, "newest", 1760000002000),
    ] {
        let body = format!(
            r#"{{"retCode":0,"result":{{"list":[{{"execId":"{id}","symbol":"{symbol}","orderId":"{id}","execTime":"{time}","execQty":"1","execPrice":"1000","side":"Buy","execType":"Trade"}}]}}}}"#
        );
        respond(&mut h, "execution/list", category, None, &body);
    }
    let result = h.result(111).unwrap().as_ref().unwrap();
    assert!(result.contains("newest"));
    assert!(!result.contains("\"id\":\"old\""));
    assert!(!result.contains("\"id\":\"new\""));
}

#[test]
fn option_snapshot_keeps_other_categories_market_settings() {
    let mut h = ready(true);
    let linear = r#"{"retCode":0,"result":{"list":[{"symbol":"BTCUSDT","category":"linear","size":"1","side":"Buy","avgPrice":"50000","leverage":"10","positionIdx":0}]}}"#;
    let inverse = r#"{"retCode":0,"result":{"list":[{"symbol":"BTCUSD","category":"inverse","size":"1000","side":"Buy","avgPrice":"50000","leverage":"5","positionIdx":0}]}}"#;
    while h.requests.iter().any(|request| {
        request.url.contains("position/list") && request.url.contains("category=linear")
    }) {
        respond(&mut h, "position/list", "linear", None, linear);
    }
    respond(&mut h, "position/list", "inverse", None, inverse);
    respond(&mut h, "position/list", "option", None, EMPTY);
    assert_eq!(h.engine.store().setting("BTCUSDT").unwrap().leverage, 10.0);
    assert_eq!(h.engine.store().setting("BTCUSD").unwrap().leverage, 5.0);
}

#[test]
fn reconnect_repairs_each_category_and_ignores_old_socket_data_and_old_http_snapshot() {
    let mut h = ready(true);
    for category in ["linear", "inverse", "option"] {
        while h.requests.iter().any(|request| {
            request.url.contains("order/realtime")
                && request.url.contains(&format!("category={category}"))
        }) {
            respond(&mut h, "order/realtime", category, None, EMPTY);
        }
        while h.requests.iter().any(|request| {
            request.url.contains("position/list")
                && request.url.contains(&format!("category={category}"))
        }) {
            respond(&mut h, "position/list", category, None, EMPTY);
        }
    }
    h.advance(5000.0);
    let index = h
        .requests
        .iter()
        .position(|request| {
            request.url.contains("position/list") && request.url.contains("category=option")
        })
        .unwrap();
    let old_read = h.requests.remove(index);
    let old = h.socket("/private").unwrap();
    h.event(Event::WsClosed {
        socket: old,
        code: 1006,
    });
    h.advance(1000.0);
    let new = h
        .sockets
        .iter()
        .rev()
        .find(|(_, url)| url.ends_with("/private"))
        .unwrap()
        .0;
    assert_ne!(old, new);
    h.event(Event::WsOpened { socket: new });
    h.event(Event::WsMessage {
        socket: new,
        text: r#"{"op":"auth","success":true}"#,
    });
    h.event(Event::WsMessage {
        socket: new,
        text: r#"{"op":"subscribe","success":true}"#,
    });
    for category in ["linear", "inverse", "option"] {
        assert!(
            h.requests
                .iter()
                .any(|request| request.url.contains("order/realtime")
                    && request.url.contains(&format!("category={category}")))
        );
        assert!(
            h.requests
                .iter()
                .any(|request| request.url.contains("position/list")
                    && request.url.contains(&format!("category={category}")))
        );
    }
    let position = r#"{"topic":"position","data":[{"category":"option","symbol":"BTC-25DEC26-100000-C-USDT","side":"Buy","size":"0.2","avgPrice":"1000","positionValue":"200","unrealisedPnl":"3","delta":"0.4"}]}"#;
    h.event(Event::WsMessage {
        socket: old,
        text: position,
    });
    assert!(h.engine.store().positions().is_empty());
    h.event(Event::WsMessage {
        socket: new,
        text: position,
    });
    assert_eq!(h.engine.store().positions().len(), 1);
    h.reply(old_read.id, 200, EMPTY);
    assert_eq!(h.engine.store().positions().len(), 1);
}

#[test]
fn malformed_successful_private_rows_preserve_category_state_and_siblings() {
    let mut h = ready(true);
    for category in ["linear", "inverse", "option"] {
        while h.requests.iter().any(|request| {
            request.url.contains("order/realtime")
                && request.url.contains(&format!("category={category}"))
        }) {
            respond(&mut h, "order/realtime", category, None, EMPTY);
        }
        while h.requests.iter().any(|request| {
            request.url.contains("position/list")
                && request.url.contains(&format!("category={category}"))
        }) {
            respond(&mut h, "position/list", category, None, EMPTY);
        }
    }
    h.message("/private", r#"{"topic":"position","data":[{"category":"option","symbol":"BTC-25DEC26-100000-C-USDT","side":"Buy","size":"0.2","avgPrice":"1000","positionValue":"200","unrealisedPnl":"3","delta":"0.4"},{"category":"linear","symbol":"BTCUSDT","side":"Buy","size":"1","avgPrice":"50000","leverage":"10","positionIdx":0}]}"#);
    h.message("/private", r#"{"topic":"order","data":[{"category":"option","symbol":"BTC-25DEC26-100000-C-USDT","orderId":"existing-option","orderType":"Limit","orderStatus":"New","qty":"0.2","price":"1000","side":"Buy"}]}"#);
    h.advance(5000.0);
    respond(
        &mut h,
        "position/list",
        "option",
        None,
        r#"{"retCode":0,"result":{"list":[{"broken":true}]}}"#,
    );
    assert_eq!(h.engine.store().positions().len(), 2);
    // Reconnecting starts a fresh order reconciliation for every category.
    let socket = h.socket("/private").unwrap();
    h.event(Event::WsClosed { socket, code: 1006 });
    h.advance(1000.0);
    let new = h
        .sockets
        .iter()
        .rev()
        .find(|(_, url)| url.ends_with("/private"))
        .unwrap()
        .0;
    h.event(Event::WsOpened { socket: new });
    h.event(Event::WsMessage {
        socket: new,
        text: r#"{"op":"auth","success":true}"#,
    });
    h.event(Event::WsMessage {
        socket: new,
        text: r#"{"op":"subscribe","success":true}"#,
    });
    respond(
        &mut h,
        "order/realtime",
        "option",
        None,
        r#"{"retCode":0,"result":{"list":[{"broken":true}]}}"#,
    );
    assert!(h.engine.store().order("existing-option").is_some());
    assert_eq!(h.engine.store().position_options().unwrap().len(), 1);
}

#[test]
fn nonoption_iv_is_rejected_before_a_mixed_batch_can_take_position_stop_shortcuts() {
    for symbol in ["BTCUSDT", "BTCUSD"] {
        for kind in [OrderType::StopLoss, OrderType::TrailingStopLoss] {
            let mut h = ready(true);
            let mut invalid = order(symbol, 1.0);
            invalid.kind = kind;
            invalid.implied_volatility = Some(0.5);
            let good = order(OPTION, 0.1);
            h.command(Command::PlaceOrders {
                command: 121,
                orders: vec![good, invalid],
            });
            assert!(h.result(121).unwrap().is_err());
            assert!(
                h.requests
                    .iter()
                    .all(|request| request.method != safe_cex_engine::Method::Post)
            );
        }
    }
}

#[test]
fn inverse_position_uses_native_mark_before_last_when_the_ticker_mark_is_cold() {
    let mut h = ready(true);
    h.engine.store_mut().update_ticker("BTCUSD", |ticker| {
        ticker.mark = 0.0;
        ticker.last = 50000.0;
    });
    h.message("/private", r#"{"topic":"position","data":[{"category":"inverse","symbol":"BTCUSD","side":"Buy","size":"1000","avgPrice":"50000","markPrice":"100000","unrealisedPnl":"0.01","leverage":"10","positionIdx":0}]}"#);
    let inverse = &h.engine.store().positions()[0];
    assert_eq!(inverse.notional, 1000.0);
    assert_eq!(inverse.contracts, 0.01);
}

#[test]
fn each_category_socket_is_supervised_on_its_own() {
    let mut h = ready(false);
    let socket = |h: &Harness, category: &str| h.socket(&format!("public/{category}")).unwrap();
    let [linear, inverse, option] = ["linear", "inverse", "option"].map(|c| socket(&h, c));
    let opened = h.now;
    for _ in 0..19 {
        h.advance(1_000.0);
        h.message(
            "public/inverse",
            r#"{"topic":"tickers.BTCUSD","type":"delta","data":{"symbol":"BTCUSD","lastPrice":"70001"}}"#,
        );
    }
    h.advance(opened + 20_000.0 - h.now);
    assert!(h.closed.contains(&linear) && h.closed.contains(&option));
    assert!(
        !h.closed.contains(&inverse),
        "inverse traffic kept it alive"
    );
    h.advance(500.0);
    let fresh = socket(&h, "linear");
    assert_ne!(fresh, linear);
    assert_ne!(socket(&h, "option"), option);
    assert_eq!(socket(&h, "inverse"), inverse);
    h.event(Event::WsOpened { socket: fresh });
    h.advance(100.0);
    let sent: Vec<_> = h.sent.iter().filter(|(s, _)| *s == fresh).collect();
    assert!(
        sent.iter()
            .any(|(_, text)| text.contains("tickers.BTCUSDT"))
    );
    assert!(
        sent.iter()
            .all(|(_, text)| !text.contains("tickers.BTCUSD\""))
    );
}

#[test]
fn generated_option_identity_receipt_precedes_create() {
    let mut h = ready(true);
    h.command(Command::PlaceOrders {
        command: 91,
        orders: vec![order(OPTION, 0.12)],
    });
    let request = h.take("/v5/order/create");
    #[derive(serde::Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Identity {
        order_link_id: String,
    }
    let wire: Identity = serde_json::from_str(request.body.as_deref().unwrap()).unwrap();
    assert_eq!(h.progress.last().unwrap().0, 91);
    let receipts = &h.progress.last().unwrap().1;
    assert_eq!(receipts.len(), 1);
    assert_eq!(receipts[0].symbol, OPTION);
    assert_eq!(receipts[0].identity, wire.order_link_id);
    assert_eq!(
        h.progress_at_request
            .iter()
            .find(|(id, _)| *id == request.id)
            .unwrap()
            .1,
        h.progress.len()
    );
}

// https://bybit-exchange.github.io/docs/v5/websocket/public/ticker (option example, an object)
#[test]
fn documented_option_ticker_frame_updates_quotes_and_change() {
    let mut h = ready(false);
    let symbol = "BTC-25DEC26-100000-C-USDT";
    let frame = |bid: &str| {
        format!(
            r#"{{"id":"tickers.{symbol}-1","topic":"tickers.{symbol}","ts":1672917511074,"data":{{"symbol":"{symbol}","bidPrice":"{bid}","bidSize":"1","bidIv":"0.4","askPrice":"1020","askSize":"2","askIv":"0.6","lastPrice":"1001","highPrice24h":"1100","lowPrice24h":"900","markPrice":"1003","indexPrice":"99100","markPriceIv":"0.5","underlyingPrice":"99050","openInterest":"3","turnover24h":"10","volume24h":"5","totalVolume":"6","totalTurnover":"11","delta":"0.4","gamma":"0.01","vega":"12","theta":"-8","predictedDeliveryPrice":"0","change24h":"-0.05"}},"type":"snapshot"}}"#
        )
    };
    h.message("public/option", &frame("990"));
    let t = h.engine.store().ticker(symbol).unwrap().clone();
    assert_eq!(
        (t.bid, t.ask, t.last, t.mark),
        (990.0, 1020.0, 1001.0, 1003.0)
    );
    assert!((t.percentage + 5.0).abs() < 1e-9, "{}", t.percentage);
    h.message("public/option", &frame("0"));
    assert_eq!(h.engine.store().ticker(symbol).unwrap().bid, 0.0);
    // Derivative frames keep their own spelling.
    h.message(
        "public/linear",
        r#"{"topic":"tickers.BTCUSDT","type":"delta","data":{"symbol":"BTCUSDT","bid1Price":"41000","ask1Price":"41001","price24hPcnt":"0.01"}}"#,
    );
    let t = h.engine.store().ticker("BTCUSDT").unwrap();
    assert_eq!((t.bid, t.ask), (41000.0, 41001.0));
    assert!((t.percentage - 1.0).abs() < 1e-9);
}

#[test]
fn failed_option_catalog_does_not_stall_linear_and_inverse_and_recovers_later() {
    let mut h = Harness::started(options(false));
    for category in ["linear", "inverse"] {
        respond(
            &mut h,
            "instruments-info",
            category,
            Some("status=PreLaunch"),
            EMPTY,
        );
    }
    let failed = h
        .requests
        .iter()
        .position(|r| r.url.contains("instruments-info") && r.url.contains("category=option"))
        .unwrap();
    let failed = h.requests.remove(failed);
    h.reply(failed.id, 503, "upstream unavailable");
    respond(
        &mut h,
        "instruments-info",
        "inverse",
        None,
        &inverse_instruments(),
    );
    respond(
        &mut h,
        "instruments-info",
        "linear",
        None,
        support::INSTRUMENTS,
    );
    assert!(
        h.engine.store().loaded().markets,
        "option failure withheld working markets"
    );
    let linear_index = h
        .engine
        .store()
        .markets()
        .iter()
        .position(|m| m.symbol == "BTCUSDT")
        .unwrap();
    respond(
        &mut h,
        "tickers",
        "inverse",
        None,
        &support::TICKERS
            .replace("BTCUSDT", "BTCUSD")
            .replace("ETHUSDT", "ETHUSD"),
    );
    respond(&mut h, "tickers", "linear", None, support::TICKERS);
    assert!(h.engine.store().loaded().tickers);
    assert!(h.socket("public/linear").is_some() && h.socket("public/inverse").is_some());
    assert!(h.socket("public/option").is_none());
    assert!(h.logs.iter().any(|m| m.contains("Failed to fetch Bybit")));
    // A live linear quote must survive the option catalog joining later.
    let socket = h.socket("public/linear").unwrap();
    h.event(Event::WsOpened { socket });
    h.message(
        "public/linear",
        r#"{"topic":"tickers.BTCUSDT","type":"delta","data":{"symbol":"BTCUSDT","bid1Price":"41234"}}"#,
    );
    h.advance(1_000.0);
    respond(&mut h, "instruments-info", "option", None, OPTIONS);
    assert!(h.engine.store().market(OPTION).is_some());
    assert_eq!(
        h.engine
            .store()
            .markets()
            .iter()
            .position(|m| m.symbol == "BTCUSDT"),
        Some(linear_index),
        "late option catalog moved existing market indexes"
    );
    respond(&mut h, "tickers", "option", Some("baseCoin=ETH"), EMPTY);
    respond(&mut h, "tickers", "option", Some("baseCoin=BTC"), QUOTE);
    assert_eq!(h.engine.store().ticker(OPTION).unwrap().bid, 1000.0);
    assert_eq!(h.engine.store().ticker("BTCUSDT").unwrap().bid, 41234.0);
    assert!(h.socket("public/option").is_some());
}

#[test]
fn failed_option_seed_after_other_seeds_still_publishes_working_products() {
    let mut h = Harness::started(options(false));
    for category in ["linear", "inverse"] {
        respond(
            &mut h,
            "instruments-info",
            category,
            Some("status=PreLaunch"),
            EMPTY,
        );
    }
    respond(&mut h, "instruments-info", "option", None, OPTIONS);
    respond(
        &mut h,
        "instruments-info",
        "inverse",
        None,
        &inverse_instruments(),
    );
    respond(
        &mut h,
        "instruments-info",
        "linear",
        None,
        support::INSTRUMENTS,
    );
    respond(
        &mut h,
        "tickers",
        "inverse",
        None,
        &support::TICKERS
            .replace("BTCUSDT", "BTCUSD")
            .replace("ETHUSDT", "ETHUSD"),
    );
    respond(&mut h, "tickers", "linear", None, support::TICKERS);
    respond(&mut h, "tickers", "option", Some("baseCoin=ETH"), EMPTY);
    let failed = h
        .requests
        .iter()
        .position(|r| r.url.contains("tickers") && r.url.contains("baseCoin=BTC"))
        .unwrap();
    let failed = h.requests.remove(failed);
    h.reply(failed.id, 503, "upstream unavailable");
    assert!(
        h.engine.store().loaded().tickers,
        "option seed failure withheld tickers"
    );
    assert!(h.socket("public/linear").is_some());
    // Recovery publishes the option rows and clears the degraded state.
    h.advance(1_000.0);
    respond(&mut h, "tickers", "option", Some("baseCoin=BTC"), QUOTE);
    assert_eq!(h.engine.store().ticker(OPTION).unwrap().bid, 1000.0);
    assert!(
        h.logs
            .iter()
            .any(|m| m.contains("option markets recovered"))
    );
}

#[test]
fn unidentified_rest_neighbor_preserves_exactly_one_fresh_option_greek_and_removes_closed_greeks() {
    for close in [false, true] {
        let mut h = ready(true);
        let row = r#"{"category":"option","symbol":"BTC-25DEC26-100000-C-USDT","side":"Buy","size":"0.2","avgPrice":"1000","positionValue":"200","unrealisedPnl":"3","delta":"0.4","gamma":"0.01","vega":"12","theta":"-8"}"#;
        h.message(
            "/private",
            &format!(r#"{{"topic":"position","data":[{row}]}}"#),
        );
        // Complete the startup read that predates the stream; a fresh poll owns the repair.
        for category in ["linear", "inverse", "option"] {
            while h.requests.iter().any(|r| {
                r.url.contains("/v5/position/list")
                    && r.url.contains(&format!("category={category}"))
            }) {
                respond(&mut h, "/v5/position/list", category, None, EMPTY);
            }
        }
        h.advance(5_000.0);
        let updated = if close {
            row.replace("\"size\":\"0.2\"", "\"size\":\"0\"")
        } else {
            row.replace("\"delta\":\"0.4\"", "\"delta\":\"0.7\"")
        };
        respond(
            &mut h,
            "/v5/position/list",
            "option",
            None,
            &format!(r#"{{"retCode":0,"result":{{"list":[{{}},{updated}],"nextPageCursor":""}}}}"#),
        );
        let greeks = h.engine.store().position_options().unwrap();
        assert_eq!(greeks.len(), usize::from(!close));
        if !close {
            assert_eq!(greeks[0].greeks.as_ref().unwrap().delta, Some(0.7));
        }
    }
}

#[test]
fn owned_history_category_failure_keeps_sorted_globally_limited_prior_rows() {
    let mut h = ready(true);
    h.notices.clear();
    h.engine.set_log_level(safe_cex_engine::Level::Error);
    h.command(Command::Query {
        command: 811,
        query: Query::Fills {
            symbol: None,
            order_id: None,
            from_ms: None,
            to_ms: None,
            limit: Some(2),
        },
    });
    let row = |symbol: &str, id: &str, time: u64| {
        format!(
            r#"{{"symbol":"{symbol}","execId":"{id}","orderId":"o","side":"Buy","execPrice":"100","execQty":"1","execTime":"{time}"}}"#
        )
    };
    let body = |rows: Vec<String>, cursor: &str| {
        format!(
            r#"{{"retCode":0,"result":{{"list":[{}],"nextPageCursor":"{cursor}"}}}}"#,
            rows.join(",")
        )
    };
    respond(
        &mut h,
        "execution/list",
        "linear",
        None,
        &body(
            vec![
                row("BTCUSDT", "old", 1760000000000),
                row("BTCUSDT", "new", 1760000001000),
            ],
            "unused-limit-satisfied",
        ),
    );
    respond(
        &mut h,
        "execution/list",
        "inverse",
        None,
        &body(vec![row("BTCUSD", "newest", 1760000002000)], "cursor"),
    );
    respond(
        &mut h,
        "execution/list",
        "inverse",
        Some("cursor=cursor"),
        r#"{"retCode":0,"result":{"list":[false]}}"#,
    );
    let rows: Vec<serde_json::Value> =
        serde_json::from_str(h.result(811).unwrap().as_ref().unwrap()).unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["id"], "newest");
    assert_eq!(rows[1]["id"], "new");
    assert!(
        !h.has_request("execution/list"),
        "stop after failed category, never infer later coverage"
    );
    let markers: Vec<_> = h
        .notices
        .iter()
        .enumerate()
        .filter_map(|(index, notice)| match notice {
            safe_cex_engine::Notice::Event(event)
                if event.code == safe_cex_engine::log::code::HISTORY_INCOMPLETE =>
            {
                assert_eq!(
                    event.fields[..1],
                    [("command", safe_cex_engine::Value::Num(811.0))]
                );
                assert_eq!(event.fields[1].0, "reason");
                Some(index)
            }
            _ => None,
        })
        .collect();
    assert_eq!(markers.len(), 1);
    assert!(matches!(
        h.notices.get(markers[0] + 1),
        Some(safe_cex_engine::Notice::CommandDone { command: 811, .. })
    ));
}

#[test]
fn unsupported_order_memory_is_separate_and_persistent_across_product_swaps() {
    let mut h = ready(true);
    let expected = r#"Bybit order shared-unsupported has an unsupported type (orderType Some("FutureType"), stopOrderType None, createType None, tpslMode None, side None, triggerPrice None) and is not shown"#;
    for round in 0..3 {
        if round > 0 {
            h.advance(15_000.0);
        }
        for (category, symbol) in [("linear", "BTCUSDT"), ("inverse", "BTCUSD")] {
            let before = h.logs.iter().filter(|m| m.as_str() == expected).count();
            let page = format!(
                r#"{{"retCode":0,"result":{{"list":[{{"orderId":"shared-unsupported","symbol":"{symbol}","category":"{category}","orderType":"FutureType","orderStatus":"New","qty":"1"}}],"nextPageCursor":""}}}}"#
            );
            let mut first = true;
            while h.requests.iter().any(|r| {
                r.url.contains("order/realtime") && r.url.contains(&format!("category={category}"))
            }) {
                respond(&mut h, "order/realtime", category, None, &page);
                first = false;
            }
            assert!(
                !first,
                "must exercise actual {category} account in round {round}; {:?}",
                h.paths()
            );
            assert_eq!(
                h.logs.iter().filter(|m| m.as_str() == expected).count(),
                before + usize::from(round == 0)
            );
        }
    }
    assert_eq!(h.logs.iter().filter(|m| m.as_str() == expected).count(), 2);
}

// Slice 4a original REDs: option commands run on the ordinary Plan path.

const EXISTING_OPTION: &str = r#"{"topic":"order","data":[{"category":"option","symbol":"BTC-25DEC26-100000-C-USDT","orderId":"existing-option","orderType":"Limit","orderStatus":"New","qty":"0.2","price":"1000","side":"Buy"}]}"#;

fn failed(h: &Harness, command: u32) -> safe_cex_engine::VenueError {
    h.notices
        .iter()
        .find_map(|notice| match notice {
            safe_cex_engine::Notice::CommandFailed { command: id, error } if *id == command => {
                Some(error.clone())
            }
            _ => None,
        })
        .expect("one typed failure")
}

/// O1: an option create is one admitted Plan call with its native window.
#[test]
fn option_orders_run_on_the_ordinary_plan_with_a_native_window() {
    let mut h = ready(true);
    let mut opts = order(OPTION, 0.12);
    opts.implied_volatility = Some(0.6);
    opts.client_order_id = Some("option-plan".into());
    h.command(Command::PlaceOrders {
        command: 81,
        orders: vec![opts],
    });
    let create = h.take("/v5/order/create");
    assert_eq!(create.timeout_ms, Some(20_000), "a managed Plan call");
    assert!(create.body.unwrap().contains("\"category\":\"option\""));
}

/// An option PostOnly create carries `timeInForce` PostOnly, the request Bybit
/// accepted live on mainnet (TEAL-446).
#[test]
fn an_option_post_only_create_sends_post_only() {
    let mut h = ready(true);
    let mut opts = order(OPTION, 0.01);
    opts.time_in_force = Some(safe_cex_engine::model::TimeInForce::PostOnly);
    opts.client_order_id = Some("option-post-only".into());
    h.command(Command::PlaceOrders {
        command: 83,
        orders: vec![opts],
    });
    let body = h.take("/v5/order/create").body.unwrap();
    assert!(body.contains("\"category\":\"option\""));
    assert!(body.contains("\"timeInForce\":\"PostOnly\""));
}

/// O2 (D4): independent option creates keep the accepted one's ID when a
/// later one is refused, as ordinary batches do.
#[test]
fn a_partially_refused_option_batch_fails_known_partial() {
    let mut h = ready(true);
    let mut put = order("ETH-25DEC26-3000-P-USDT", 0.1);
    put.client_order_id = Some("option-put".into());
    let mut call = order(OPTION, 0.12);
    call.client_order_id = Some("option-call".into());
    h.command(Command::PlaceOrders {
        command: 82,
        orders: vec![call, put],
    });
    let first = h.take("/v5/order/create");
    h.reply(
        first.id,
        200,
        r#"{"retCode":0,"retMsg":"OK","result":{"orderId":"option-accepted","orderLinkId":"option-call"},"retExtInfo":{},"time":1}"#,
    );
    let second = h.take("/v5/order/create");
    h.reply(
        second.id,
        200,
        r#"{"retCode":110007,"retMsg":"Insufficient available balance","result":{},"retExtInfo":{},"time":1}"#,
    );
    let error = failed(&h, 82);
    assert_eq!(
        error.partial.as_ref().map(|p| p.order_ids.clone()),
        Some(vec!["option-accepted".to_owned()])
    );
    assert_ne!(error.outcome, Some(safe_cex_engine::Outcome::Unknown));
}

/// O3: an option amend acknowledgement must name the order it amended.
#[test]
fn an_option_amend_acknowledging_another_order_is_unknown() {
    let mut h = ready(true);
    h.message("/private", EXISTING_OPTION);
    h.command(Command::AmendOrder {
        command: 83,
        id: "existing-option".into(),
        price: Some(1005.0),
        amount: None,
    });
    let amend = h.take("/v5/order/amend");
    assert!(amend.body.unwrap().contains("\"category\":\"option\""));
    h.reply(
        amend.id,
        200,
        r#"{"retCode":0,"retMsg":"OK","result":{"orderId":"some-other-order","orderLinkId":""},"retExtInfo":{},"time":1}"#,
    );
    assert_eq!(
        failed(&h, 83).outcome,
        Some(safe_cex_engine::Outcome::Unknown)
    );
}

/// O4 (D2): an absent option cancels nothing locally; one fresh read decides.
#[test]
fn an_absent_option_cancel_fences_and_reads_instead_of_cancelling_locally() {
    let mut h = ready(true);
    h.message("/private", EXISTING_OPTION);
    h.command(Command::CancelOrders {
        command: 84,
        ids: vec!["existing-option".into()],
    });
    let cancel = h.take("/v5/order/cancel-batch");
    h.reply(
        cancel.id,
        200,
        r#"{"retCode":0,"retMsg":"OK","result":{"list":[{"category":"option","symbol":"BTC-25DEC26-100000-C-USDT","orderId":"","orderLinkId":""}]},"retExtInfo":{"list":[{"code":110001,"msg":"order not exists or too late to cancel"}]},"time":1}"#,
    );
    assert_eq!(
        h.engine.store().order("existing-option").unwrap().status,
        safe_cex_engine::model::OrderStatus::Open,
        "no local Cancelled transition"
    );
    assert!(h.has_request("/v5/order/realtime"), "one reconcile read");
}

/// TEAL-934: a market one product's read left out stays fenced when another
/// product's read is the last to land and releases the account's fences.
#[test]
fn another_products_refused_market_stays_fenced() {
    let mut h = ready(true);
    while h.has_request("/v5/order/realtime") {
        h.respond("/v5/order/realtime", 200, EMPTY);
    }
    h.message("/private", r#"{"topic":"position","data":[{"category":"inverse","symbol":"BTCUSD","side":"Buy","size":"1000","avgPrice":"50000","unrealisedPnl":"0.01","leverage":"10","positionIdx":0}]}"#);
    h.advance(5_000.0);
    h.command(Command::PlaceOrders {
        command: 87,
        orders: vec![order("BTCUSD", 1000.0)],
    });
    let create = h.take("/v5/order/create-batch");
    h.event(Event::HttpFailed {
        request: create.id,
        error: "connection reset",
    });
    h.advance(1.0);
    h.message(
        "/private",
        r#"{"topic":"order","data":[{"category":"inverse","symbol":"BTCUSD","orderId":"other","side":"Buy","orderType":"Limit","orderStatus":"New","price":"50000","qty":"100","leavesQty":"100","cumExecQty":"0"}]}"#,
    );
    respond(&mut h, "/v5/order/realtime", "inverse", None, EMPTY);
    while h.has_request("/v5/order/realtime") {
        h.respond("/v5/order/realtime", 200, EMPTY);
    }
    h.advance(5_000.0);
    h.command(Command::PlaceOrders {
        command: 88,
        orders: vec![order("BTCUSD", 1000.0)],
    });
    h.advance(5_000.0);
    assert!(!h.has_request("/v5/order/create-batch"), "{:?}", h.paths());
    assert!(failed(&h, 88).message.contains("earlier order"));
}

/// O5: an option has no leverage setting, and the refusal says so.
#[test]
fn option_leverage_is_refused_as_an_option_setting() {
    let mut h = ready(true);
    h.command(Command::SetLeverage {
        command: 85,
        symbol: OPTION.into(),
        leverage: 2.0,
        side: None,
    });
    let error = failed(&h, 85);
    assert_eq!(error.outcome, Some(safe_cex_engine::Outcome::NotSent));
    assert!(error.message.contains("option"), "{}", error.message);
    assert!(!error.message.contains("spot"), "{}", error.message);
}

/// A disabled option product refuses a trade command as the account's
/// configuration, as it does for reads.
#[test]
fn a_disabled_option_product_refuses_trading_as_invalid_input() {
    let mut h = Harness::started(Options {
        variant: Variant::Linear,
        key: Some("key".into()),
        secret: Some("secret".into()),
        ..Options::default()
    });
    h.command(Command::SetLeverage {
        command: 86,
        symbol: OPTION.into(),
        leverage: 2.0,
        side: None,
    });
    let error = failed(&h, 86);
    assert_eq!(error.outcome, Some(safe_cex_engine::Outcome::NotSent));
    assert_eq!(error.kind, Some(safe_cex_engine::ErrorKind::InvalidInput));
    assert!(h.requests.iter().all(|r| !r.url.contains("/v5/position")));
}

// Slice 4b original REDs: option queries and seeds on managed reads.

/// Q1: the option chain and account Greeks are managed command reads; Greeks
/// are signed.
#[test]
fn option_queries_are_managed_command_reads() {
    let mut h = ready(true);
    h.command(Command::FetchOptionChain {
        command: 91,
        query: OptionChainQuery {
            underlying: "BTC".into(),
            chain: None,
            expiry: None,
            right: None,
            strike_min: None,
            strike_max: None,
        },
    });
    let chain = h.take("/v5/market/tickers");
    assert!(chain.url.contains("category=option"));
    assert_eq!(chain.timeout_ms, Some(20_000), "the chain is managed");
    h.command(Command::FetchAccountGreeks { command: 92 });
    let greeks = h.take("/v5/asset/coin-greeks");
    assert_eq!(greeks.timeout_ms, Some(20_000), "Greeks are managed");
    assert!(Harness::header(&greeks, "X-BAPI-SIGN").is_some());
}

/// An underlying listed in two chains (USDT and USDC settled) needs the query to
/// name one; the refusal precedes any request.
#[test]
fn an_option_chain_query_naming_no_chain_of_several_is_refused_before_sending() {
    let usdc = r#"{"symbol":"BTC-25DEC26-100000-C","status":"Trading","baseCoin":"BTC","quoteCoin":"USDC","settleCoin":"USDC","optionsType":"Call","deliveryTime":"1798185600000","lotSizeFilter":{"qtyStep":"0.01","minOrderQty":"0.01","maxOrderQty":"100"},"priceFilter":{"tickSize":"5","minPrice":"5"}}"#;
    let catalogue = OPTIONS.replacen(r#""list":["#, &format!(r#""list":[{usdc},"#), 1);
    let mut h = ready_with(true, &catalogue);
    h.command(Command::FetchOptionChains { command: 60 });
    let chains: Vec<serde_json::Value> =
        serde_json::from_str(h.result(60).unwrap().as_ref().unwrap()).unwrap();
    assert_eq!(
        chains
            .iter()
            .map(|c| c["chain"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["BTCUSDC", "BTCUSDT", "ETHUSDT"]
    );
    h.requests.clear();
    h.command(Command::FetchOptionChain {
        command: 61,
        query: OptionChainQuery {
            underlying: "BTC".into(),
            chain: None,
            expiry: None,
            right: None,
            strike_min: None,
            strike_max: None,
        },
    });
    let error = failed(&h, 61);
    assert_eq!(error.kind, Some(safe_cex_engine::ErrorKind::InvalidInput));
    assert_eq!(error.outcome, Some(safe_cex_engine::Outcome::NotSent));
    assert!(
        error.message.contains("BTCUSDC, BTCUSDT"),
        "{}",
        error.message
    );
    assert!(!h.has_request("/v5/market/tickers"), "nothing is sent");
    h.command(Command::FetchOptionChain {
        command: 62,
        query: OptionChainQuery {
            underlying: "BTC".into(),
            chain: Some("BTCUSDC".into()),
            expiry: None,
            right: None,
            strike_min: None,
            strike_max: None,
        },
    });
    let quotes = QUOTE.replace("BTC-25DEC26-100000-C-USDT", "BTC-25DEC26-100000-C");
    respond(&mut h, "tickers", "option", Some("baseCoin=BTC"), &quotes);
    let rows: Vec<serde_json::Value> =
        serde_json::from_str(h.result(62).unwrap().as_ref().unwrap()).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["market"]["symbol"], "BTC-25DEC26-100000-C");
    assert_eq!(rows[0]["market"]["option"]["chain"], "BTCUSDC");
    assert_eq!(rows[0]["market"]["option"]["settleAsset"], "USDC");
}

/// An unqualified query resolves to the underlying's sole chain at admission, so a
/// chain a refresh lists while the read is in flight cannot widen its answer.
#[test]
fn an_option_chain_query_keeps_its_admitted_chain_across_a_refresh() {
    let usdc = r#"{"symbol":"BTC-25DEC26-100000-C","status":"Trading","baseCoin":"BTC","quoteCoin":"USDC","settleCoin":"USDC","optionsType":"Call","deliveryTime":"1798185600000","lotSizeFilter":{"qtyStep":"0.01","minOrderQty":"0.01","maxOrderQty":"100"},"priceFilter":{"tickSize":"5","minPrice":"5"}}"#;
    let mut h = ready(false);
    h.command(Command::FetchOptionChain {
        command: 63,
        query: OptionChainQuery {
            underlying: "BTC".into(),
            chain: None,
            expiry: None,
            right: None,
            strike_min: None,
            strike_max: None,
        },
    });
    let chain = h.take("/v5/market/tickers");
    h.command(Command::Venue {
        command: 64,
        action: safe_cex_engine::VenueAction::RefreshMarkets,
    });
    for category in ["linear", "inverse"] {
        respond(
            &mut h,
            "instruments-info",
            category,
            Some("status=PreLaunch"),
            EMPTY,
        );
    }
    respond(
        &mut h,
        "instruments-info",
        "linear",
        None,
        support::INSTRUMENTS,
    );
    respond(
        &mut h,
        "instruments-info",
        "inverse",
        None,
        &inverse_instruments().replace(r#""category":"linear""#, r#""category":"inverse""#),
    );
    let catalogue = OPTIONS.replacen(r#""list":["#, &format!(r#""list":[{usdc},"#), 1);
    respond(&mut h, "instruments-info", "option", None, &catalogue);
    assert!(h.result(64).unwrap().is_ok());
    let usdc_quote = QUOTE
        .replace("BTC-25DEC26-100000-C-USDT", "BTC-25DEC26-100000-C")
        .replace(r#"{"retCode":0,"retMsg":"OK","result":{"list":["#, "")
        .replace("]}}", "");
    let quotes = QUOTE.replacen(r#""list":["#, &format!(r#""list":[{usdc_quote},"#), 1);
    h.reply(chain.id, 200, &quotes);
    let rows: Vec<serde_json::Value> =
        serde_json::from_str(h.result(63).unwrap().as_ref().unwrap()).unwrap();
    assert_eq!(
        rows.iter()
            .map(|row| row["market"]["option"]["chain"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["BTCUSDT"]
    );
}

/// Q2: option chains are answered from the catalogue only under the
/// command's own admitted authority.
#[test]
fn option_chains_need_command_authority() {
    let mut h = ready(true);
    support::park_owners(&mut h);
    h.command(Command::FetchOptionChains { command: 93 });
    let error = failed(&h, 93);
    assert_eq!(error.kind, Some(safe_cex_engine::ErrorKind::Internal));
    assert_eq!(h.done.iter().filter(|(id, _)| *id == 93).count(), 1);
}

/// Q3: option ticker seeds are managed Background discovery reads.
#[test]
fn option_seeds_are_managed_background_reads() {
    let mut h = Harness::started(options(false));
    for category in ["linear", "inverse"] {
        respond(
            &mut h,
            "instruments-info",
            category,
            Some("status=PreLaunch"),
            EMPTY,
        );
    }
    respond(&mut h, "instruments-info", "option", None, OPTIONS);
    respond(
        &mut h,
        "instruments-info",
        "inverse",
        None,
        &inverse_instruments(),
    );
    respond(
        &mut h,
        "instruments-info",
        "linear",
        None,
        support::INSTRUMENTS,
    );
    let seeds: Vec<_> = h
        .requests
        .iter()
        .filter(|r| r.url.contains("/v5/market/tickers") && r.url.contains("category=option"))
        .collect();
    assert!(!seeds.is_empty(), "option seeds requested");
    for seed in seeds {
        // Option seeds share startup discovery's 60 s read plus 30 s readiness bound.
        assert_eq!(seed.timeout_ms, Some(90_000), "{} is managed", seed.url);
    }
}

/// Q4: an option chain read that outlives its window fails as a timeout.
#[test]
fn an_option_chain_read_expires_as_a_timeout() {
    let mut h = ready(true);
    h.command(Command::FetchOptionChain {
        command: 94,
        query: OptionChainQuery {
            underlying: "BTC".into(),
            chain: None,
            expiry: None,
            right: None,
            strike_min: None,
            strike_max: None,
        },
    });
    let _chain = h.take("/v5/market/tickers");
    h.advance(20_001.);
    let error = failed(&h, 94);
    assert_eq!(error.kind, Some(safe_cex_engine::ErrorKind::Timeout));
}

const TIMESTAMP_REFUSAL: &str = r#"{"retCode":10002,"retMsg":"invalid request, please check your server timestamp or recv_window param. req_timestamp[1],server_timestamp[2],recv_window[5000]","result":{}}"#;
const GREEKS: &str = r#"{"retCode":0,"result":{"list":[{"baseCoin":"BTC","totalDelta":"1","totalGamma":"2","totalVega":"3","totalTheta":"-4"}]}}"#;

/// Greeks re-read once, re-signed, on a native timestamp refusal; a second
/// refusal is the command's typed failure.
#[test]
fn greeks_re_read_once_on_a_native_timestamp_refusal() {
    for second in [GREEKS, TIMESTAMP_REFUSAL] {
        let mut h = ready(true);
        h.command(Command::FetchAccountGreeks { command: 95 });
        let first = h.take("/v5/asset/coin-greeks");
        h.reply(first.id, 200, TIMESTAMP_REFUSAL);
        let retry = h.take("/v5/asset/coin-greeks");
        assert!(
            Harness::header(&retry, "X-BAPI-SIGN").is_some(),
            "re-signed"
        );
        h.reply(retry.id, 200, second);
        assert!(!h.has_request("/v5/asset/coin-greeks"), "no third read");
        if second == GREEKS {
            assert!(
                h.result(95)
                    .unwrap()
                    .as_ref()
                    .unwrap()
                    .contains("\"theta\":-4.0")
            );
        } else {
            let error = failed(&h, 95);
            assert_eq!(error.kind, Some(safe_cex_engine::ErrorKind::AuthInvalid));
            assert_eq!(h.done.iter().filter(|(id, _)| *id == 95).count(), 1);
        }
    }
}

/// Text that merely resembles a signature refusal never re-reads.
#[test]
fn greeks_never_re_read_on_text_alone() {
    let mut h = ready(true);
    h.command(Command::FetchAccountGreeks { command: 96 });
    let first = h.take("/v5/asset/coin-greeks");
    h.reply(first.id, 401, "error sign: recv_window");
    assert!(!h.has_request("/v5/asset/coin-greeks"));
    assert_eq!(h.done.iter().filter(|(id, _)| *id == 96).count(), 1);
}

#[test]
fn one_category_cannot_release_an_account_refresh_slot() {
    let mut h = ready(true);
    while h.has_request("/v5/order/realtime") {
        h.respond("/v5/order/realtime", 200, EMPTY);
    }
    h.command(Command::Venue {
        command: 90,
        action: safe_cex_engine::VenueAction::RefreshOrders { symbols: None },
    });
    let linear: Vec<_> = h
        .requests
        .iter()
        .filter(|r| r.url.contains("/v5/order/realtime") && r.url.contains("category=linear"))
        .map(|r| r.id)
        .collect();
    assert!(!linear.is_empty());
    for id in linear {
        h.requests.retain(|r| r.id != id);
        h.reply(id, 200, EMPTY);
    }
    let outstanding: Vec<_> = h
        .requests
        .iter()
        .filter(|r| r.url.contains("/v5/order/realtime"))
        .map(|r| r.id)
        .collect();
    assert!(!outstanding.is_empty(), "inverse and option are still out");
    h.command(Command::Venue {
        command: 91,
        action: safe_cex_engine::VenueAction::RefreshOrders { symbols: None },
    });
    let after: Vec<_> = h
        .requests
        .iter()
        .filter(|r| r.url.contains("/v5/order/realtime"))
        .map(|r| r.id)
        .collect();
    assert_eq!(
        after, outstanding,
        "H7: completing linear alone must not permit another complete refresh batch while inverse and option remain out"
    );
}

#[test]
fn parity_exception_unknown_option_halts_later_special_orders() {
    // PARITY-EXCEPTION: stop-after-UNKNOWN (Sean/daxx, 2026-11-08); TS continues at reference/bybit/bybit.exchange.ts:2969-2985.
    for status in [Some(200), Some(503), None] {
        let mut h = ready(true);
        h.command(Command::PlaceOrders {
            command: 179,
            orders: vec![order(OPTION, 0.1); 3],
        });
        let first = h.take("/v5/order/create");
        h.reply(
            first.id,
            200,
            r#"{"retCode":0,"result":{"orderId":"known-prefix"}}"#,
        );
        let second = h.take("/v5/order/create");
        if let Some(status) = status {
            h.reply(
                second.id,
                status,
                r#"{"retCode":10016,"retMsg":"uncertain"}"#,
            );
        } else {
            h.event(Event::HttpFailed {
                request: second.id,
                error: "reply lost",
            });
        }
        support::assert_unknown_pin(&mut h, 179, &["known-prefix"], 1, 3);
    }
}

#[test]
fn pin_option_capability_and_missing_price_refuse_before_any_io() {
    // TS validates all callers before dispatch: reference/bybit/bybit.exchange.ts:2764-2786,2940-2946.
    for fault in 0..4 {
        let mut h = ready(true);
        h.requests.clear();
        let mut invalid = order(OPTION, 0.1);
        match fault {
            0 => invalid.price = None,
            1 => invalid.price = Some(0.0),
            2 => invalid.stop_loss = Some(500.0),
            _ => invalid.kind = OrderType::Conditional,
        }
        h.command(Command::PlaceOrders {
            command: 180,
            orders: vec![order("BTCUSDT", 1.0), invalid],
        });
        assert!(matches!(h.result(180), Some(Err(_))));
        assert!(
            h.requests.is_empty(),
            "preflight must precede reads and writes"
        );
    }
}

#[test]
fn total_and_pnl_cover_the_same_rows_with_options_and_inverse_open() {
    let mut h = ready(true);
    for category in ["option", "inverse", "linear"] {
        while h.requests.iter().any(|request| {
            request.url.contains("order/realtime")
                && request.url.contains(&format!("category={category}"))
        }) {
            respond(&mut h, "order/realtime", category, None, EMPTY);
        }
        while h.requests.iter().any(|request| {
            request.url.contains("position/list")
                && request.url.contains(&format!("category={category}"))
        }) {
            respond(&mut h, "position/list", category, None, EMPTY);
        }
    }
    h.message("/private", r#"{"topic":"position","data":[{"category":"linear","symbol":"BTCUSDT","side":"Buy","size":"1","avgPrice":"50000","positionValue":"50000","unrealisedPnl":"2","leverage":"10","positionIdx":0},{"category":"inverse","symbol":"BTCUSD","side":"Buy","size":"1000","avgPrice":"50000","unrealisedPnl":"0.01","leverage":"10","positionIdx":0},{"category":"option","symbol":"BTC-25DEC26-100000-C-USDT","side":"Buy","size":"0.2","avgPrice":"1000","positionValue":"200","unrealisedPnl":"3","delta":"0.4","gamma":"0.01","vega":"12","theta":"-8"}]}"#);
    // Bybit's own perpetual PnL leaves the option out; equity already counts it.
    h.message("/private", r#"{"topic":"wallet","data":[{"accountType":"UNIFIED","totalEquity":"1000","totalWalletBalance":"990","totalMarginBalance":"997","totalAvailableBalance":"900","totalInitialMargin":"0","totalMaintenanceMargin":"0","totalPerpUPL":"2","coin":[{"coin":"USDT","equity":"1000","walletBalance":"990","usdValue":"1000"}]}]}"#);
    let balance = h.engine.store().balance();
    assert!(
        (balance.total + balance.upnl - 1000.0).abs() < 1e-9,
        "{balance:?}"
    );
}

/// An inverse frame between a refused auth and its clock read's answer selects
/// inverse; the verified read still belongs to the private socket's primary
/// category, so the unrecognised refusal of the re-auth on Bybit's clock is the
/// key's refusal.
#[test]
fn a_clock_read_settled_after_other_product_traffic_verifies_the_private_auth() {
    use safe_cex_engine::log::{Level, code};
    const REFUSED: &str = r#"{"success":false,"ret_msg":"Request not authorized","op":"auth"}"#;
    let events = |h: &Harness, wanted: &str| {
        h.notices
            .iter()
            .filter_map(|notice| match notice {
                safe_cex_engine::Notice::Event(event) if event.code == wanted => {
                    Some(event.clone())
                }
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    let mut h = ready(true);
    let mut refused = h.socket("/private").unwrap();
    h.event(Event::WsClosed {
        socket: refused,
        code: 1006,
    });
    for attempt in 1..=2 {
        for _ in 0..60 {
            if h.socket("/private") != Some(refused) {
                break;
            }
            h.advance(1_000.0);
        }
        refused = h.socket("/private").unwrap();
        h.event(Event::WsOpened { socket: refused });
        h.message("/private", REFUSED);
        if attempt == 2 {
            break;
        }
        assert!(events(&h, code::AUTH_REJECTED).is_empty());
        let read = h.take("/v5/market/time");
        h.message(
            "public/inverse",
            r#"{"topic":"tickers.BTCUSD","type":"delta","data":{"symbol":"BTCUSD","lastPrice":"70001"}}"#,
        );
        h.reply(
            read.id,
            200,
            &format!(
                r#"{{"retCode":0,"retMsg":"OK","result":{{"timeSecond":"{}"}},"retExtInfo":{{}},"time":{}}}"#,
                (h.now / 1000.0).floor(),
                h.now
            ),
        );
    }
    let rejected = events(&h, code::AUTH_REJECTED);
    assert_eq!(rejected.len(), 1, "{rejected:?}");
    assert_eq!(rejected[0].level, Level::Error);
    assert_eq!(events(&h, code::STREAM_UNAVAILABLE).len(), 1);
}

const PUT: &str = "ETH-25DEC26-3000-P-USDT";

/// The topics live on the socket whose URL contains `path`, replaying what it sent.
fn live_topics(h: &Harness, path: &str) -> std::collections::BTreeSet<String> {
    let mut live = std::collections::BTreeSet::new();
    for text in h.sent_on(path) {
        let Ok(message) = serde_json::from_str::<serde_json::Value>(&text) else {
            continue;
        };
        let topics = message["args"].as_array().into_iter().flatten();
        for topic in topics.filter_map(serde_json::Value::as_str) {
            match message["op"].as_str() {
                Some("subscribe") => live.insert(topic.to_owned()),
                Some("unsubscribe") => live.remove(topic),
                _ => false,
            };
        }
    }
    live
}

fn option_tickers(h: &mut Harness) -> Vec<String> {
    h.advance(1_000.0);
    live_topics(h, "public/option")
        .into_iter()
        .filter(|topic| topic.starts_with("tickers."))
        .collect()
}

fn ticker_symbols(h: &mut Harness, symbols: &[&str]) {
    h.command(Command::SetTickerSymbols {
        symbols: symbols.iter().map(|symbol| (*symbol).into()).collect(),
    });
}

#[test]
fn option_tickers_stream_only_for_requested_options_and_perp_tickers_never_move() {
    let mut h = ready(false);
    assert!(
        option_tickers(&mut h).is_empty(),
        "nothing held, worked or on screen: no option streams"
    );
    let linear = live_topics(&h, "public/linear");
    assert!(linear.contains("tickers.BTCUSDT") && linear.contains("tickers.ETHUSDT"));
    let perp_traffic = (h.sent_on("public/linear"), h.sent_on("public/inverse"));

    ticker_symbols(&mut h, &[OPTION, "BTCUSDT"]);
    assert_eq!(option_tickers(&mut h), [format!("tickers.{OPTION}")]);
    ticker_symbols(&mut h, &[PUT, "UNLISTED-25DEC26-1-C-USDT"]);
    assert_eq!(
        option_tickers(&mut h),
        [format!("tickers.{PUT}")],
        "a view that moves on releases its old rows; an unlisted symbol never subscribes"
    );
    ticker_symbols(&mut h, &[]);
    assert!(option_tickers(&mut h).is_empty());
    assert_eq!(
        (h.sent_on("public/linear"), h.sent_on("public/inverse")),
        perp_traffic,
        "the requested set never subscribes or drops a perp ticker"
    );
}

#[test]
fn held_and_working_options_stream_without_a_view_until_they_close() {
    let mut h = ready(true);
    for category in ["option", "inverse", "linear"] {
        for path in ["order/realtime", "position/list"] {
            while h.requests.iter().any(|request| {
                request.url.contains(path) && request.url.contains(&format!("category={category}"))
            }) {
                respond(&mut h, path, category, None, EMPTY);
            }
        }
    }
    assert!(option_tickers(&mut h).is_empty());
    h.message(
        "/private",
        &format!(
            r#"{{"topic":"position","data":[{{"category":"option","symbol":"{PUT}","side":"Buy","size":"0.2","avgPrice":"50","positionValue":"10","unrealisedPnl":"0"}}]}}"#
        ),
    );
    assert_eq!(option_tickers(&mut h), [format!("tickers.{PUT}")]);
    h.message("/private", EXISTING_OPTION);
    assert_eq!(
        option_tickers(&mut h),
        [format!("tickers.{OPTION}"), format!("tickers.{PUT}")]
    );
    h.message(
        "/private",
        &EXISTING_OPTION.replace(r#""orderStatus":"New""#, r#""orderStatus":"Cancelled""#),
    );
    h.message(
        "/private",
        &format!(
            r#"{{"topic":"position","data":[{{"category":"option","symbol":"{PUT}","side":"","size":"0","avgPrice":"0","positionValue":"0","unrealisedPnl":"0"}}]}}"#
        ),
    );
    assert!(
        option_tickers(&mut h).is_empty(),
        "a cancelled order and a closed position stop streaming"
    );
}

#[test]
fn an_open_option_book_streams_its_ticker_and_shares_rows_with_the_view() {
    let mut h = ready(false);
    ticker_symbols(&mut h, &[OPTION]);
    h.command(Command::SubscribeOrderBook { symbol: PUT.into() });
    assert_eq!(
        option_tickers(&mut h),
        [format!("tickers.{OPTION}"), format!("tickers.{PUT}")]
    );
    h.command(Command::UnsubscribeOrderBook { symbol: PUT.into() });
    assert_eq!(option_tickers(&mut h), [format!("tickers.{OPTION}")]);
}

#[test]
fn a_closed_option_book_leaves_no_stale_set_to_hide_a_later_request() {
    let mut h = ready(false);
    h.command(Command::SubscribeOrderBook { symbol: PUT.into() });
    ticker_symbols(&mut h, &[]);
    assert_eq!(option_tickers(&mut h), [format!("tickers.{PUT}")]);
    h.command(Command::UnsubscribeOrderBook { symbol: PUT.into() });
    assert!(option_tickers(&mut h).is_empty());
    ticker_symbols(&mut h, &[PUT]);
    assert_eq!(
        option_tickers(&mut h),
        [format!("tickers.{PUT}")],
        "the view's request streams although the book once named the same option"
    );
}

#[test]
fn a_reconnected_option_feed_resubscribes_only_its_interest() {
    let mut h = ready(false);
    ticker_symbols(&mut h, &[PUT]);
    assert_eq!(option_tickers(&mut h), [format!("tickers.{PUT}")]);
    let old = h.socket("public/option").unwrap();
    h.event(Event::WsClosed {
        socket: old,
        code: 1006,
    });
    for _ in 0..60 {
        if h.socket("public/option") != Some(old) {
            break;
        }
        h.advance(1_000.0);
    }
    let fresh = h.socket("public/option").unwrap();
    assert_ne!(fresh, old);
    h.event(Event::WsOpened { socket: fresh });
    assert_eq!(option_tickers(&mut h), [format!("tickers.{PUT}")]);
}

#[test]
fn degraded_option_catalog_cannot_shorten_an_account_orders_proof() {
    use safe_cex_engine::wire::{section, sections};
    let mut h = Harness::started(options(true));
    h.respond("/v5/account/info", 200, support::ACCOUNT_INFO);
    let failed = h
        .requests
        .iter()
        .position(|r| r.url.contains("instruments-info") && r.url.contains("category=option"))
        .unwrap();
    let failed = h.requests.remove(failed);
    h.reply(failed.id, 503, "upstream unavailable");
    while h.has_request("/v5/order/realtime") {
        h.respond("/v5/order/realtime", 200, EMPTY);
    }
    h.command(Command::Venue {
        command: 90,
        action: safe_cex_engine::VenueAction::RefreshOrdersWithToken {
            symbols: None,
            token: "01234567-89ab-4def-8123-456789abcdef-000000000001".into(),
        },
    });
    for category in ["linear", "inverse"] {
        while h.requests.iter().any(|r| {
            r.url.contains("/v5/order/realtime") && r.url.contains(&format!("category={category}"))
        }) {
            respond(&mut h, "/v5/order/realtime", category, None, EMPTY);
        }
    }
    assert!(
        h.requests
            .iter()
            .any(|r| r.url.contains("/v5/order/realtime") && r.url.contains("category=option"))
    );
    assert!(
        !sections(h.engine.snapshot_frame(h.now))
            .any(|(kind, _)| kind == section::ORDERS_READ_TOKEN)
    );
    while h.has_request("/v5/order/realtime") {
        h.respond("/v5/order/realtime", 200, EMPTY);
    }
    assert!(
        sections(h.engine.snapshot_frame(h.now))
            .any(|(kind, _)| kind == section::ORDERS_READ_TOKEN)
    );
}

#[test]
fn disabled_option_symbol_cannot_receive_an_orders_read_token() {
    let mut options = options(true);
    options.enable_option_markets = false;
    let mut h = Harness::started(options);
    h.command(Command::Venue {
        command: 90,
        action: safe_cex_engine::VenueAction::RefreshOrdersWithToken {
            symbols: Some(vec![OPTION.into()]),
            token: "01234567-89ab-4def-8123-456789abcdef-000000000001".into(),
        },
    });
    assert_eq!(
        failed(&h, 90).kind,
        Some(safe_cex_engine::ErrorKind::Unsupported)
    );
}

#[test]
fn invalid_orders_response_categories_cannot_complete_account_proof() {
    use safe_cex_engine::wire::{section, sections};
    for option_body in [
        r#"{"retCode":0,"retMsg":"OK","result":{"category":"linear","list":[]}}"#,
        r#"{"retCode":0,"retMsg":"OK","result":{"category":null,"list":[]}}"#,
        r#"{"retCode":0,"retMsg":"OK","result":{"list":[{"category":"linear","symbol":"BTCUSDT","orderId":"other","orderStatus":"New","orderType":"Limit","side":"Buy","price":"100","qty":"1"}]}}"#,
        r#"{"retCode":0,"retMsg":"OK","result":{"list":[{"category":null,"symbol":"BTCUSDT","orderId":"other","orderStatus":"New","orderType":"Limit","side":"Buy","price":"100","qty":"1"}]}}"#,
        r#"{"retCode":0,"retMsg":"OK","result":{"list":[{"symbol":"BTCUSDT","orderId":"other","orderStatus":"New","orderType":"Limit","side":"Buy","price":"100","qty":"1"}]}}"#,
        r#"{"retCode":0,"retMsg":"OK","result":{"list":[{"category":"option","symbol":"BTCUSDT","orderId":"other","orderStatus":"New","orderType":"Limit","side":"Buy","price":"100","qty":"1"}]}}"#,
        r#"{"retCode":0,"retMsg":"OK","result":{"list":[{"symbol":"BTCUSDT","orderId":"other","orderStatus":"New","qty":{}}]}}"#,
        r#"{"retCode":0,"retMsg":"OK","result":{"list":[{"symbol":"BTC\u0055SDT","orderId":"other","orderStatus":"New","qty":{}}]}}"#,
    ] {
        let mut h = ready(true);
        while h.has_request("/v5/order/realtime") {
            h.respond("/v5/order/realtime", 200, EMPTY);
        }
        h.message("/private", EXISTING_OPTION);
        assert!(h.engine.store().order("existing-option").is_some());
        h.command(Command::Venue {
            command: 90,
            action: safe_cex_engine::VenueAction::RefreshOrdersWithToken {
                symbols: None,
                token: "01234567-89ab-4def-8123-456789abcdef-000000000001".into(),
            },
        });
        for category in ["linear", "inverse", "option"] {
            let body = if category == "option" {
                option_body
            } else {
                EMPTY
            };
            while h.requests.iter().any(|r| {
                r.url.contains("/v5/order/realtime")
                    && r.url.contains(&format!("category={category}"))
            }) {
                respond(&mut h, "/v5/order/realtime", category, None, body);
            }
        }
        assert!(h.engine.store().order("existing-option").is_some());
        assert!(
            !sections(h.engine.snapshot_frame(h.now))
                .any(|(kind, _)| kind == section::ORDERS_READ_TOKEN)
        );
    }
}
