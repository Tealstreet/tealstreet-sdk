//! USD-M and COIN-M limit amends use Binance's native modify, which keeps the
//! original order when it refuses the new price or size.
//! https://developers.binance.com/en/docs/catalog/core-trading-derivatives-trading-usd-s-m-futures/api/rest-api/trade#modify-order
//! https://developers.binance.com/en/docs/catalog/core-trading-derivatives-trading-coin-m-futures/api/rest-api/trade#modify-order
use support::Options;
mod support;

use safe_cex_engine::error::Outcome;
use safe_cex_engine::model::OrderStatus;
use safe_cex_engine::{Command, Event, Method};
use safe_cex_venue_binance::Variant;
use support::Harness;

const COIN_INFO: &str = r#"{"symbols":[{"symbol":"BTCUSD_PERP","status":"TRADING","baseAsset":"BTC","quoteAsset":"USD","marginAsset":"BTC","contractType":"PERPETUAL","contractSize":100,"filters":[{"filterType":"PRICE_FILTER","tickSize":"0.1"},{"filterType":"LOT_SIZE","stepSize":"1","minQty":"1","maxQty":"100"},{"filterType":"MARKET_LOT_SIZE","stepSize":"1","minQty":"1","maxQty":"100"}]}]}"#;

const BOTH: [Variant; 2] = [Variant::UsdM, Variant::CoinM];

fn symbol(variant: Variant) -> &'static str {
    if variant == Variant::CoinM {
        "BTCUSD_PERP"
    } else {
        "BTCUSDT"
    }
}
fn path(variant: Variant) -> &'static str {
    if variant == Variant::CoinM {
        "/dapi/v1/order"
    } else {
        "/fapi/v1/order"
    }
}
fn base(variant: Variant) -> f64 {
    if variant == Variant::CoinM {
        9000.0
    } else {
        100.0
    }
}
fn same_order_code(variant: Variant) -> i64 {
    if variant == Variant::CoinM {
        -4197
    } else {
        -5027
    }
}
fn modify_limit_code(variant: Variant) -> i64 {
    if variant == Variant::CoinM {
        -4198
    } else {
        -5026
    }
}

