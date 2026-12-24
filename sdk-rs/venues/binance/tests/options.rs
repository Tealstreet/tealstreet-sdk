//! Production-binding controls pinned to the retained TS Options fixtures.
mod support;
use safe_cex_engine::Venue;
use safe_cex_engine::model::{OrderType, PlaceOrderOpts, PositionSide, ProductKind};
use safe_cex_engine::{Command, Event, Outcome};
use safe_cex_venue_binance::Variant;
use support::{Harness, Options, keyed};

const SYMBOL: &str = "BTC-261225-85000-C";
const INFO: &str = r#"{"optionContracts":[{"underlying":"BTCUSDT","baseAsset":"BTC","settleAsset":"USDT"}],"optionSymbols":[{"symbol":"BTC-261225-85000-C","underlying":"BTCUSDT","quoteAsset":"USDT","status":"TRADING","side":"CALL","strikePrice":"85000.000","expiryDate":1798185600000,"filters":[{"filterType":"PRICE_FILTER","tickSize":"5.000","minPrice":"775"},{"filterType":"LOT_SIZE","stepSize":"0.01","minQty":"0.01","maxQty":"200"}]}]}"#;
const DAILY: &str = r#"[{"symbol":"BTC-261225-85000-C","priceChangePercent":"0.185","lastPrice":"4520","volume":"2.22","amount":"9831.45","bidPrice":"3885","askPrice":"3930","exercisePrice":"81565.34009019"}]"#;
const MARK: &str = r#"[{"symbol":"BTC-261225-85000-C","markPrice":"3845.503"}]"#;
const ACCOUNT: &str = r#"{"asset":[{"asset":"USDT","equity":"10094.44662","available":"8725.92524","initialMargin":"1084.52138","unrealizedPNL":"-5.00138"}]}"#;
const POSITIONS: &str = r#"[{"symbol":"BTC-261225-85000-C","side":"SHORT","quantity":"-0.1","entryPrice":"1000","markValue":"105.00138","unrealizedPNL":"-5.00138"}]"#;
const ORDERS: &str = r#"[{"orderId":4611875134427365000,"symbol":"BTC-261225-85000-C","side":"BUY","status":"PARTIALLY_FILLED","quantity":"0.1","executedQty":"0.02","price":"1000","clientOrderId":"existing","timeInForce":"GTC"}]"#;
fn started(private: bool) -> Harness {
    let options = if private {
        keyed(Variant::Options, "options-key", "options-secret")
    } else {
        Options {
            variant: Variant::Options,
            public_data_only: true,
            ..Options::default()
        }
    };
    let mut h = Harness::started(options);
    assert!(
        h.requests[0]
            .url
            .starts_with("https://eapi.binance.com/eapi/v1/exchangeInfo")
    );
    h.respond("/eapi/v1/exchangeInfo", 200, INFO);
    h.respond("/eapi/v1/ticker", 200, DAILY);
    h.respond("/eapi/v1/mark", 200, MARK);
    h
}
fn limit() -> PlaceOrderOpts {
    serde_json::from_str(r#"{"symbol":"BTC-261225-85000-C","type":"limit","side":"buy","amount":0.13,"price":1004,"timeInForce":"PostOnly","clientOrderId":"options-caller"}"#).unwrap()
}
#[test]
fn catalogue_and_tickers_keep_option_terms_and_native_contract_units() {
    let h = started(false);
    let store = h.engine.store();
    let market = &store.markets()[0];
    assert_eq!(market.symbol, SYMBOL);
    assert_eq!(market.precision.amount, 0.01);
    assert_eq!(market.precision.price, 5.);
    assert_eq!(market.contract_size, Some(1.));
    assert_eq!(market.is_expiring, Some(true));
    assert_eq!(market.is_inverse, Some(false));
    assert!(!market.reduce_only_market);
    let product = &store.derivative_products().unwrap()[0];
    assert_eq!(product.kind, ProductKind::Call);
    assert_eq!(
        (product.underlying.as_str(), product.expiry, product.strike),
        ("BTC", Some(1798185600000.), Some(85000.))
    );
    assert_eq!(
        (
            product.chain.as_deref(),
            product.index.as_deref(),
            product.settlement_price
        ),
        (Some("BTCUSDT"), Some("BTCUSDT"), None)
    );
    let ticker = &store.tickers()[0];
    assert_eq!(
        (
            ticker.last,
            ticker.mark,
            ticker.percentage,
            ticker.quote_volume
        ),
        (4520., 3845.503, 18.5, 9831.45)
    );
    assert_eq!(ticker.funding_rate, 0.);
    assert!(h.requests.is_empty());
    assert!(h.sockets.is_empty());
}
#[test]
fn private_start_uses_eapi_only_and_maps_signed_positions_and_currency_balances() {
    let mut h = started(true);
    assert!(
        h.requests
            .iter()
            .all(|r| r.url.starts_with("https://eapi.binance.com/eapi/"))
    );
    assert!(
        !h.paths()
            .iter()
            .any(|p| p.contains("leverage") || p.contains("dual") || p.contains("Algo"))
    );
    h.respond("/eapi/v1/marginAccount", 200, ACCOUNT);
    h.respond("/eapi/v1/position", 200, POSITIONS);
    h.respond("/eapi/v1/openOrders", 200, ORDERS);
    let store = h.engine.store();
    assert_eq!(store.balance().total, 10094.44662);
    assert_eq!(store.balance().free, 8725.92524);
    assert_eq!(store.currency_balances().unwrap()[0].currency, "USDT");
    let pos = &store.positions()[0];
    assert_eq!(pos.side, PositionSide::Short);
    assert_eq!(pos.contracts, 0.1);
    assert_eq!(pos.notional, 105.00138);
    assert_eq!(pos.leverage, 1.);
    let order = &store.orders()[0];
    assert_eq!(order.id, "4611875134427365000");
    assert_eq!(order.amount, 0.1);
    assert_eq!(order.filled, 0.02);
    assert_eq!(order.kind, OrderType::Limit);
}
#[test]
fn limit_post_only_uses_eapi_fields_and_dispatch_time_hmac() {
    let mut h = started(true);
    h.requests.clear();
    h.event(Event::Command(Command::PlaceOrders {
        command: 77,
        orders: vec![limit()],
    }));
    let request = h.take("/eapi/v1/order?");
    assert!(request.url.contains("symbol=BTC-261225-85000-C&side=BUY&type=LIMIT&quantity=0.13&price=1005&timeInForce=GTC&postOnly=true&clientOrderId=options-caller"), "{}", request.url);
    assert!(request.url.contains("recvWindow=5000"));
    assert!(request.url.contains("signature="));
    assert!(!request.url.contains("positionSide"));
    assert!(!request.url.contains("workingType"));
    assert_eq!(
        request
            .headers
            .iter()
            .find(|(k, _)| *k == "X-MBX-APIKEY")
            .unwrap()
            .1,
        "options-key"
    );
    h.event(Event::HttpResponse {
        request: request.id,
        response: safe_cex_engine::Response {
            status: 200,
            body: r#"{"orderId":4611875134427365001}"#,
            headers: "",
        },
    });
    assert_eq!(
        h.done.last(),
        Some(&(77, Ok("[\"4611875134427365001\"]".into())))
    );
}
#[test]
fn invalid_member_refuses_the_whole_batch_before_any_write() {
    for kind in [
        OrderType::Market,
        OrderType::StopLoss,
        OrderType::TrailingStopLoss,
    ] {
        let mut h = started(true);
        h.requests.clear();
        let mut invalid = limit();
        invalid.kind = kind;
        invalid.client_order_id = None;
        h.event(Event::Command(Command::PlaceOrders {
            command: 78,
            orders: vec![limit(), invalid],
        }));
        assert!(h.requests.is_empty());
        assert_eq!(h.failures.len(), 1);
        assert_eq!(h.failures[0].1.outcome, Some(Outcome::NotSent));
    }
}
#[test]
fn the_option_record_declares_eapi_limit_only_orders_and_refuses_before_any_write() {
    use safe_cex_engine::model::TimeInForce;
    use safe_cex_engine::{ErrorKind, OptionGreeksSource, OptionRfq};
    let mut h = started(true);
    let record = h.engine.venue().capabilities().options.expect("options");
    assert!(record.chain);
    assert_eq!(record.account_greeks, OptionGreeksSource::Venue);
    assert!(!record.iv_orders && !record.market_orders && !record.trigger_orders);
    assert!(record.resting_reduce_only);
    assert!(!record.native_amend);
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
    h.requests.clear();
    for (command, order, reason) in [
        (
            81,
            PlaceOrderOpts {
                kind: OrderType::Market,
                ..limit()
            },
            "accept limit orders only",
        ),
        (
            82,
            PlaceOrderOpts {
                implied_volatility: Some(0.55),
                ..limit()
            },
            "accept no implied-volatility price",
        ),
        (
            83,
            PlaceOrderOpts {
                stop_loss: Some(800.),
                ..limit()
            },
            "accept no trigger, stop-loss or take-profit order",
        ),
    ] {
        h.event(Event::Command(Command::PlaceOrders {
            command,
            orders: vec![order],
        }));
        let (id, error) = h.failures.pop().expect("refused");
        assert_eq!(id, command);
        assert_eq!(error.message, format!("Binance options {reason}"));
        assert_eq!(error.kind, Some(ErrorKind::Unsupported));
        assert_eq!(error.outcome, Some(Outcome::NotSent));
    }
    assert!(h.requests.is_empty());
}
#[test]
fn maximum_is_refused_without_splitting_or_reusing_client_identity() {
    let mut h = started(true);
    h.requests.clear();
    let mut order = limit();
    order.amount = 200.01;
    h.event(Event::Command(Command::PlaceOrders {
        command: 79,
        orders: vec![order],
    }));
    assert!(h.requests.is_empty());
    assert_eq!(h.failures[0].1.outcome, Some(Outcome::NotSent));
}
#[test]
fn malformed_orders_never_publish_or_clear_a_clean_snapshot() {
    let mut h = started(true);
    h.respond("/eapi/v1/openOrders", 200, ORDERS);
    let before = h.engine.store().orders().to_vec();
    let timer = h.timers.iter().find(|(_, at)| *at == 6000.).unwrap().0;
    h.now = 6000.;
    h.event(Event::TimerFired { timer });
    h.respond(
        "/eapi/v1/openOrders",
        200,
        &ORDERS.replace("PARTIALLY_FILLED", "UNRECOGNIZED"),
    );
    assert_eq!(h.engine.store().orders(), before.as_slice());
}
#[test]
fn option_streaming_refuses_without_creating_socket_or_http_work() {
    let mut h = started(false);
    h.event(Event::Command(Command::SubscribeOrderBook {
        symbol: SYMBOL.into(),
    }));
    assert!(h.sockets.is_empty());
    assert!(h.requests.is_empty());
    assert!(h.sent.is_empty());
    assert!(!h.engine.venue().books().any(|(symbol, _)| symbol == SYMBOL));
    assert!(
        h.errors
            .iter()
            .any(|e| e.contains("streaming is not supported"))
    );
}

#[test]
fn option_cancel_uses_native_id_and_quantity_ack_without_resending() {
    let mut h = started(true);
    h.respond("/eapi/v1/openOrders", 200, ORDERS);
    h.requests.clear();
    h.event(Event::Command(Command::CancelOrders {
        command: 80,
        ids: vec!["4611875134427365000".into()],
    }));
    let request = h.take("/eapi/v1/order?");
    assert!(
        request
            .url
            .contains("symbol=BTC-261225-85000-C&orderId=4611875134427365000&timestamp=")
    );
    h.reply(
        request.id,
        200,
        "",
        &ORDERS
            .trim_start_matches('[')
            .trim_end_matches(']')
            .replace("PARTIALLY_FILLED", "CANCELED"),
    );
    assert!(h.failures.is_empty(), "{:?}", h.failures);
    assert_eq!(
        h.engine.store().orders()[0].status,
        safe_cex_engine::model::OrderStatus::Canceled
    );
    assert!(h.requests.is_empty());
    assert_eq!(h.done.iter().filter(|(id, _)| *id == 80).count(), 1);
}
/// An algo's own option order the store holds no row of is cancelled by its named
/// symbol and Binance's order id (AGT-394); from any other caller it is refused unsent.
#[test]
fn an_own_option_order_never_listed_is_cancelled_by_its_named_symbol() {
    for own_orders in [true, false] {
        let mut h = started(true);
        h.respond("/eapi/v1/openOrders", 200, "[]");
        h.requests.clear();
        h.event(Event::Command(Command::CancelOrdersWithSymbols {
            command: 83,
            orders: vec![safe_cex_engine::model::CancelOrderRef {
                id: "4611875134427365001".into(),
                symbol: SYMBOL.into(),
            }],
            own_orders,
        }));
        if !own_orders {
            assert!(h.requests.is_empty(), "{:?}", h.requests);
            assert!(h.result(83).unwrap().is_err());
            continue;
        }
        let request = h.take("/eapi/v1/order?");
        assert!(
            request
                .url
                .contains("symbol=BTC-261225-85000-C&orderId=4611875134427365001&timestamp="),
            "{}",
            request.url
        );
        h.reply(
            request.id,
            200,
            "",
            &ORDERS
                .trim_start_matches('[')
                .trim_end_matches(']')
                .replace("4611875134427365000", "4611875134427365001")
                .replace("PARTIALLY_FILLED", "CANCELED"),
        );
        assert!(h.result(83).unwrap().is_ok(), "{:?}", h.result(83));
        assert!(h.engine.store().orders().is_empty());
        assert!(h.requests.is_empty());
    }
}
#[test]
fn option_cancel_all_uses_only_the_single_native_family() {
    let mut h = started(true);
    h.respond("/eapi/v1/openOrders", 200, ORDERS);
    h.requests.clear();
    h.event(Event::Command(Command::CancelSymbolOrders {
        command: 81,
        symbol: SYMBOL.into(),
    }));
    let request = h.take("/eapi/v1/allOpenOrders?");
    assert!(h.requests.is_empty());
    h.reply(request.id, 200, "", r#"{"code":0,"msg":"success"}"#);
    assert!(h.failures.is_empty(), "{:?}", h.failures);
    assert_eq!(h.done.iter().filter(|(id, _)| *id == 81).count(), 1);
    assert_eq!(
        h.engine.store().orders()[0].status,
        safe_cex_engine::model::OrderStatus::Canceled
    );
}
#[test]
fn fills_preserve_native_large_ids_and_negative_fee_is_a_charge() {
    let mut h = started(true);
    h.requests.clear();
    h.event(Event::Command(Command::Query {
        command: 82,
        query: safe_cex_engine::Query::Fills {
            symbol: Some(SYMBOL.into()),
            order_id: Some("4611875134427365000".into()),
            from_ms: None,
            to_ms: None,
            limit: Some(100),
        },
    }));
    h.respond("/eapi/v1/userTrades",200,r#"[{"id":"4611875134427365000","tradeId":239,"orderId":"4611875134427365000","symbol":"BTC-261225-85000-C","side":"BUY","price":"100","quantity":"1","fee":"-1.04378629","quoteAsset":"USDT","liquidity":"TAKER","time":1592465880683}]"#);
    let result = h
        .done
        .iter()
        .find(|(id, _)| *id == 82)
        .unwrap()
        .1
        .as_ref()
        .unwrap();
    assert!(result.contains("\"orderId\":\"4611875134427365000\""));
    assert!(result.contains("\"commission\":1.04378629"));
    assert!(result.contains("\"timestamp\":1592465880.683"));
    assert!(result.contains("\"maker\":false"));
}
#[test]
fn unknown_write_needs_a_fresh_clean_primary_orders_read() {
    let mut h = started(true);
    let stale = h.take("/eapi/v1/openOrders");
    h.requests.clear();
    h.event(Event::Command(Command::PlaceOrders {
        command: 90,
        orders: vec![limit()],
    }));
    let post = h.take("/eapi/v1/order?");
    h.reply(post.id, 503, "", "Service Unavailable");
    assert_eq!(
        h.failures
            .iter()
            .find(|(id, _)| *id == 90)
            .unwrap()
            .1
            .outcome,
        Some(Outcome::Unknown)
    );
    h.event(Event::Command(Command::PlaceOrders {
        command: 91,
        orders: vec![limit()],
    }));
    assert!(!h.has_request("/eapi/v1/order?"));
    assert_eq!(h.failures.last().unwrap().1.outcome, Some(Outcome::NotSent));
    h.reply(stale.id, 200, "", "[]");
    let fresh = h.take("/eapi/v1/openOrders");
    h.event(Event::Command(Command::PlaceOrders {
        command: 92,
        orders: vec![limit()],
    }));
    assert!(!h.has_request("/eapi/v1/order?"));
    h.reply(fresh.id, 200, "", "[]");
    h.event(Event::Command(Command::PlaceOrders {
        command: 93,
        orders: vec![limit()],
    }));
    assert!(h.has_request("/eapi/v1/order?"));
}
#[test]
fn incomplete_fresh_orders_does_not_release_an_uncertain_placement() {
    let mut h = started(true);
    let stale = h.take("/eapi/v1/openOrders");
    h.requests.clear();
    h.event(Event::Command(Command::PlaceOrders {
        command: 94,
        orders: vec![limit()],
    }));
    let post = h.take("/eapi/v1/order?");
    h.reply(post.id, 503, "", "Service Unavailable");
    h.reply(stale.id, 200, "", "[]");
    h.respond(
        "/eapi/v1/openOrders",
        200,
        &ORDERS.replace("PARTIALLY_FILLED", "UNKNOWN_STATUS"),
    );
    h.event(Event::Command(Command::PlaceOrders {
        command: 95,
        orders: vec![limit()],
    }));
    assert!(!h.has_request("/eapi/v1/order?"));
    assert_eq!(h.failures.last().unwrap().1.outcome, Some(Outcome::NotSent));
}
#[test]
fn history_rejects_wrong_symbol_and_never_publishes_into_live_store() {
    let mut h = started(true);
    h.requests.clear();
    let before = h.engine.store().orders().to_vec();
    h.event(Event::Command(Command::Query {
        command: 96,
        query: safe_cex_engine::Query::OrderHistory {
            symbol: Some(SYMBOL.into()),
            from_ms: None,
            to_ms: None,
            limit: Some(100),
        },
    }));
    h.respond(
        "/eapi/v1/historyOrders",
        200,
        &ORDERS.replace(SYMBOL, "OTHER-OPTION"),
    );
    assert!(h.done.iter().find(|(id, _)| *id == 96).unwrap().1.is_err());
    assert_eq!(h.engine.store().orders(), before.as_slice());
}

#[test]
fn completed_cancel_cannot_resurrect_on_a_later_stale_replica() {
    let mut h = started(true);
    h.respond("/eapi/v1/openOrders", 200, ORDERS);
    h.event(Event::Command(Command::CancelOrders {
        command: 97,
        ids: vec!["4611875134427365000".into()],
    }));
    h.respond(
        "/eapi/v1/order?",
        200,
        &ORDERS
            .trim_start_matches('[')
            .trim_end_matches(']')
            .replace("PARTIALLY_FILLED", "CANCELED"),
    );
    let timer = h.timers.iter().find(|(_, at)| *at == 6000.).unwrap().0;
    h.now = 6000.;
    h.event(Event::TimerFired { timer });
    h.respond("/eapi/v1/openOrders", 200, ORDERS);
    assert!(
        !h.engine
            .store()
            .orders()
            .iter()
            .any(|o| o.id == "4611875134427365000"
                && o.status == safe_cex_engine::model::OrderStatus::Open)
    );
}

#[test]
fn option_chain_joins_two_fresh_caller_owned_observations() {
    let mut h = started(false);
    h.event(Event::Command(Command::FetchOptionChain {
        command: 101,
        query: safe_cex_engine::model::OptionChainQuery {
            underlying: "BTC".into(),
            chain: None,
            expiry: None,
            right: None,
            strike_min: None,
            strike_max: None,
        },
    }));
    h.respond("/eapi/v1/ticker", 200, DAILY);
    assert!(!h.done.iter().any(|(id, _)| *id == 101));
    h.respond("/eapi/v1/mark",200,r#"[{"symbol":"BTC-261225-85000-C","markPrice":"3845.503","markIV":"0.36","bidIV":"0.35","askIV":"-1","delta":"0.44767474","gamma":"0.00003129","vega":"137.16680603","theta":"-37.86983988","highPriceLimit":"6100","lowPriceLimit":"1600","riskFreeInterest":"0.0295"}]"#);
    let result = h
        .done
        .iter()
        .find(|(id, _)| *id == 101)
        .unwrap()
        .1
        .as_ref()
        .unwrap();
    assert!(result.contains("\"right\":\"call\""));
    assert!(
        result.contains("\"chain\":\"BTCUSDT\",\"index\":\"BTCUSDT\",\"settlementPrice\":null")
    );
    assert!(result.contains("\"isInverse\":false"));
    let rows: Vec<serde_json::Value> = serde_json::from_str(result).unwrap();
    // A chain row is a market and an ordinary ticker carrying `option`.
    assert!(rows[0].get("quote").is_none());
    assert_eq!(
        rows[0]["ticker"],
        serde_json::json!({
            "id":"BTC-261225-85000-C", "symbol":"BTC-261225-85000-C", "bid":3885.0, "ask":3930.0,
            "last":4520.0, "mark":3845.503, "index":81565.34009019, "percentage":18.5,
            "openInterest":0.0, "fundingRate":0.0, "fundingTime":0.0, "volume":2.22,
            "quoteVolume":9831.45,
            "option":{
                // Binance's -1 ask IV is no quote; its ticker carries no touch sizes.
                "markIv":0.36, "bidIv":0.35, "askIv":null, "bidSize":null, "askSize":null,
                "underlyingPrice":81565.34009019, "forwardPrice":null,
                "minPrice":1600.0, "maxPrice":6100.0,
                "greeks":{"delta":0.44767474, "gamma":0.00003129, "vega":137.16680603,
                    "theta":-37.86983988, "rho":null, "convention":"bsQuote",
                    "units":"Black-Scholes per 1 unit of the underlying, in the premium asset: vega per 1 vol point, theta per calendar day"}
            }
        })
    );
    assert!(h.requests.is_empty());
    assert!(h.sockets.is_empty());
}
#[test]
fn an_unqualified_option_chain_query_before_the_catalogue_loads_is_refused_before_sending() {
    let mut h = Harness::started(Options {
        variant: Variant::Options,
        public_data_only: true,
        ..Options::default()
    });
    h.requests.clear();
    h.event(Event::Command(Command::FetchOptionChain {
        command: 105,
        query: safe_cex_engine::model::OptionChainQuery {
            underlying: "BTC".into(),
            chain: None,
            expiry: None,
            right: None,
            strike_min: None,
            strike_max: None,
        },
    }));
    let (_, error) = h.failures.iter().find(|(id, _)| *id == 105).unwrap();
    assert_eq!(error.kind, Some(safe_cex_engine::ErrorKind::InvalidInput));
    assert_eq!(error.outcome, Some(safe_cex_engine::Outcome::NotSent));
    assert!(!h.has_request("/eapi/v1/ticker"), "nothing is sent");
}
#[test]
fn option_chains_list_each_chain_with_its_expiries_without_io() {
    let mut h = started(false);
    h.event(Event::Command(Command::FetchOptionChains { command: 104 }));
    let result = h
        .done
        .iter()
        .find(|(id, _)| *id == 104)
        .unwrap()
        .1
        .as_ref()
        .unwrap();
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(result).unwrap(),
        serde_json::json!([{"chain":"BTCUSDT","underlying":"BTC","index":"BTCUSDT",
            "premiumAsset":"USDT","settleAsset":"USDT","expiries":[1798185600000.0]}])
    );
    assert!(h.requests.is_empty());
}
#[test]
fn expired_chain_does_not_issue_a_second_observation_or_complete_a_reused_id() {
    let mut h = started(false);
    h.event(Event::Command(Command::FetchOptionChain {
        command: 102,
        query: safe_cex_engine::model::OptionChainQuery {
            underlying: "BTC".into(),
            chain: None,
            expiry: None,
            right: None,
            strike_min: None,
            strike_max: None,
        },
    }));
    let first = h.take("/eapi/v1/ticker");
    h.now += 20_001.;
    h.reply(first.id, 200, "", DAILY);
    assert!(!h.has_request("/eapi/v1/mark"));
    assert_eq!(h.done.iter().filter(|(id, _)| *id == 102).count(), 1);
    h.event(Event::Command(Command::FetchOptionChains { command: 102 }));
    assert_eq!(h.done.iter().filter(|(id, _)| *id == 102).count(), 2);
}
#[test]
fn account_greeks_use_the_selected_read_identity_and_exact_native_units() {
    let mut options = keyed(Variant::Options, "primary-key", "primary-secret");
    options.read_credentials = Some(safe_cex_engine::ReadCredentials {
        key: "read-key".into(),
        secret: "read-secret".into(),
        passphrase: None,
    });
    let mut h = Harness::started(options);
    h.respond("/eapi/v1/exchangeInfo", 200, INFO);
    h.event(Event::Command(Command::FetchAccountGreeks { command: 103 }));
    let candidates: Vec<_> = h
        .requests
        .iter()
        .filter(|r| r.url.contains("/marginAccount?"))
        .collect();
    assert_eq!(candidates.len(), 2);
    assert!(candidates.iter().all(|r| {
        r.headers
            .iter()
            .any(|(k, v)| *k == "X-MBX-APIKEY" && v == "read-key")
    }));
    let request = candidates.last().unwrap().id;
    h.reply(request,200,"",r#"{"greek":[{"underlying":"BTCUSDT","delta":"-0.05","gamma":"-0.002","theta":"-0.05","vega":"-0.002"}]}"#);
    let result = h
        .done
        .iter()
        .find(|(id, _)| *id == 103)
        .unwrap()
        .1
        .as_ref()
        .unwrap();
    assert!(result.contains("\"underlying\":\"BTC\""));
    assert!(result.contains("\"delta\":-0.05"));
    assert!(result.contains("\"rho\":null"));
    assert!(result.contains("\"convention\":\"unmeasured\""));
    assert!(result.contains("scale not measured"));
}
#[test]
fn a_new_orders_census_cannot_decrease_observed_cumulative_fill() {
    let mut h = started(true);
    h.respond("/eapi/v1/openOrders", 200, ORDERS);
    let timer = h.timers.iter().find(|(_, at)| *at == 6000.).unwrap().0;
    h.now = 6000.;
    h.event(Event::TimerFired { timer });
    h.respond("/eapi/v1/openOrders", 200, &ORDERS.replace("0.02", "0.01"));
    assert_eq!(h.engine.store().orders()[0].filled, 0.02);
}

#[test]
fn consumed_nonfinite_poll_recovers_on_a_genuine_finite_callback_without_early_io() {
    for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
        let mut h = started(false);
        let timer = h.timers.iter().find(|(_, at)| *at == 6000.).unwrap().0;
        h.now = bad;
        h.event(Event::TimerFired { timer });
        assert!(h.requests.is_empty());
        assert!(h.timers.iter().all(|(_, at)| at.is_finite()));
        h.now = 2000.;
        h.event(Event::Command(Command::SetTickerSymbols {
            symbols: vec![SYMBOL.into()],
        }));
        assert!(h.requests.is_empty());
        assert_eq!(h.timers.iter().filter(|(_, at)| *at == 7000.).count(), 1);
        h.event(Event::Command(Command::SetTickerSymbols {
            symbols: vec![SYMBOL.into()],
        }));
        assert_eq!(h.timers.iter().filter(|(_, at)| *at == 7000.).count(), 1);
    }
}

#[test]
fn cumulative_fill_evidence_survives_an_intervening_empty_census() {
    let mut h = started(true);
    h.respond("/eapi/v1/openOrders", 200, ORDERS);
    let timer = h.timers.iter().find(|(_, at)| *at == 6000.).unwrap().0;
    h.now = 6000.;
    h.event(Event::TimerFired { timer });
    h.respond("/eapi/v1/openOrders", 200, "[]");
    assert!(h.engine.store().orders().is_empty());
    let timer = h.timers.iter().find(|(_, at)| *at == 11000.).unwrap().0;
    h.now = 11000.;
    h.event(Event::TimerFired { timer });
    h.respond("/eapi/v1/openOrders", 200, &ORDERS.replace("0.02", "0.01"));
    assert!(h.engine.store().orders().is_empty());
}

#[test]
fn chain_sorts_expiry_then_strike_then_call_before_put() {
    let (prefix, rows) = INFO.split_once("\"optionSymbols\":[").unwrap();
    let row = rows.strip_suffix("]}").unwrap();
    let put = row
        .replace("BTC-261225-85000-C", "BTC-261225-85000-P")
        .replace("\"CALL\"", "\"PUT\"");
    let late = row
        .replace("BTC-261225-85000-C", "BTC-271225-85000-C")
        .replace("1798185600000", "1829721600000");
    let low = row
        .replace("BTC-261225-85000-C", "BTC-261225-80000-C")
        .replace("85000.000", "80000.000");
    let info = format!("{prefix}\"optionSymbols\":[{late},{put},{row},{low}]}}");
    let mut h = Harness::started(Options {
        variant: Variant::Options,
        public_data_only: true,
        ..Options::default()
    });
    h.respond("/eapi/v1/exchangeInfo", 200, &info);
    h.respond("/eapi/v1/ticker", 200, DAILY);
    h.respond("/eapi/v1/mark", 200, MARK);
    h.event(Event::Command(Command::FetchOptionChain {
        command: 104,
        query: safe_cex_engine::model::OptionChainQuery {
            underlying: "BTC".into(),
            chain: None,
            expiry: None,
            right: None,
            strike_min: None,
            strike_max: None,
        },
    }));
    h.respond("/eapi/v1/ticker", 200, DAILY);
    let mark = |symbol: &str| {
        format!(
            r#"{{"symbol":"{symbol}","markPrice":"100","markIV":"0.3","bidIV":"0.2","askIV":"0.4"}}"#
        )
    };
    let marks = format!(
        "[{}]",
        [
            "BTC-271225-85000-C",
            "BTC-261225-85000-P",
            "BTC-261225-85000-C",
            "BTC-261225-80000-C"
        ]
        .map(mark)
        .join(",")
    );
    h.respond("/eapi/v1/mark", 200, &marks);
    let result = h
        .done
        .iter()
        .find(|(id, _)| *id == 104)
        .unwrap()
        .1
        .as_ref()
        .unwrap();
    let indexes = [
        "BTC-261225-80000-C",
        "BTC-261225-85000-C",
        "BTC-261225-85000-P",
        "BTC-271225-85000-C",
    ]
    .map(|s| result.find(s).unwrap());
    assert!(indexes.windows(2).all(|w| w[0] < w[1]));
}

#[test]
fn catalogue_skips_an_invalid_listing_without_hiding_valid_option_markets() {
    let envelope: serde_json::Value = serde_json::from_str(INFO).unwrap();
    let valid = &envelope["optionSymbols"][0];
    let mut unknown_right = valid.clone();
    unknown_right["side"] = "UNKNOWN".into();
    let mut missing_lot = valid.clone();
    missing_lot["filters"][1]["filterType"] = "UNKNOWN".into();
    let mut unknown_underlying = valid.clone();
    unknown_underlying["underlying"] = "UNKNOWN".into();
    let mut inverted_bounds = valid.clone();
    inverted_bounds["filters"][1]["minQty"] = "201".into();
    for invalid in [
        serde_json::json!({}),
        unknown_right,
        missing_lot,
        unknown_underlying,
        inverted_bounds,
    ] {
        let mut h = Harness::started(Options {
            variant: Variant::Options,
            public_data_only: true,
            ..Options::default()
        });
        h.engine.set_log_level(safe_cex_engine::Level::Debug);
        let mut body = envelope.clone();
        body["optionSymbols"] = serde_json::json!([invalid, valid]);
        let body = body.to_string();
        h.respond("/eapi/v1/exchangeInfo", 200, &body);
        assert_eq!(h.engine.store().markets().len(), 1);
        assert_eq!(h.engine.store().markets()[0].symbol, SYMBOL);
        assert_eq!(h.engine.store().derivative_products().unwrap()[0].market, 0);
        let skipped: Vec<_> = h
            .events
            .iter()
            .filter(|e| e.code == safe_cex_engine::log::code::ROW_SKIPPED)
            .collect();
        assert_eq!(skipped.len(), 1);
        assert_eq!(skipped[0].level, safe_cex_engine::Level::Debug);
        assert!(skipped[0].fields.is_empty());
        assert!(h.paths().iter().any(|p| p.contains("/eapi/v1/ticker")));
    }
}

#[test]
fn native_positions_publish_their_fixed_leverage_setting_after_complete_decode() {
    let mut h = started(true);
    h.respond("/eapi/v1/position", 200, POSITIONS);
    let setting = h
        .engine
        .store()
        .setting(SYMBOL)
        .expect("native Options position setting");
    assert_eq!(setting.leverage, 1.);
    assert_eq!(setting.margin_type, None);
}

#[test]
fn advertised_option_commands_cross_the_compiled_json_ingress() {
    for (wire, path) in [
        (
            r#"{"op":"fetchOptionChain","command":901,"query":{"underlying":"BTC"}}"#,
            Some("/eapi/v1/ticker"),
        ),
        (r#"{"op":"fetchOptionChains","command":901}"#, None),
        (
            r#"{"op":"fetchAccountGreeks","command":901}"#,
            Some("/eapi/v1/marginAccount"),
        ),
    ] {
        let mut h = started(true);
        h.requests.clear();
        let command = safe_cex_engine::command::decode_command(wire)
            .expect("advertised Options command must be present in isolated Binance ingress");
        h.event(Event::Command(command));
        if let Some(path) = path {
            assert_eq!(h.requests.len(), 1);
            assert!(h.requests[0].url.contains(path));
            assert_eq!(h.requests[0].method, safe_cex_engine::Method::Get);
        } else {
            assert!(h.requests.is_empty());
            assert_eq!(h.done.len(), 1);
            assert_eq!(h.done[0].0, 901);
            assert!(h.done[0].1.is_ok());
        }
    }
}

#[test]
fn a_refused_key_fails_the_start_instead_of_polling() {
    let mut h = started(true);
    h.expect_startup_failure = true;
    h.respond(
        "/eapi/v1/marginAccount",
        401,
        r#"{"code":-2015,"msg":"Invalid API-key, IP, or permissions for action."}"#,
    );
    assert_eq!(h.startup_failures.len(), 1, "{:?}", h.startup_failures);
    assert_eq!(h.startup_failures[0].venue_code.as_deref(), Some("-2015"));
    let notice = h
        .events
        .iter()
        .find(|event| event.code == safe_cex_engine::log::code::AUTH_REJECTED)
        .expect("auth refusal");
    assert!(
        notice.fields.contains(&("venueCode", "-2015".into())),
        "{notice:?}"
    );
}

#[test]
fn window_fills_with_no_limit_flag_a_full_page() {
    let mut h = started(true);
    h.requests.clear();
    h.event(Event::Command(Command::Query {
        command: 83,
        query: safe_cex_engine::Query::Fills {
            symbol: Some(SYMBOL.into()),
            order_id: None,
            from_ms: Some(1_592_000_000_000.0),
            to_ms: Some(1_593_000_000_000.0),
            limit: None,
        },
    }));
    let request = h.take("/eapi/v1/userTrades");
    assert!(request.url.contains("limit=1000"), "{}", request.url);
    let rows = (1..=1000)
        .map(|n| format!(r#"{{"id":"{n}","tradeId":{n},"orderId":"4611875134427365000","symbol":"BTC-261225-85000-C","side":"BUY","price":"100","quantity":"1","fee":"-1","quoteAsset":"USDT","liquidity":"TAKER","time":1592465880683}}"#))
        .collect::<Vec<_>>()
        .join(",");
    h.reply(request.id, 200, "", &format!("[{rows}]"));
    assert!(
        h.done
            .iter()
            .any(|(id, result)| *id == 83 && result.is_ok())
    );
    assert!(h.command_notices.contains(&(83, "incomplete")));
}

#[test]
fn positions_scale_mark_greeks_to_the_signed_size_and_keep_unknown_apart_from_zero() {
    let info = INFO.replace(
        r#""expiryDate":1798185600000,"#,
        r#""expiryDate":1798185600000,"unit":1,"#,
    );
    let mut h = Harness::started(keyed(Variant::Options, "options-key", "options-secret"));
    h.respond("/eapi/v1/exchangeInfo", 200, &info);
    h.respond("/eapi/v1/ticker", 200, DAILY);
    h.respond(
        "/eapi/v1/mark",
        200,
        r#"[{"symbol":"BTC-261225-85000-C","markPrice":"1050","markIV":"0.36","bidIV":"0.35","askIV":"-1","delta":"0.44767474","gamma":"0.00003129","vega":"137.16680603","theta":"-37.86983988"}]"#,
    );
    h.respond("/eapi/v1/marginAccount", 200, ACCOUNT);
    // `/eapi/v1/position` docs: `markValue` is the premium value, `markPrice` × quantity.
    h.respond(
        "/eapi/v1/position",
        200,
        r#"[{"symbol":"BTC-261225-85000-C","side":"SHORT","quantity":"-0.1","entryPrice":"1000","markValue":"105.00","markPrice":"1050","unrealizedPNL":"-5.00"}]"#,
    );
    let store = h.engine.store();
    let position = &store.positions()[0];
    assert_eq!(position.notional, 105.0, "premium value, not exposure");
    assert_eq!(position.leverage, 1.0);
    let option = &store.position_options().unwrap()[0];
    assert_eq!(option.position_id, position.id);
    assert_eq!(option.mark, Some(1050.0));
    assert_eq!(option.mark_iv, Some(0.36));
    assert_eq!(
        option.maintenance_margin, None,
        "Binance publishes none per position"
    );
    assert_eq!(option.settlement, None, "live");
    let greeks = option.greeks.as_ref().unwrap();
    let close = |value: Option<f64>, expected: f64| (value.unwrap() - expected).abs() < 1e-12;
    // A short 0.1 BTC position: each per-unit greek times -0.1 underlying units.
    assert!(close(greeks.delta, -0.044767474), "{greeks:?}");
    assert!(close(greeks.gamma, -0.000003129), "{greeks:?}");
    assert!(close(greeks.vega, -13.716680603), "{greeks:?}");
    assert!(close(greeks.theta, 3.786983988), "{greeks:?}");
    assert_eq!(greeks.rho, None);
    assert_eq!(
        greeks.convention,
        safe_cex_engine::model::GreekConvention::BsQuote
    );
}

#[test]
fn positions_without_a_contract_unit_or_mark_publish_no_greeks_and_no_value() {
    let mut h = started(true);
    h.respond("/eapi/v1/marginAccount", 200, ACCOUNT);
    h.respond(
        "/eapi/v1/position",
        200,
        &POSITIONS.replace(r#""entryPrice""#, r#""markPrice":"0","entryPrice""#),
    );
    let option = h.engine.store().position_options().unwrap()[0].clone();
    assert_eq!(option.greeks, None, "no listed unit, no greeks in it");
    assert_eq!(option.mark, None, "a mark of 0 is no quote");
    assert_eq!(option.mark_iv, None);
    let frame = h.engine.snapshot_frame(h.now);
    let (_, positions) = safe_cex_engine::wire::sections(frame)
        .find(|(kind, _)| *kind == safe_cex_engine::wire::section::POSITIONS)
        .unwrap();
    // Revision 2: count, market, enums, padding, entry price, then notional.
    let notional = f64::from_le_bytes(positions[24..32].try_into().unwrap());
    assert!(notional.is_nan(), "unknown premium value, never zero");
}

const READ_TOKEN: &str = "01234567-89ab-4def-8123-456789abcdef-000000000001";
/// Asks for a causal read of `SYMBOL`; only a read released after this can answer.
fn ask_for_cover(h: &mut Harness) {
    h.event(Event::Command(Command::Venue {
        command: 900,
        action: safe_cex_engine::VenueAction::RefreshOrdersWithToken {
            symbols: Some(vec![SYMBOL.into()]),
            token: READ_TOKEN.into(),
        },
    }));
    assert!(!h.failures.iter().any(|(id, _)| *id == 900), "refused");
}
fn covered(h: &mut Harness) -> bool {
    use safe_cex_engine::wire::{section, sections};
    sections(h.engine.snapshot_frame(h.now)).any(|(kind, _)| kind == section::ORDERS_READ_TOKEN)
}
#[test]
fn a_complete_orders_read_answers_a_causal_ask() {
    let mut h = started(true);
    h.respond("/eapi/v1/openOrders", 200, ORDERS);
    assert!(!covered(&mut h));
    ask_for_cover(&mut h);
    assert!(!covered(&mut h), "nothing answered yet");
    h.respond("/eapi/v1/openOrders", 200, ORDERS);
    assert!(covered(&mut h));
    assert_eq!(h.engine.store().orders().len(), 1);
}
#[test]
fn a_read_released_before_the_ask_does_not_answer_it() {
    let mut h = started(true);
    let earlier = h.take("/eapi/v1/openOrders");
    ask_for_cover(&mut h);
    h.reply(earlier.id, 200, "", ORDERS);
    assert!(!covered(&mut h));
    h.respond("/eapi/v1/openOrders", 200, ORDERS);
    assert!(covered(&mut h));
}
#[test]
fn a_failed_or_partly_unreadable_orders_read_never_covers() {
    let unreadable = ORDERS.replace("PARTIALLY_FILLED", "UNKNOWN_STATUS");
    let unnamed = ORDERS.replace("BTC-261225-85000-C", "");
    for (status, body) in [
        (503, "Service Unavailable"),
        (200, r#"{"code":-1000,"msg":"unknown"}"#),
        (200, unreadable.as_str()),
        (200, unnamed.as_str()),
    ] {
        let mut h = started(true);
        h.respond("/eapi/v1/openOrders", 200, "[]");
        ask_for_cover(&mut h);
        h.respond("/eapi/v1/openOrders", status, body);
        assert!(!covered(&mut h), "{status} {body}");
    }
}
#[test]
fn an_order_placed_after_the_read_started_leaves_it_without_a_cover() {
    let mut h = started(true);
    h.respond("/eapi/v1/openOrders", 200, "[]");
    ask_for_cover(&mut h);
    let read = h.take("/eapi/v1/openOrders");
    h.event(Event::Command(Command::PlaceOrders {
        command: 901,
        orders: vec![limit()],
    }));
    h.respond("/eapi/v1/order?", 200, r#"{"orderId":4611875134427365001}"#);
    h.reply(read.id, 200, "", "[]");
    assert!(!covered(&mut h), "the list may predate the placed order");
    h.advance(5_000.0);
    h.respond(
        "/eapi/v1/openOrders",
        200,
        &ORDERS.replace("4611875134427365000", "4611875134427365001"),
    );
    assert!(covered(&mut h), "the next read lists it");
    assert!(h.engine.store().order("4611875134427365001").is_some());
}
/// The cover speaks only for carried contracts, so an order on another neither blocks it nor counts.
#[test]
fn an_order_on_an_uncarried_contract_leaves_the_carried_ones_covered() {
    let mut h = started(true);
    h.respond("/eapi/v1/openOrders", 200, "[]");
    ask_for_cover(&mut h);
    let uncarried = ORDERS.replace("BTC-261225-85000-C", "BTC-261225-1-C");
    h.respond("/eapi/v1/openOrders", 200, &uncarried);
    assert!(covered(&mut h));
    assert!(h.engine.store().orders().is_empty(), "never claimed");
}