/// Order 12 rests: BUY 7 at the base price with 2 filled. `tif` is its time in force.
fn ready_with(variant: Variant, tif: &str, reduce_only: bool) -> Harness {
    ready_inner(variant, tif, reduce_only, "BUY", "[]")
}
fn ready_with_algo(variant: Variant, algo: &str) -> Harness {
    ready_inner(variant, "GTC", false, "BUY", algo)
}
/// A resting post-only (GTX) limit on `side`, with the startup refresh answered.
fn ready_post_only(variant: Variant, side: &str) -> Harness {
    let mut h = ready_inner(variant, "GTX", false, side, "[]");
    settle_startup_refresh_on(&mut h, variant, side);
    h
}
fn ready_inner(variant: Variant, tif: &str, reduce_only: bool, side: &str, algo: &str) -> Harness {
    let mut h = Harness::started(Options {
        variant,
        key: Some("api-key".into()),
        secret: Some("secret".into()),
        ..Options::default()
    });
    let symbol = symbol(variant);
    let price = base(variant);
    let order = format!(
        r#"[{{"symbol":"{symbol}","orderId":12,"clientOrderId":"maker","price":"{price}","origQty":"7","executedQty":"2","type":"LIMIT","side":"{side}","status":"PARTIALLY_FILLED","timeInForce":"{tif}","reduceOnly":{reduce_only}}}]"#
    );
    if variant == Variant::CoinM {
        h.respond("/dapi/v1/exchangeInfo", 200, COIN_INFO);
        h.respond("/dapi/v2/leverageBracket", 200, "[]");
        h.respond("/dapi/v1/ticker/24hr", 200, r#"[{"symbol":"BTCUSD_PERP","lastPrice":"10000","bidPrice":"9999","askPrice":"10001","priceChangePercent":"0","volume":"1","quoteVolume":"10000","baseVolume":"1"}]"#);
        h.respond(
            "/dapi/v1/ticker/bookTicker",
            200,
            r#"[{"symbol":"BTCUSD_PERP","bidPrice":"9999","askPrice":"10001"}]"#,
        );
        h.respond("/dapi/v1/premiumIndex", 200, r#"[{"symbol":"BTCUSD_PERP","markPrice":"10000","indexPrice":"10000","lastFundingRate":"0","nextFundingTime":100000}]"#);
        h.respond("/dapi/v1/listenKey", 200, r#"{"listenKey":"coin-key"}"#);
        h.respond(
            "/dapi/v1/positionSide/dual",
            200,
            r#"{"dualSidePosition":false}"#,
        );
        h.respond("/dapi/v1/positionRisk", 200, r#"[{"symbol":"BTCUSD_PERP","positionSide":"BOTH","positionAmt":"7","entryPrice":"9000","markPrice":"10000","unRealizedProfit":"0","liquidationPrice":"7000","leverage":"20","marginType":"cross","isolatedMargin":"0"}]"#);
        h.respond("/dapi/v1/account", 200, r#"{"assets":[]}"#);
        h.respond("/dapi/v1/openOrders", 200, &order);
        h.respond("/dapi/v1/openAlgoOrders", 200, algo);
        let socket = h.socket("/ws/coin-key").unwrap();
        h.event(Event::WsOpened { socket });
    } else {
        h.respond("/fapi/v1/exchangeInfo", 200, support::EXCHANGE_INFO);
        h.respond("/fapi/v1/leverageBracket", 200, "[]");
        h.respond("/fapi/v1/ticker/24hr", 200, support::DAILY);
        h.respond("/fapi/v1/ticker/bookTicker", 200, support::BOOK_TICKERS);
        h.respond("/fapi/v1/premiumIndex", 200, support::PREMIUM);
        h.respond("/fapi/v1/listenKey", 200, r#"{"listenKey":"private-key"}"#);
        h.respond(
            "/fapi/v1/positionSide/dual",
            200,
            r#"{"dualSidePosition":false}"#,
        );
        h.respond("/fapi/v3/positionRisk", 200, r#"[{"symbol":"BTCUSDT","positionSide":"BOTH","positionAmt":"7","entryPrice":"100","markPrice":"100","unRealizedProfit":"0","leverage":"20","marginType":"cross","notional":"700","liquidationPrice":"50"}]"#);
        h.respond("/fapi/v1/symbolConfig", 200, "[]");
        h.respond("/fapi/v3/account", 200, r#"{"assets":[]}"#);
        h.respond("/fapi/v1/openOrders", 200, &order);
        h.respond("/fapi/v1/openAlgoOrders", 200, algo);
        let socket = h.socket("/private/ws").unwrap();
        h.event(Event::WsOpened { socket });
    }
    h.answer_open_reads();
    h.requests.clear();
    h
}
fn ready(variant: Variant) -> Harness {
    ready_with(variant, "GTC", false)
}
fn page_from(source: &mut Harness, variant: Variant) -> Harness {
    let mut engine = support::engine(Options {
        variant,
        key: Some("api-key".into()),
        secret: Some("secret".into()),
        ..Options::default()
    });
    engine.set_frame_fed().unwrap();
    let mut page = Harness::from_engine(engine);
    page.respond(
        &path(variant).replace("/order", "/exchangeInfo"),
        200,
        if variant == Variant::CoinM {
            COIN_INFO
        } else {
            support::EXCHANGE_INFO
        },
    );
    page.now = source.now;
    let frame = source.engine.snapshot_frame(source.now).to_vec();
    page.engine.apply_frame(page.now, &frame, true).unwrap();
    page.collect();
    assert!(page.requests.is_empty(), "{:?}", page.paths());
    assert!(page.sockets.is_empty());
    page
}

fn uncertain_page(variant: Variant) -> (Harness, Harness) {
    let mut source = ready(variant);
    let mut page = page_from(&mut source, variant);
    amend(&mut page, 91, Some(base(variant) + 1.0), Some(8.0));
    let modify = take_modify(&mut page, variant);
    assert!(page.requests.is_empty(), "one write only");
    page.event(Event::HttpFailed {
        request: modify.id,
        error: "disconnect",
    });
    assert_eq!(failure(&page, 91).outcome, Some(Outcome::Unknown));
    (page, source)
}

fn assert_page_reconciled(page: &Harness, outcome: &str) {
    let events = reconciled(page);
    assert_eq!(events.len(), 1);
    for field in [
        ("command", 91u32.into()),
        ("orderId", "12".into()),
        ("outcome", outcome.into()),
        ("phase", "reconciliation".into()),
    ] {
        assert!(events[0].fields.contains(&field), "{field:?}");
    }
    assert_eq!(failure(page, 91).outcome, Some(Outcome::Unknown));
    assert_eq!(
        page.command_notices
            .iter()
            .filter(|(id, _)| *id == 91)
            .count(),
        1
    );
    assert!(
        page.requests.is_empty(),
        "no retry or duplicate write: {:?}",
        page.paths()
    );
}

#[test]
fn frame_fed_amend_confirms_on_its_own_single_order_read() {
    for variant in BOTH {
        let (mut page, _source) = uncertain_page(variant);
        assert!(
            reconciled(&page).is_empty(),
            "must await this page's evidence"
        );
        let query = page.take(path(variant));
        assert_eq!(query.method, Method::Get);
        assert_eq!(param(&query.url, "orderId"), Some("12"));
        assert_eq!(param(&query.url, "symbol"), Some(symbol(variant)));
        page.reply(
            query.id,
            200,
            "",
            &answer(
                variant,
                12,
                "PARTIALLY_FILLED",
                base(variant) + 1.0,
                "8",
                "3",
            ),
        );
        assert_eq!(row(&page).price, base(variant) + 1.0);
        assert_eq!(row(&page).amount, 8.0);
        assert_page_reconciled(&page, "applied");
        page.advance(60_001.0);
        assert_page_reconciled(&page, "applied");
        assert!(page.sockets.is_empty());
    }
}

#[test]
fn frame_fed_engine_sealed_amend_gets_its_own_confirmation() {
    for variant in BOTH {
        for status in [408, 503] {
            let mut source = ready(variant);
            let mut page = page_from(&mut source, variant);
            amend(&mut page, 91, Some(base(variant) + 1.0), Some(8.0));
            let modify = take_modify(&mut page, variant);
            page.reply(modify.id, status, "", "gateway failure");
            assert_eq!(failure(&page, 91).outcome, Some(Outcome::Unknown));
            let query = page.take(path(variant));
            assert_eq!(query.method, Method::Get);
            page.reply(
                query.id,
                200,
                "",
                &answer(variant, 12, "NEW", base(variant) + 1.0, "8", "2"),
            );
            assert_page_reconciled(&page, "applied");
        }
    }
}

#[test]
fn frame_fed_rate_limited_amend_skips_confirmation_without_retry() {
    for variant in BOTH {
        for headers in ["", "retry-after: 60"] {
            let mut source = ready(variant);
            let mut page = page_from(&mut source, variant);
            amend(&mut page, 91, Some(base(variant)), None);
            let modify = take_modify(&mut page, variant);
            page.reply(
                modify.id,
                429,
                headers,
                &format!(
                    r#"{{"code":{},"msg":"No need to modify the order."}}"#,
                    same_order_code(variant)
                ),
            );
            assert_page_reconciled(&page, "unknown");
            page.advance(60_001.0);
            assert_page_reconciled(&page, "unknown");
        }
    }
}

#[test]
fn frame_fed_amend_read_failure_timeout_or_mismatch_stays_unknown() {
    for variant in BOTH {
        for case in 0..5 {
            let (mut page, _source) = uncertain_page(variant);
            let query = page.take(path(variant));
            match case {
                0 => page.event(Event::HttpFailed {
                    request: query.id,
                    error: "disconnect",
                }),
                1 => page.advance(20_001.0),
                2 => page.reply(
                    query.id,
                    200,
                    "",
                    &answer(variant, 12, "NEW", base(variant), "7", "2"),
                ),
                3 => page.reply(query.id, 503, "", "gateway failure"),
                _ => page.reply(query.id, 429, "retry-after: 60", "rate limited"),
            }
            assert_eq!(row(&page).price, base(variant));
            assert_page_reconciled(&page, "unknown");
            // A late successful answer after a failed/expired read cannot settle it again.
            page.reply(
                query.id,
                200,
                "",
                &answer(variant, 12, "NEW", base(variant) + 1.0, "8", "2"),
            );
            page.advance(60_001.0);
            assert_page_reconciled(&page, "unknown");
        }
    }
}

#[test]
fn frame_fed_amend_read_cannot_confirm_across_a_newer_frame_or_command() {
    for variant in BOTH {
        for later_command in [false, true] {
            let (mut page, mut source) = uncertain_page(variant);
            let query = page.take(path(variant));
            if later_command {
                page.event(Event::Command(Command::SetLeverage {
                    command: 92,
                    symbol: symbol(variant).into(),
                    leverage: 10.0,
                    side: None,
                }));
                let next = page.take(&path(variant).replace("/order", "/leverage"));
                page.reply(
                    next.id,
                    200,
                    "",
                    &format!(r#"{{"symbol":"{}","leverage":10}}"#, symbol(variant)),
                );
            } else {
                amend(&mut source, 91, Some(base(variant) + 2.0), Some(9.0));
                let next = take_modify(&mut source, variant);
                source.reply(
                    next.id,
                    200,
                    "",
                    &answer(variant, 12, "NEW", base(variant) + 2.0, "9", "2"),
                );
                let frame = source.engine.snapshot_frame(source.now).to_vec();
                page.engine.apply_frame(page.now, &frame, true).unwrap();
                page.collect();
            }
            assert!(reconciled(&page).is_empty());
            page.reply(
                query.id,
                200,
                "",
                &answer(variant, 12, "NEW", base(variant) + 1.0, "8", "2"),
            );
            assert_eq!(
                row(&page).price,
                base(variant) + if later_command { 0.0 } else { 2.0 }
            );
            assert_page_reconciled(&page, "unknown");
        }
    }
}

#[test]
fn frame_fed_amend_respects_background_read_weight_pause() {
    for variant in BOTH {
        for headers in ["x-mbx-used-weight-1m: 1920", "X-MBX-USED-WEIGHT-1M: 2400"] {
            let mut source = ready(variant);
            let mut page = page_from(&mut source, variant);
            amend(&mut page, 91, Some(base(variant) + 1.0), Some(8.0));
            let modify = take_modify(&mut page, variant);
            page.reply(modify.id, 503, headers, "unconfirmed");
            assert_page_reconciled(&page, "unknown");
            page.advance(60_001.0);
            assert_page_reconciled(&page, "unknown");
        }
    }
}

fn amend(h: &mut Harness, command: u32, price: Option<f64>, amount: Option<f64>) {
    h.event(Event::Command(Command::AmendOrder {
        command,
        id: "12".into(),
        price,
        amount,
    }));
}
fn param<'a>(url: &'a str, name: &str) -> Option<&'a str> {
    url.split_once('?')?
        .1
        .split('&')
        .find_map(|field| field.strip_prefix(name)?.strip_prefix('='))
}
/// Binance's modify answer is the whole order row.
fn answer(
    variant: Variant,
    order_id: u64,
    status: &str,
    price: f64,
    qty: &str,
    filled: &str,
) -> String {
    answer_on(variant, "BUY", order_id, status, price, qty, filled)
}
fn answer_on(
    variant: Variant,
    side: &str,
    order_id: u64,
    status: &str,
    price: f64,
    qty: &str,
    filled: &str,
) -> String {
    format!(
        r#"{{"orderId":{order_id},"symbol":"{}","status":"{status}","clientOrderId":"maker","price":"{price}","origQty":"{qty}","executedQty":"{filled}","timeInForce":"GTC","type":"LIMIT","side":"{side}","origType":"LIMIT","updateTime":1}}"#,
        symbol(variant)
    )
}
/// Gives the store the order as a list read shows it, so a later read is the amend's own.
fn settle_startup_refresh(h: &mut Harness, variant: Variant) {
    settle_startup_refresh_on(h, variant, "BUY");
}
fn settle_startup_refresh_on(h: &mut Harness, variant: Variant, side: &str) {
    h.order_read_due();
    let root = if variant == Variant::CoinM {
        "/dapi/v1"
    } else {
        "/fapi/v1"
    };
    let order = format!(
        r#"[{{"symbol":"{}","orderId":12,"clientOrderId":"maker","price":"{}","origQty":"7","executedQty":"2","type":"LIMIT","side":"{side}","status":"PARTIALLY_FILLED","timeInForce":"GTX"}}]"#,
        symbol(variant),
        base(variant)
    );
    h.respond(&format!("{root}/openOrders"), 200, &order);
    h.respond(&format!("{root}/openAlgoOrders"), 200, "[]");
    h.requests.clear();
}
fn take_modify(h: &mut Harness, variant: Variant) -> safe_cex_engine::HttpRequest {
    let modify = h.take(path(variant));
    assert_eq!(
        modify.method,
        Method::Put,
        "{variant:?}: a limit amend is one modify"
    );
    modify
}
fn writes(h: &Harness) -> Vec<String> {
    h.requests
        .iter()
        .filter(|r| r.method != Method::Get)
        .map(|r| format!("{} {}", r.method.as_str(), r.url))
        .collect()
}
fn failure(h: &Harness, command: u32) -> &safe_cex_engine::VenueError {
    &h.failures
        .iter()
        .find(|(id, _)| *id == command)
        .unwrap_or_else(|| panic!("no failure for {command}; done {:?}", h.done))
        .1
}
fn row(h: &Harness) -> safe_cex_engine::model::Order {
    h.engine.store().order("12").unwrap().clone()
}

#[test]
fn a_limit_amend_modifies_in_place_and_never_cancels() {
    for variant in BOTH {
        let mut h = ready(variant);
        let price = base(variant) + 1.0;
        amend(&mut h, 91, Some(price), None);
        let modify = take_modify(&mut h, variant);
        assert_eq!(modify.method, Method::Put, "{variant:?}");
        assert_eq!(param(&modify.url, "symbol"), Some(symbol(variant)));
        assert_eq!(param(&modify.url, "orderId"), Some("12"));
        assert_eq!(param(&modify.url, "side"), Some("BUY"));
        assert_eq!(param(&modify.url, "quantity"), Some("7"));
        assert_eq!(
            param(&modify.url, "price"),
            Some(price.to_string().as_str())
        );
        assert_eq!(param(&modify.url, "reduceOnly"), None);
        assert!(writes(&h).is_empty(), "{variant:?}: {:?}", writes(&h));
        h.reply(
            modify.id,
            200,
            "",
            &answer(variant, 12, "NEW", price, "7", "2"),
        );
        assert!(writes(&h).is_empty(), "{variant:?}: {:?}", writes(&h));
        assert_eq!(
            h.result(91),
            Some(&Ok(r#"["12"]"#.to_owned())),
            "{variant:?}"
        );
        let order = row(&h);
        assert_eq!(order.status, OrderStatus::Open);
        assert_eq!(order.price, price);
        assert_eq!(order.amount, 7.0);
        assert_eq!(order.filled, 2.0);
        assert_eq!(order.remaining, 5.0);
    }
}

#[test]
fn a_size_amend_sends_the_requested_total_size_at_the_current_price() {
    for variant in BOTH {
        let mut h = ready(variant);
        amend(&mut h, 91, None, Some(9.0));
        let modify = take_modify(&mut h, variant);
        assert_eq!(modify.method, Method::Put);
        assert_eq!(param(&modify.url, "quantity"), Some("9"), "{variant:?}");
        assert_eq!(
            param(&modify.url, "price"),
            Some(base(variant).to_string().as_str())
        );
        h.reply(
            modify.id,
            200,
            "",
            &answer(variant, 12, "PARTIALLY_FILLED", base(variant), "9", "2"),
        );
        assert!(h.result(91).unwrap().is_ok());
        assert_eq!(row(&h).amount, 9.0);
        assert_eq!(row(&h).remaining, 7.0);
    }
}

#[test]
fn a_usdm_reduce_only_limit_asks_binance_to_skip_the_notional_minimum() {
    let mut h = ready_with(Variant::UsdM, "GTC", true);
    amend(&mut h, 91, Some(101.0), None);
    let modify = h.take("/fapi/v1/order");
    assert_eq!(param(&modify.url, "reduceOnly"), Some("true"));
    // COIN-M documents no reduceOnly modify parameter.
    let mut h = ready_with(Variant::CoinM, "GTC", true);
    amend(&mut h, 91, Some(9001.0), None);
    assert_eq!(param(&h.take("/dapi/v1/order").url, "reduceOnly"), None);
}

#[test]
fn a_price_band_refusal_leaves_the_order_resting_and_says_not_changed() {
    for variant in BOTH {
        let mut h = ready(variant);
        amend(&mut h, 91, Some(base(variant) * 2.0), None);
        let modify = take_modify(&mut h, variant);
        h.reply(
            modify.id,
            400,
            "",
            r#"{"code":-4016,"msg":"Limit price can't be higher than 110.0."}"#,
        );
        assert!(writes(&h).is_empty(), "{variant:?}: {:?}", writes(&h));
        assert!(h.result(91).unwrap().is_err());
        let error = failure(&h, 91);
        assert_eq!(error.outcome, Some(Outcome::Rejected), "{variant:?}");
        assert_eq!(
            error.message,
            format!(
                "Your {} order was not changed: Limit price can't be higher than 110.0.",
                symbol(variant)
            )
        );
        let order = row(&h);
        assert_eq!(order.status, OrderStatus::Open);
        assert_eq!(order.price, base(variant));
    }
}

#[test]
fn an_unreadable_or_foreign_200_is_unknown_and_never_resent() {
    for variant in BOTH {
        let price = base(variant) + 1.0;
        for body in [
            "not json".to_owned(),
            "{}".to_owned(),
            "[]".to_owned(),
            answer(variant, 99, "NEW", price, "7", "2"),
            answer(variant, 12, "NEW", price, "7", "2").replace(symbol(variant), "ETHUSDT"),
            answer(variant, 12, "NEW", price, "seven", "2"),
            answer(variant, 12, "NEW", price, "7", "8"),
            answer(variant, 12, "WEIRD", price, "7", "2"),
            answer(variant, 12, "NEW", price, "7", "2")
                .replace(&format!(r#""price":"{price}""#), r#""price":"0""#),
            // An array is never an order row, even one whose values line up with its fields.
            format!(r#"[12,"{}","NEW","{price}","7","2"]"#, symbol(variant)),
            r#"{"code":-1000,"msg":"An unknown error occurred while processing the request."}"#
                .to_owned(),
        ] {
            let mut h = ready(variant);
            amend(&mut h, 91, Some(price), None);
            let modify = take_modify(&mut h, variant);
            h.reply(modify.id, 200, "", &body);
            assert_eq!(h.take(path(variant)).method, Method::Get);
            assert!(
                h.only_reconcile_reads(),
                "{variant:?} {body}: {:?}",
                h.paths()
            );
            let error = failure(&h, 91);
            assert_eq!(error.outcome, Some(Outcome::Unknown), "{variant:?} {body}");
            assert!(!error.message.contains("not changed"), "{}", error.message);
            assert!(
                error.message.contains("Check your open orders"),
                "{}",
                error.message
            );
            assert_eq!(row(&h).price, base(variant), "{variant:?} {body}");
            assert_eq!(row(&h).status, OrderStatus::Open);
        }
    }
}

#[test]
fn no_answer_a_408_or_a_5xx_is_unknown_and_never_resent() {
    for variant in BOTH {
        for status in [None, Some(408), Some(500), Some(502), Some(503)] {
            let mut h = ready(variant);
            amend(&mut h, 91, Some(base(variant) + 1.0), None);
            let modify = take_modify(&mut h, variant);
            match status {
                None => h.event(Event::HttpFailed {
                    request: modify.id,
                    error: "connection reset",
                }),
                Some(status) => h.reply(modify.id, status, "", "<html>gateway</html>"),
            }
            assert_eq!(h.take(path(variant)).method, Method::Get);
            assert!(
                h.only_reconcile_reads(),
                "{variant:?} {status:?}: {:?}",
                h.paths()
            );
            let error = failure(&h, 91);
            assert_eq!(
                error.outcome,
                Some(Outcome::Unknown),
                "{variant:?} {status:?}"
            );
            assert!(!error.message.contains("not changed"), "{}", error.message);
            assert_eq!(row(&h).status, OrderStatus::Open);
        }
    }
}

#[test]
fn a_lost_modify_reply_gets_one_read_only_confirmation() {
    for variant in BOTH {
        let mut h = ready(variant);
        let price = base(variant) + 1.0;
        amend(&mut h, 91, Some(price), Some(8.0));
        let modify = take_modify(&mut h, variant);
        h.event(Event::HttpFailed {
            request: modify.id,
            error: "HTTP transport request failed (cause: disconnect)",
        });
        assert_eq!(failure(&h, 91).outcome, Some(Outcome::Unknown));
        let query = h.take(path(variant));
        assert_eq!(query.method, Method::Get);
        assert_eq!(param(&query.url, "orderId"), Some("12"));
        assert_eq!(param(&query.url, "symbol"), Some(symbol(variant)));
        h.reply(
            query.id,
            200,
            "",
            &answer(variant, 12, "PARTIALLY_FILLED", price, "8", "3"),
        );
        assert_eq!(row(&h).price, price);
        assert_eq!(row(&h).amount, 8.0);
        assert_eq!(row(&h).filled, 3.0);
        let event = h
            .events
            .iter()
            .find(|e| e.code == "order.amend_reconciled")
            .unwrap();
        assert!(event.fields.contains(&("command", 91u32.into())));
        assert!(event.fields.contains(&("outcome", "applied".into())));
        assert!(writes(&h).is_empty());
        // A later state confirmation never rewrites or duplicates the command terminal.
        assert_eq!(failure(&h, 91).outcome, Some(Outcome::Unknown));
        assert_eq!(
            h.command_notices.iter().filter(|(id, _)| *id == 91).count(),
            1
        );
        amend(&mut h, 92, Some(price + 1.0), Some(8.0));
        let next = take_modify(&mut h, variant);
        assert_eq!(next.method, Method::Put, "{variant:?}");
    }
}

fn uncertain_modify(variant: Variant, status: Option<u16>) -> Harness {
    let mut h = ready(variant);
    amend(&mut h, 91, Some(base(variant) + 1.0), Some(8.0));
    let modify = take_modify(&mut h, variant);
    match status {
        Some(status) => h.reply(modify.id, status, "", "gateway failure"),
        None => h.event(Event::HttpFailed {
            request: modify.id,
            error: "disconnect",
        }),
    }
    assert_eq!(failure(&h, 91).outcome, Some(Outcome::Unknown));
    h
}

fn reconciled(h: &Harness) -> Vec<&safe_cex_engine::LogEvent> {
    h.events
        .iter()
        .filter(|event| event.code == "order.amend_reconciled")
        .collect()
}

#[test]
fn an_engine_sealed_5xx_also_gets_a_single_order_query() {
    for variant in BOTH {
        let mut h = uncertain_modify(variant, Some(503));
        let query = h.take(path(variant));
        assert_eq!(query.method, Method::Get);
        h.reply(
            query.id,
            200,
            "",
            &answer(variant, 12, "FILLED", base(variant) + 1.0, "8", "8"),
        );
        assert_eq!(row(&h).status, OrderStatus::Closed);
        assert_eq!(reconciled(&h).len(), 1);
        assert!(
            reconciled(&h)[0]
                .fields
                .contains(&("outcome", "applied".into()))
        );
        assert!(writes(&h).is_empty());
    }
}

#[test]
fn inconclusive_readbacks_keep_unknown_and_never_retry() {
    for variant in BOTH {
        let price = base(variant) + 1.0;
        for (status, body) in [
            (200, answer(variant, 12, "NEW", base(variant), "7", "2")),
            (200, answer(variant, 12, "NEW", price, "7", "2")),
            (200, answer(variant, 99, "NEW", price, "8", "2")),
            (
                200,
                answer(variant, 12, "NEW", price, "8", "2").replace(symbol(variant), "ETHUSDT"),
            ),
            (200, answer(variant, 12, "CANCELED", price, "8", "2")),
            (200, answer(variant, 12, "WEIRD", price, "8", "2")),
            (200, answer(variant, 12, "NEW", price, "8", "9")),
            (200, "not json".into()),
            (
                200,
                format!("[{}]", answer(variant, 12, "NEW", price, "8", "2")),
            ),
            (
                200,
                answer(variant, 12, "NEW", price, "8", "2")
                    .replace("\"origQty\":", "\"origQty\":\"8\",\"origQty\":"),
            ),
            (
                200,
                answer(variant, 12, "NEW", price, "8", "2").replace("{", "{\"code\":-1000,"),
            ),
            (429, answer(variant, 12, "NEW", price, "8", "2")),
            (503, answer(variant, 12, "NEW", price, "8", "2")),
            (
                400,
                r#"{"code":-2013,"msg":"Order does not exist."}"#.into(),
            ),
        ] {
            let mut h = uncertain_modify(variant, None);
            let query = h.take(path(variant));
            h.reply(query.id, status, "", &body);
            assert_eq!(row(&h).price, base(variant), "{variant:?} {status} {body}");
            assert_eq!(row(&h).amount, 7.0);
            assert_eq!(reconciled(&h).len(), 1);
            assert!(
                reconciled(&h)[0]
                    .fields
                    .contains(&("outcome", "unknown".into()))
            );
            assert!(!h.requests.iter().any(|request| {
                request
                    .url
                    .split('?')
                    .next()
                    .unwrap()
                    .ends_with(path(variant))
            }));
            assert!(writes(&h).is_empty());
            amend(&mut h, 92, Some(price + 1.0), Some(8.0));
            assert_eq!(failure(&h, 92).outcome, Some(Outcome::NotSent));
            assert!(failure(&h, 92).message.contains("An earlier order"));
            assert!(writes(&h).is_empty());
        }
    }
}

#[test]
fn a_failed_or_expired_confirmation_read_keeps_unknown() {
    for variant in BOTH {
        for timeout in [false, true] {
            let mut h = uncertain_modify(variant, None);
            let query = h.take(path(variant));
            if timeout {
                h.advance(20_001.0);
            } else {
                h.event(Event::HttpFailed {
                    request: query.id,
                    error: "disconnect",
                });
            }
            assert_eq!(reconciled(&h).len(), 1, "{variant:?} timeout={timeout}");
            assert!(
                reconciled(&h)[0]
                    .fields
                    .contains(&("outcome", "unknown".into()))
            );
            assert_eq!(failure(&h, 91).outcome, Some(Outcome::Unknown));
            assert!(writes(&h).is_empty());
        }
    }
}

#[test]
fn a_modify_refused_before_send_needs_no_reconciliation() {
    use safe_cex_engine::request_context::{Error, HttpAction};
    use safe_cex_engine::{Action, ErrorKind, VenueError};
    for variant in BOTH {
        let mut h = ready(variant);
        h.engine.handle(
            h.now,
            Event::Command(Command::AmendOrder {
                command: 91,
                id: "12".into(),
                price: Some(base(variant) + 1.0),
                amount: None,
            }),
        );
        let token = h
            .engine
            .drain_actions()
            .find_map(|action| match action {
                Action::ManagedHttp(action) => match *action {
                    HttpAction::Prepare { preparation, .. } => Some(preparation),
                    _ => None,
                },
                _ => None,
            })
            .unwrap();
        h.engine.http_preparation_failed(
            h.now,
            token,
            Error::State,
            VenueError::new("tunnel unavailable before send").kind(ErrorKind::Network),
        );
        h.collect();
        assert_eq!(failure(&h, 91).outcome, Some(Outcome::NotSent));
        assert!(h.requests.is_empty());
        assert!(reconciled(&h).is_empty());
    }
}

#[test]
fn a_confirmation_cannot_overwrite_a_newer_stream_update_or_later_command() {
    for variant in BOTH {
        for later_command in [false, true] {
            let mut h = uncertain_modify(variant, None);
            let query = h.take(path(variant));
            let newer_price = base(variant) + 2.0;
            if later_command {
                let open_orders = path(variant).replace("/order", "/openOrders");
                h.respond(
                    &open_orders,
                    200,
                    &format!(
                        "[{}]",
                        answer(variant, 12, "PARTIALLY_FILLED", base(variant), "7", "2")
                    ),
                );
                h.respond(
                    &path(variant).replace("/order", "/openAlgoOrders"),
                    200,
                    "[]",
                );
                amend(&mut h, 92, Some(newer_price), None);
                take_modify(&mut h, variant);
            } else {
                let private = if variant == Variant::CoinM {
                    "/ws/coin-key"
                } else {
                    "/private/ws"
                };
                h.message(private, &format!(r#"{{"e":"ORDER_TRADE_UPDATE","o":{{"s":"{}","c":"maker","S":"BUY","o":"LIMIT","ot":"LIMIT","f":"GTC","q":"9","p":"{newer_price}","x":"AMENDMENT","X":"PARTIALLY_FILLED","i":12,"l":"0","z":"3","L":"0","t":0}}}}"#, symbol(variant)));
                assert_eq!(row(&h).price, newer_price);
            }
            h.reply(
                query.id,
                200,
                "",
                &answer(variant, 12, "NEW", base(variant) + 1.0, "8", "2"),
            );
            assert_ne!(row(&h).price, base(variant) + 1.0);
            assert_eq!(reconciled(&h).len(), 1);
            assert!(
                reconciled(&h)[0]
                    .fields
                    .contains(&("outcome", "unknown".into()))
            );
            assert_eq!(failure(&h, 91).outcome, Some(Outcome::Unknown));
        }
    }
}

#[test]
fn an_answer_that_ends_the_order_says_so_and_marks_the_row() {
    for variant in BOTH {
        for (status, said) in [
            ("CANCELED", "was cancelled"),
            ("EXPIRED", "expired"),
            ("EXPIRED_IN_MATCH", "expired"),
            ("REJECTED", "was rejected"),
        ] {
            let mut h = ready(variant);
            let price = base(variant) + 1.0;
            amend(&mut h, 91, Some(price), None);
            let modify = take_modify(&mut h, variant);
            h.reply(
                modify.id,
                200,
                "",
                &answer(variant, 12, status, price, "7", "2"),
            );
            assert!(writes(&h).is_empty(), "{variant:?} {status}");
            let error = failure(&h, 91);
            assert_eq!(
                error.message,
                format!("Your {} order {said} instead of moving", symbol(variant)),
                "{variant:?} {status}"
            );
            assert_ne!(error.outcome, Some(Outcome::Rejected), "{status}");
            assert_ne!(error.outcome, Some(Outcome::Unknown), "{status}");
            assert_eq!(
                row(&h).status,
                OrderStatus::Canceled,
                "{variant:?} {status}"
            );
        }
    }
}

#[test]
fn a_modify_that_fills_the_order_closes_its_row() {
    for variant in BOTH {
        let mut h = ready(variant);
        let price = base(variant) + 1.0;
        amend(&mut h, 91, Some(price), None);
        let modify = take_modify(&mut h, variant);
        h.reply(
            modify.id,
            200,
            "",
            &answer(variant, 12, "FILLED", price, "7", "7"),
        );
        assert!(h.result(91).unwrap().is_ok());
        let order = row(&h);
        assert_eq!(order.status, OrderStatus::Closed, "{variant:?}");
        assert_eq!(order.filled, 7.0);
        assert_eq!(order.remaining, 0.0);
    }
}

#[test]
fn a_size_at_or_below_the_filled_amount_is_refused_before_sending() {
    // Binance cancels a partly filled order modified to quantity <= executedQty.
    for variant in BOTH {
        for amount in [2.0, 1.0, 0.0] {
            let mut h = ready(variant);
            amend(&mut h, 91, None, Some(amount));
            assert!(
                writes(&h).is_empty(),
                "{variant:?} {amount}: {:?}",
                writes(&h)
            );
            let error = failure(&h, 91);
            assert_eq!(
                error.outcome,
                Some(Outcome::NotSent),
                "{variant:?} {amount}"
            );
            let of = symbol(variant);
            let expected = if amount == 0.0 {
                format!("Order size 0 for {of} is not a valid size.")
            } else {
                format!(
                    "Your {of} order was not changed: its size must exceed the 2 already filled"
                )
            };
            assert_eq!(error.message, expected);
            assert_eq!(row(&h).status, OrderStatus::Open);
        }
    }
}

#[test]
fn the_modify_count_limit_is_reported_and_never_falls_back_to_cancel_replace() {
    for variant in BOTH {
        let mut h = ready(variant);
        amend(&mut h, 91, Some(base(variant) + 1.0), None);
        let modify = take_modify(&mut h, variant);
        h.reply(
            modify.id,
            400,
            "",
            &format!(
                r#"{{"code":{},"msg":"Exceed maximum modify order limit."}}"#,
                modify_limit_code(variant)
            ),
        );
        assert!(writes(&h).is_empty(), "{variant:?}: {:?}", writes(&h));
        let error = failure(&h, 91);
        assert_eq!(error.outcome, Some(Outcome::Rejected));
        assert_eq!(
            error.message,
            format!(
                "Your {} order was not changed: Binance allows each order fewer than 10,000 changes. Cancel it and place a new one.",
                symbol(variant)
            )
        );
        assert_eq!(row(&h).status, OrderStatus::Open);
    }
}

#[test]
fn an_order_binance_no_longer_has_is_reported_and_its_row_is_read_again() {
    for variant in BOTH {
        for (code, words) in [
            (-2011, "it is no longer open"),
            (-2013, "it is no longer open"),
            (-4000, "Invalid order status."),
        ] {
            let mut h = ready(variant);
            // The refresh re-reads the row as post-only, so its quote is read first.
            settle_startup_refresh(&mut h, variant);
            amend(&mut h, 91, Some(base(variant) + 0.5), None);
            answer_book(
                &mut h,
                variant,
                200,
                &book(variant, base(variant) - 1.0, base(variant) + 1.0),
            );
            let modify = take_modify(&mut h, variant);
            h.reply(
                modify.id,
                400,
                "",
                &format!(r#"{{"code":{code},"msg":"Invalid order status."}}"#),
            );
            assert!(writes(&h).is_empty());
            let error = failure(&h, 91);
            assert_eq!(error.outcome, Some(Outcome::Rejected));
            assert_eq!(
                error.message,
                format!("Your {} order was not changed: {words}", symbol(variant)),
                "{variant:?} {code}"
            );
            // The row may have filled or been cancelled: the open-orders snapshot settles it.
            h.requests.clear();
            h.advance(10_001.0);
            assert!(
                h.has_request("openOrders"),
                "{variant:?} {code}: {:?}",
                h.paths()
            );
        }
    }
}

/// Modify-only refusals in Binance's futures error tables keep the order as it was.
#[test]
fn every_documented_modify_refusal_leaves_the_order_resting() {
    for (variant, code, msg) in [
        (
            Variant::UsdM,
            -5024,
            "Symbol is not in trading status. Order amendment is not permitted.",
        ),
        (
            Variant::CoinM,
            -4199,
            "Symbol is not in trading status. Order amendment is not permitted.",
        ),
        (Variant::UsdM, -5025, "Only limit order is supported."),
        (Variant::CoinM, -4196, "Only limit order is supported."),
        (
            Variant::UsdM,
            -5028,
            "Timestamp for this request is outside of the ME recvWindow.",
        ),
        (
            Variant::CoinM,
            -4188,
            "Timestamp for this request is outside of the ME recvWindow.",
        ),
        (
            Variant::UsdM,
            -5029,
            "Order's notional must be no smaller than 5",
        ),
        (
            Variant::UsdM,
            -5047,
            "The original order is not a reduce-only order.",
        ),
        (Variant::UsdM, -4014, "Price not increased by tick size."),
        (
            Variant::CoinM,
            -4024,
            "Price is lower than mark price multiplier floor.",
        ),
    ] {
        let mut h = ready(variant);
        amend(&mut h, 91, Some(base(variant) + 1.0), None);
        let modify = take_modify(&mut h, variant);
        h.reply(
            modify.id,
            400,
            "",
            &format!(r#"{{"code":{code},"msg":"{msg}"}}"#),
        );
        assert!(
            writes(&h).is_empty(),
            "{variant:?} {code}: {:?}",
            writes(&h)
        );
        let error = failure(&h, 91);
        assert_eq!(error.outcome, Some(Outcome::Rejected), "{variant:?} {code}");
        assert_eq!(
            error.message,
            format!("Your {} order was not changed: {msg}", symbol(variant)),
            "{variant:?} {code}"
        );
        assert_eq!(row(&h).status, OrderStatus::Open);
        assert_eq!(row(&h).price, base(variant), "{variant:?} {code}");
    }
}

/// A reduce-only refusal reads as the engine's one reason, so a chaser settles on it.
#[test]
fn a_reduce_only_modify_refusal_says_the_engine_reason() {
    let mut h = ready_with(Variant::UsdM, "GTC", true);
    amend(&mut h, 91, Some(base(Variant::UsdM) + 1.0), None);
    let modify = take_modify(&mut h, Variant::UsdM);
    h.reply(
        modify.id,
        400,
        "",
        r#"{"code":-2022,"msg":"ReduceOnly Order is rejected."}"#,
    );
    let error = failure(&h, 91);
    assert_eq!(error.outcome, Some(Outcome::Rejected));
    assert_eq!(
        error.message,
        format!(
            "Your BTCUSDT order was not changed: {}",
            safe_cex_engine::error::REDUCE_ONLY_REFUSED
        )
    );
    assert_eq!(row(&h).status, OrderStatus::Open);
}

/// USD-M -5043: another modify of this order is still in flight, so only this one is refused.
#[test]
fn a_pending_modification_says_another_change_is_in_flight() {
    let mut h = ready(Variant::UsdM);
    amend(&mut h, 91, Some(base(Variant::UsdM) + 1.0), None);
    let modify = take_modify(&mut h, Variant::UsdM);
    h.reply(
        modify.id,
        400,
        "",
        r#"{"code":-5043,"msg":"A pending modification already exists for this order."}"#,
    );
    assert!(writes(&h).is_empty());
    let error = failure(&h, 91);
    assert_eq!(error.outcome, Some(Outcome::Rejected));
    assert_eq!(
        error.message,
        "Your BTCUSDT order was not changed: another change to it is still pending. Check your open orders before trying again."
    );
}

#[test]
fn binance_saying_nothing_needs_changing_completes_the_amend() {
    for variant in BOTH {
        let mut h = ready(variant);
        amend(&mut h, 91, Some(base(variant)), None);
        let modify = take_modify(&mut h, variant);
        h.reply(
            modify.id,
            400,
            "",
            &format!(
                r#"{{"code":{},"msg":"No need to modify the order."}}"#,
                same_order_code(variant)
            ),
        );
        assert!(writes(&h).is_empty());
        assert_eq!(
            h.result(91),
            Some(&Ok(r#"["12"]"#.to_owned())),
            "{variant:?}"
        );
        assert_eq!(row(&h).status, OrderStatus::Open);
    }
}

#[test]
fn a_rate_limited_answer_never_counts_as_nothing_to_change() {
    for variant in BOTH {
        let mut h = ready(variant);
        amend(&mut h, 91, Some(base(variant)), None);
        let modify = take_modify(&mut h, variant);
        h.reply(
            modify.id,
            429,
            "",
            &format!(
                r#"{{"code":{},"msg":"No need to modify the order."}}"#,
                same_order_code(variant)
            ),
        );
        assert!(
            !h.has_request(path(variant)),
            "rate pause skips confirmation"
        );
        assert!(
            reconciled(&h)[0]
                .fields
                .contains(&("outcome", "unknown".into()))
        );
        assert!(h.only_reconcile_reads(), "{variant:?}: {:?}", h.paths());
        assert_eq!(
            failure(&h, 91).outcome,
            Some(Outcome::Unknown),
            "{variant:?}"
        );
    }
}

fn book_path(variant: Variant) -> &'static str {
    if variant == Variant::CoinM {
        "/dapi/v1/ticker/bookTicker"
    } else {
        "/fapi/v1/ticker/bookTicker"
    }
}
/// The live best bid and ask, as `ticker/bookTicker?symbol=` answers: COIN-M wraps its row in an array.
fn book(variant: Variant, bid: f64, ask: f64) -> String {
    let row = format!(
        r#"{{"symbol":"{}","bidPrice":"{bid}","bidQty":"1","askPrice":"{ask}","askQty":"1","time":1}}"#,
        symbol(variant)
    );
    if variant == Variant::CoinM {
        format!("[{row}]")
    } else {
        row
    }
}
/// A post-only amend's live quote read: unsigned, for this symbol only.
fn answer_book(h: &mut Harness, variant: Variant, status: u16, body: &str) {
    let read = h.take(book_path(variant));
    assert_eq!(read.method, Method::Get, "{variant:?}");
    assert_eq!(param(&read.url, "symbol"), Some(symbol(variant)));
    assert_eq!(param(&read.url, "signature"), None, "{variant:?}");
    assert!(writes(h).is_empty(), "{variant:?}: {:?}", writes(h));
    h.reply(read.id, status, "", body);
}

#[test]
fn a_post_only_amend_that_would_cross_the_live_book_is_refused_before_the_modify() {
    // Binance cancels a GTX order whose modified price would execute (TEALSTREET-NEXT-DZG),
    // so a buy at or above the live ask never reaches the modify.
    for variant in BOTH {
        let mut h = ready_with(variant, "GTX", false);
        settle_startup_refresh(&mut h, variant);
        let ask = base(variant) + 1.0;
        amend(&mut h, 91, Some(ask), None);
        assert!(
            !h.has_request(path(variant)),
            "{variant:?}: {:?}",
            h.paths()
        );
        answer_book(
            &mut h,
            variant,
            200,
            &book(variant, base(variant) - 1.0, ask),
        );
        assert!(writes(&h).is_empty(), "{variant:?}: {:?}", writes(&h));
        let error = failure(&h, 91);
        assert_eq!(error.outcome, Some(Outcome::NotSent), "{variant:?}");
        assert_eq!(
            error.message,
            format!(
                "Your {} order was not changed: as post-only, a buy at {ask} would fill against the best ask {ask} right now, and Binance would cancel it",
                symbol(variant)
            ),
            "{variant:?}"
        );
        let order = row(&h);
        assert_eq!(order.status, OrderStatus::Open);
        assert_eq!(order.price, base(variant));
    }
}

#[test]
fn a_post_only_amend_whose_quote_cannot_be_read_is_refused_unsent() {
    for variant in BOTH {
        for (status, body) in [
            (200, "{}".to_owned()),
            (200, "[]".to_owned()),
            (500, "<html>gateway</html>".to_owned()),
            (200, book(variant, 0.0, 0.0)),
            (
                200,
                book(variant, base(variant) - 1.0, base(variant) + 1.0)
                    .replace(symbol(variant), "ETHUSDT"),
            ),
        ] {
            let mut h = ready_with(variant, "GTX", false);
            settle_startup_refresh(&mut h, variant);
            amend(&mut h, 91, Some(base(variant) + 0.5), None);
            answer_book(&mut h, variant, status, &body);
            assert!(
                writes(&h).is_empty(),
                "{variant:?} {body}: {:?}",
                writes(&h)
            );
            let error = failure(&h, 91);
            assert_eq!(error.outcome, Some(Outcome::NotSent), "{variant:?} {body}");
            assert!(
                error
                    .message
                    .starts_with(&format!("Your {} order was not changed: ", symbol(variant))),
                "{}",
                error.message
            );
            assert_eq!(row(&h).status, OrderStatus::Open);
        }
    }
}

#[test]
fn a_post_only_amend_clear_of_the_live_book_is_one_modify() {
    for variant in BOTH {
        let mut h = ready_with(variant, "GTX", false);
        settle_startup_refresh(&mut h, variant);
        let price = base(variant) + 0.5;
        amend(&mut h, 91, Some(price), None);
        answer_book(
            &mut h,
            variant,
            200,
            &book(variant, base(variant) - 1.0, base(variant) + 1.0),
        );
        let modify = take_modify(&mut h, variant);
        assert_eq!(
            param(&modify.url, "price"),
            Some(price.to_string().as_str())
        );
        h.reply(
            modify.id,
            200,
            "",
            &answer(variant, 12, "NEW", price, "7", "2"),
        );
        assert_eq!(
            h.result(91),
            Some(&Ok(r#"["12"]"#.to_owned())),
            "{variant:?}"
        );
        assert_eq!(row(&h).price, price);
    }
}

/// A resting buy amended up, or a sell amended down, toward a book that stays clear.
fn clear_amend_price(variant: Variant, side: &str) -> f64 {
    if side == "BUY" {
        base(variant) + 0.5
    } else {
        base(variant) - 0.5
    }
}

/// Binance cancelled the post-only order instead of moving it (TEALSTREET-NEXT-DZG): typed
/// `rejected`, with the code only where Binance sent one. The cancel is a loss, so no
/// `POST_ONLY_WOULD_TAKE` cause, no TEAL-209 suffix, and the engine journals the modify as
/// accepted with that effect: neither an effects-free `rejected` nor `unknown` outcome.
fn assert_post_only_cancelled(
    error: &safe_cex_engine::VenueError,
    variant: Variant,
    side: &str,
    venue_code: Option<&str>,
) {
    assert_eq!(
        error.message,
        format!(
            "Your {} post-only order was cancelled: its new price would have filled immediately",
            symbol(variant)
        ),
        "{variant:?} {side}"
    );
    assert_eq!(
        error.kind,
        Some(safe_cex_engine::ErrorKind::Rejected),
        "{variant:?} {side}"
    );
    assert_eq!(error.outcome, None, "{variant:?} {side}");
    assert_eq!(
        error.venue_code.as_deref(),
        venue_code,
        "{variant:?} {side}"
    );
    assert_eq!(error.cause_code, None, "{variant:?} {side}");
    assert!(
        !error
            .message
            .ends_with(safe_cex_engine::error::POST_ONLY_REFUSED)
    );
}

#[test]
fn a_post_only_order_binance_cancels_after_a_clear_quote_says_why() {
    // The book can move between the read and the modify; Binance then answers 200 CANCELED.
    for variant in BOTH {
        for side in ["BUY", "SELL"] {
            let mut h = ready_post_only(variant, side);
            let price = clear_amend_price(variant, side);
            amend(&mut h, 91, Some(price), None);
            answer_book(
                &mut h,
                variant,
                200,
                &book(variant, base(variant) - 1.0, base(variant) + 1.0),
            );
            let modify = take_modify(&mut h, variant);
            assert_eq!(param(&modify.url, "side"), Some(side), "{variant:?}");
            h.reply(
                modify.id,
                200,
                "",
                &answer_on(variant, side, 12, "CANCELED", price, "7", "2"),
            );
            assert!(writes(&h).is_empty(), "{variant:?} {side}");
            // A 200 answer carries no Binance code.
            assert_post_only_cancelled(failure(&h, 91), variant, side, None);
            assert_eq!(row(&h).status, OrderStatus::Canceled);
        }
    }
}

#[test]
fn an_ordinary_limit_amend_reads_no_quote() {
    for variant in BOTH {
        let mut h = ready(variant);
        amend(&mut h, 91, Some(base(variant) + 1.0), None);
        assert!(
            !h.has_request(book_path(variant)),
            "{variant:?}: {:?}",
            h.paths()
        );
        take_modify(&mut h, variant);
    }
}

#[test]
fn a_post_only_refusal_says_binance_cancelled_the_order() {
    // Binance cancels a GTX order whose new price would execute immediately.
    for variant in BOTH {
        for side in ["BUY", "SELL"] {
            let mut h = ready_post_only(variant, side);
            amend(&mut h, 91, Some(clear_amend_price(variant, side)), None);
            answer_book(
                &mut h,
                variant,
                200,
                &book(variant, base(variant) - 1.0, base(variant) + 1.0),
            );
            let modify = take_modify(&mut h, variant);
            assert_eq!(modify.method, Method::Put);
            assert_eq!(param(&modify.url, "side"), Some(side), "{variant:?}");
            h.reply(
                modify.id,
                400,
                "",
                r#"{"code":-5022,"msg":"Due to the order could not be executed as maker, the Post Only order will be rejected."}"#,
            );
            assert!(writes(&h).is_empty());
            let error = failure(&h, 91);
            assert!(!error.message.contains("not changed"), "{}", error.message);
            assert_post_only_cancelled(error, variant, side, Some("-5022"));
            // No row proof came back: the open-orders snapshot settles it.
            h.requests.clear();
            h.advance(10_001.0);
            assert!(h.has_request("openOrders"), "{variant:?}: {:?}", h.paths());
        }
    }
}

#[test]
fn a_post_only_code_on_an_ordinary_limit_is_a_plain_refusal() {
    for variant in BOTH {
        let mut h = ready(variant);
        amend(&mut h, 91, Some(base(variant) + 1.0), None);
        let modify = take_modify(&mut h, variant);
        h.reply(
            modify.id,
            400,
            "",
            r#"{"code":-5022,"msg":"Due to the order could not be executed as maker, the Post Only order will be rejected."}"#,
        );
        let error = failure(&h, 91);
        assert_eq!(error.outcome, Some(Outcome::Rejected), "{variant:?}");
        assert!(
            error
                .message
                .starts_with(&format!("Your {} order was not changed: ", symbol(variant))),
            "{}",
            error.message
        );
        // Not a post-only order, so it carries no post-only reason.
        assert!(
            !error
                .message
                .ends_with(safe_cex_engine::error::POST_ONLY_REFUSED)
        );
    }
}

#[test]
fn a_snapshot_read_before_the_modify_landed_cannot_restore_the_old_price() {
    for variant in BOTH {
        let mut h = ready(variant);
        let price = base(variant) + 1.0;
        amend(&mut h, 91, Some(price), None);
        let modify = take_modify(&mut h, variant);
        h.event(Event::Command(Command::Venue {
            command: 92,
            action: safe_cex_engine::VenueAction::RefreshOrders { symbols: None },
        }));
        let open = if variant == Variant::CoinM {
            "/dapi/v1/openOrders"
        } else {
            "/fapi/v1/openOrders"
        };
        let stale = h.take(open);
        h.reply(
            modify.id,
            200,
            "",
            &answer(variant, 12, "NEW", price, "7", "2"),
        );
        let old = format!(
            r#"[{{"symbol":"{}","orderId":12,"clientOrderId":"maker","price":"{}","origQty":"7","executedQty":"2","type":"LIMIT","side":"BUY","status":"PARTIALLY_FILLED","timeInForce":"GTC"}}]"#,
            symbol(variant),
            base(variant)
        );
        h.reply(stale.id, 200, "", &old);
        let algo = if variant == Variant::CoinM {
            "/dapi/v1/openAlgoOrders"
        } else {
            "/fapi/v1/openAlgoOrders"
        };
        if h.has_request(algo) {
            h.respond(algo, 200, "[]");
        }
        assert_eq!(row(&h).price, price, "{variant:?}");
    }
}

#[test]
fn a_second_amend_while_a_modify_is_in_flight_is_refused_unsent() {
    for variant in BOTH {
        let mut h = ready(variant);
        amend(&mut h, 91, Some(base(variant) + 1.0), None);
        let first = take_modify(&mut h, variant);
        amend(&mut h, 92, Some(base(variant) + 2.0), None);
        assert!(writes(&h).is_empty(), "{variant:?}: {:?}", writes(&h));
        assert_eq!(failure(&h, 92).outcome, Some(Outcome::NotSent));
        h.reply(
            first.id,
            200,
            "",
            &answer(variant, 12, "NEW", base(variant) + 1.0, "7", "2"),
        );
        assert!(h.result(91).unwrap().is_ok());
    }
}

#[test]
fn stop_amends_keep_cancel_replace() {
    // Binance modifies LIMIT orders only; a stop is an algo order.
    let mut h = ready_with_algo(
        Variant::UsdM,
        r#"[{"algoId":42,"clientAlgoId":"stop","algoType":"CONDITIONAL","orderType":"STOP_MARKET","symbol":"BTCUSDT","side":"SELL","quantity":"7","algoStatus":"NEW","triggerPrice":"90","workingType":"MARK_PRICE","closePosition":false,"reduceOnly":true}]"#,
    );
    let stop = h
        .engine
        .store()
        .orders()
        .iter()
        .find(|o| o.id != "12")
        .map(|o| o.id.clone())
        .expect("the snapshot lists the stop");
    h.event(Event::Command(Command::AmendOrder {
        command: 93,
        id: stop,
        price: Some(91.0),
        amount: None,
    }));
    let cancel = h.take("/fapi/v1/algoOrder");
    assert_eq!(cancel.method, Method::Delete);
    assert!(!h.has_request("/fapi/v1/order"));
}

fn ready_hedged_close() -> Harness {
    let mut h = Harness::started(Options {
        variant: Variant::UsdM,
        key: Some("api-key".into()),
        secret: Some("secret".into()),
        ..Options::default()
    });
    h.respond("/fapi/v1/exchangeInfo", 200, support::EXCHANGE_INFO);
    h.respond("/fapi/v1/leverageBracket", 200, "[]");
    h.respond("/fapi/v1/ticker/24hr", 200, support::DAILY);
    h.respond("/fapi/v1/ticker/bookTicker", 200, support::BOOK_TICKERS);
    h.respond("/fapi/v1/premiumIndex", 200, support::PREMIUM);
    h.respond("/fapi/v1/listenKey", 200, r#"{"listenKey":"private-key"}"#);
    h.respond(
        "/fapi/v1/positionSide/dual",
        200,
        r#"{"dualSidePosition":true}"#,
    );
    h.respond(
        "/fapi/v3/positionRisk",
        200,
        r#"[{"symbol":"BTCUSDT","positionSide":"LONG","positionAmt":"7","entryPrice":"100","markPrice":"100","unRealizedProfit":"0","leverage":"20","marginType":"cross","notional":"700","liquidationPrice":"50"}]"#,
    );
    h.respond("/fapi/v1/symbolConfig", 200, "[]");
    h.respond("/fapi/v3/account", 200, r#"{"assets":[]}"#);
    h.respond(
        "/fapi/v1/openOrders",
        200,
        r#"[{"symbol":"BTCUSDT","orderId":12,"clientOrderId":"maker","price":"110","origQty":"7","executedQty":"0","type":"LIMIT","side":"SELL","positionSide":"LONG","status":"NEW","timeInForce":"GTC","reduceOnly":true}]"#,
    );
    h.respond("/fapi/v1/openAlgoOrders", 200, "[]");
    let socket = h.socket("/private/ws").unwrap();
    h.event(Event::WsOpened { socket });
    h.answer_open_reads();
    h.requests.clear();
    h
}

/// Binance marks a hedge-mode close reduce-only, but refuses `reduceOnly` in hedge mode,
/// so the modify never sends it, as placement never does.
#[test]
fn a_hedge_mode_modify_never_sends_reduce_only() {
    let mut h = ready_hedged_close();
    assert!(h.engine.store().hedged());
    assert!(row(&h).reduce_only);
    amend(&mut h, 91, Some(111.0), None);
    let modify = h.take("/fapi/v1/order");
    assert_eq!(modify.method, Method::Put);
    assert_eq!(param(&modify.url, "reduceOnly"), None, "{}", modify.url);
}

/// When the modify answer is lost, the AMENDMENT push alone moves a partly filled order.
#[test]
fn an_amendment_push_on_a_partly_filled_order_moves_its_price_and_size() {
    for variant in BOTH {
        let mut h = ready(variant);
        let price = base(variant) + 1.0;
        amend(&mut h, 91, Some(price), Some(9.0));
        let modify = take_modify(&mut h, variant);
        h.event(Event::HttpFailed {
            request: modify.id,
            error: "connection reset",
        });
        let ws = if variant == Variant::CoinM {
            "/ws/coin-key"
        } else {
            "/private/ws"
        };
        h.message(
            ws,
            &format!(
                r#"{{"e":"ORDER_TRADE_UPDATE","E":1,"T":1,"o":{{"s":"{}","c":"maker","S":"BUY","o":"LIMIT","f":"GTC","q":"9","p":"{price}","ap":"0","sp":"0","x":"AMENDMENT","X":"PARTIALLY_FILLED","i":12,"l":"0","z":"2","L":"0","T":1,"t":0,"R":false,"wt":"CONTRACT_PRICE","ot":"LIMIT","ps":"BOTH","cp":false}}}}"#,
                symbol(variant)
            ),
        );
        let order = row(&h);
        assert_eq!(order.price, price, "{variant:?}");
        assert_eq!(order.amount, 9.0, "{variant:?}");
        assert_eq!(order.remaining, 7.0, "{variant:?}");
    }
}
