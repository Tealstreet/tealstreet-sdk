//! Payload oracles from BingX-API/api-ai-skills swap-{market,trade,account}.
//! fillHistory envelope/time aliases additionally follow the documented TS contract.
use safe_cex_engine::{
    Action, Command, Engine, Event, HttpRequest, Notice, Query, Response, TimerId,
};
use safe_cex_venue_bingx::Bingx;
mod support;
use serde::Deserialize;
use support::Options;

struct Harness {
    engine: Engine<Bingx>,
    requests: Vec<HttpRequest>,
    timers: Vec<(TimerId, f64)>,
    results: Vec<Result<String, String>>,
    errors: Vec<safe_cex_engine::VenueError>,
    now: f64,
}

impl Harness {
    fn new(private: bool) -> Self {
        Self {
            engine: support::engine(Options {
                read_credentials: None,
                public_data_only: !private,
                key: private.then(|| "key".into()),
                secret: private.then(|| "secret".into()),
            }),
            requests: Vec::new(),
            timers: Vec::new(),
            results: Vec::new(),
            errors: Vec::new(),
            now: 1_702_713_615_000.0,
        }
    }

    fn event(&mut self, event: Event<'_>) {
        self.engine.handle(self.now, event);
        for action in safe_cex_engine::test_support::prepared_actions(&mut self.engine, self.now) {
            match action {
                Action::Http(request) => self.requests.push(request),
                Action::SetTimer { timer, at_ms } => {
                    self.timers.retain(|(existing, _)| *existing != timer);
                    self.timers.push((timer, at_ms));
                }
                Action::ClearTimer { timer } => {
                    self.timers.retain(|(existing, _)| *existing != timer)
                }
                Action::Notice(Notice::CommandDone { result, .. }) => self.results.push(Ok(result)),
                Action::Notice(Notice::CommandFailed { error, .. }) => {
                    self.errors.push(error.clone());
                    self.results.push(Err(error.legacy_text()))
                }
                _ => {}
            }
        }
    }

    fn query(&mut self, query: Query) {
        self.event(Event::Command(Command::Query { command: 42, query }));
    }

    fn reply(&mut self, body: &str) {
        let request = self.requests.remove(0);
        self.event(Event::HttpResponse {
            request: request.id,
            response: Response {
                status: 200,
                headers: "",
                body,
            },
        });
    }

    fn tick(&mut self) {
        self.timers.sort_by(|a, b| a.1.total_cmp(&b.1));
        let (timer, at_ms) = self.timers.remove(0);
        self.now = at_ms;
        self.event(Event::TimerFired { timer });
    }

    fn result<T: for<'de> Deserialize<'de>>(&self) -> T {
        serde_json::from_str(self.results.last().unwrap().as_ref().unwrap()).unwrap()
    }
}

#[test]
fn every_history_list_keeps_rate_limit_kind_unblock_delay_and_message() {
    use safe_cex_engine::ErrorKind;
    for query in [
        Query::Fills {
            symbol: Some("BTCUSDT".into()),
            order_id: None,
            from_ms: None,
            to_ms: None,
            limit: None,
        },
        Query::OrderHistory {
            symbol: None,
            from_ms: None,
            to_ms: None,
            limit: None,
        },
        Query::Income {
            symbol: None,
            kind: None,
            from_ms: None,
            to_ms: None,
            limit: None,
        },
        Query::PublicTrades {
            symbol: "BTCUSDT".into(),
            limit: None,
        },
    ] {
        let mut h = Harness::new(true);
        h.query(query);
        let body = format!(
            r#"{{"code":100410,"msg":"请稍后重试; unblocked after {}"}}"#,
            h.now + 90_000.0
        );
        h.reply(&body);
        assert_eq!(h.errors.len(), 1);
        let error = &h.errors[0];
        assert_eq!(error.kind, Some(ErrorKind::RateLimited));
        assert_eq!(error.retry_after_ms, Some(90_000.0));
        assert_eq!(error.venue_code.as_deref(), Some("100410"));
        assert!(!error.message.contains("expected list"));
        assert!(error.message.contains("请稍后重试"));
        assert!(h.requests.is_empty());
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Trade {
    id: String,
    symbol: String,
    price: f64,
    qty: f64,
    quote_qty: f64,
    timestamp: f64,
    side: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Execution {
    id: String,
    timestamp: f64,
    symbol: String,
    order_id: String,
    price: f64,
    qty: f64,
    side: String,
    commission: f64,
    commission_asset: String,
    realized_pnl: Option<f64>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Income {
    symbol: String,
    income_type: String,
    income: f64,
    asset: String,
    timestamp: f64,
    tran_id: String,
    trade_id: Option<String>,
    category: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Order {
    id: String,
    symbol: String,
    side: String,
    #[serde(rename = "type")]
    kind: String,
    status: String,
    price: Option<f64>,
    average_price: Option<f64>,
    amount: f64,
    filled: f64,
    reduce_only: bool,
    position_side: Option<String>,
    created_time: f64,
    updated_time: Option<f64>,
}

fn fills(from: f64, to: f64) -> Query {
    Query::Fills {
        symbol: Some("BTCUSDT".into()),
        order_id: Some("9223372036854775817".into()),
        from_ms: Some(from),
        to_ms: Some(to),
        limit: Some(2),
    }
}

#[test]
fn public_trades_are_unsigned_and_buyer_maker_means_aggressive_sell() {
    // https://github.com/BingX-API/api-ai-skills/blob/main/swap-market/SKILL.md
    let mut h = Harness::new(false);
    h.query(Query::PublicTrades {
        symbol: "BTCUSDT".into(),
        limit: Some(10_000),
    });
    let request = &h.requests[0];
    assert!(request.url.contains("/openApi/swap/v2/quote/trades?"));
    assert!(request.url.contains("symbol=BTC-USDT"));
    assert!(request.url.contains("limit=1000"));
    assert!(!request.url.contains("signature="));
    h.reply(r#"{"code":0,"msg":"","data":[{"id":9223372036854775817,"price":"42000.1","qty":"0.002","quoteQty":"84.0002","time":1702713615000,"buyerMaker":true}]}"#);
    let rows: Vec<Trade> = h.result();
    assert_eq!(rows.len(), 1);
    let row = &rows[0];
    assert_eq!(row.id, "9223372036854775817");
    assert_eq!(row.symbol, "BTCUSDT");
    assert_eq!(
        (row.price, row.qty, row.quote_qty),
        (42000.1, 0.002, 84.0002)
    );
    assert_eq!(row.timestamp, 1_702_713_615_000.0);
    assert_eq!(row.side, "sell");
}

#[test]
fn private_reads_in_public_mode_finish_without_a_request() {
    let mut h = Harness::new(false);
    h.query(fills(1000.0, 2000.0));
    assert!(h.requests.is_empty());
    assert_eq!(h.results, [Ok("[]".into())]);
}

#[test]
fn documented_fill_payloads_support_all_envelopes_and_preserve_execution_ids() {
    // swap-trade: allFillOrders fill fields; fillHistory: fill_orders envelope.
    let data = r#"[{"tradeId":9223372036854775818,"symbol":"BTC-USDT","orderId":9223372036854775817,"side":"BUY","price":"42000.1","qty":"0.002","realizedPnl":"2.5","fee":"-0.042","time":1702713615000}]"#;
    for envelope in [
        data.to_owned(),
        format!(r#"{{"fill_orders":{data}}}"#),
        format!(r#"{{"fill_history_orders":{data}}}"#),
    ] {
        let mut h = Harness::new(true);
        h.query(fills(1_702_713_615_000.0, 1_702_713_615_000.0));
        let url = &h.requests[0].url;
        assert!(url.contains("/openApi/swap/v2/trade/fillHistory?"));
        for parameter in [
            "startTs=1702713615000",
            "endTs=1702713615000",
            "pageSize=2",
            "orderId=9223372036854775817",
            "symbol=BTC-USDT",
            "signature=",
        ] {
            assert!(url.contains(parameter), "{url} lacks {parameter}");
        }
        assert!(!url.contains("startTime="));
        assert!(!url.contains("limit="));
        h.reply(&format!(r#"{{"code":0,"msg":"","data":{envelope}}}"#));
        let rows: Vec<Execution> = h.result();
        assert_eq!(rows.len(), 1);
        let row = &rows[0];
        assert_eq!(row.id, "9223372036854775818");
        assert_eq!(row.order_id, "9223372036854775817");
        assert_eq!(
            (row.timestamp, row.price, row.qty),
            (1_702_713_615.0, 42000.1, 0.002)
        );
        assert_eq!(row.symbol, "BTCUSDT");
        assert_eq!(row.side, "buy");
        assert_eq!(row.commission, 0.042);
        assert_eq!(row.commission_asset, "USDT");
        assert_eq!(row.realized_pnl, Some(2.5));
    }
}

#[test]
fn fill_iso_offsets_and_legacy_field_names_are_timezone_independent() {
    let mut h = Harness::new(true);
    h.query(fills(1_768_295_597_000.0, 1_768_295_597_000.0));
    h.reply(r#"{"code":0,"data":{"fill_history_orders":[{"fillId":"a","order_id":"b","symbol":"BTC-USDC","side":"SELL","filledPrice":"100","volume":"3","filledTime":"2026-01-13T17:13:17.000+08:00","commission":"-0.1","currency":"USDC"}]}}"#);
    let rows: Vec<Execution> = h.result();
    assert_eq!(rows[0].timestamp, 1_768_295_597.0);
    assert_eq!(rows[0].commission_asset, "USDC");
    assert_eq!(rows[0].symbol, "BTCUSDC");
    assert_eq!(rows[0].side, "sell");
}

#[test]
fn official_income_example_keeps_milliseconds_and_categorizes_funding() {
    // https://github.com/BingX-API/api-ai-skills/blob/main/swap-account/SKILL.md
    let mut h = Harness::new(true);
    h.query(Query::Income {
        symbol: Some("LDOUSDT".into()),
        kind: Some("FUNDING_FEE".into()),
        from_ms: None,
        to_ms: None,
        limit: None,
    });
    assert!(h.requests[0].url.contains("incomeType=FUNDING_FEE"));
    h.reply(r#"{"code":0,"msg":"","data":[{"symbol":"LDO-USDT","incomeType":"FUNDING_FEE","income":"-0.0292","asset":"USDT","info":"Funding Fee","time":1702713615000,"tranId":"170***6*2_3*9_20***97","tradeId":"170***6*2_3*9_20***97"}]}"#);
    let rows: Vec<Income> = h.result();
    let row = &rows[0];
    assert_eq!(row.symbol, "LDOUSDT");
    assert_eq!(row.income_type, "FUNDING_FEE");
    assert_eq!(row.income, -0.0292);
    assert_eq!(row.asset, "USDT");
    assert_eq!(row.timestamp, 1_702_713_615_000.0);
    assert_eq!(row.tran_id, "170***6*2_3*9_20***97");
    assert_eq!(row.trade_id.as_deref(), Some("170***6*2_3*9_20***97"));
    assert_eq!(row.category, "funding");
}

#[test]
fn order_history_uses_binance_shape_and_lossless_ids() {
    let mut h = Harness::new(true);
    h.query(Query::OrderHistory {
        symbol: None,
        from_ms: None,
        to_ms: None,
        limit: None,
    });
    assert!(h.requests[0].url.contains("/trade/allOrders?"));
    h.reply(r#"{"code":0,"data":[{"orderId":9223372036854775817,"symbol":"BTC-USDT","side":"BUY","positionSide":"LONG","type":"LIMIT","origQty":"0.01","executedQty":"0.005","price":"42000","avgPrice":"41999","status":"CANCELED","time":1702713615000,"updateTime":1702713616000}]}"#);
    let rows: Vec<Order> = h.result();
    let row = &rows[0];
    assert_eq!(row.id, "9223372036854775817");
    assert_eq!(row.symbol, "BTCUSDT");
    assert_eq!(row.side, "buy");
    assert_eq!(row.kind, "limit");
    assert_eq!(row.status, "canceled");
    assert_eq!(row.price, Some(42000.0));
    assert_eq!(row.average_price, Some(41999.0));
    assert_eq!((row.amount, row.filled), (0.01, 0.005));
    assert!(!row.reduce_only);
    assert_eq!(row.position_side.as_deref(), Some("long"));
    assert_eq!(row.created_time, 1_702_713_615_000.0);
    assert_eq!(row.updated_time, Some(1_702_713_616_000.0));
}

#[test]
fn fill_paging_uses_native_pages_and_preserves_distinct_executions() {
    let mut h = Harness::new(true);
    h.query(fills(1000.0, 3000.0));
    h.reply(r#"{"code":0,"data":{"fill_orders":[{"tradeId":"a","orderId":"o","side":"BUY","price":"1","qty":"1","time":2500},{"tradeId":"b","orderId":"o","side":"BUY","price":"1","qty":"1","time":1500}]}}"#);
    h.tick();
    assert!(h.requests[0].url.contains("pageIndex=2"));
    assert!(h.requests[0].url.contains("endTs=3000"));
    h.reply(r#"{"code":0,"data":{"fill_orders":[{"tradeId":"b","orderId":"o","side":"BUY","price":"1","qty":"1","time":1500},{"tradeId":"c","orderId":"o","side":"BUY","price":"1","qty":"1","time":1000}]}}"#);
    h.tick();
    h.reply(r#"{"code":0,"data":{"fill_orders":[{"tradeId":"c","orderId":"o","side":"BUY","price":"1","qty":"1","time":1000}]}}"#);
    let rows: Vec<Execution> = h.result();
    assert_eq!(
        rows.iter().map(|row| row.id.as_str()).collect::<Vec<_>>(),
        ["a", "b", "c"]
    );
}

#[test]
fn fractional_fill_bounds_accept_executions_on_the_encoded_integer_window() {
    // startTs/endTs go out floored, and paging walks that same integer window.
    let mut h = Harness::new(true);
    h.query(fills(1000.75, 3000.5));
    assert!(
        h.requests[0].url.contains("startTs=1000&"),
        "{}",
        h.requests[0].url
    );
    assert!(
        h.requests[0].url.contains("endTs=3000&"),
        "{}",
        h.requests[0].url
    );
    h.reply(r#"{"code":0,"data":{"fill_orders":[{"tradeId":"end","orderId":"o","side":"BUY","price":"1","qty":"1","time":3000},{"tradeId":"start","orderId":"o","side":"BUY","price":"1","qty":"1","time":1000}]}}"#);
    h.tick();
    h.reply(r#"{"code":0,"data":{"fill_orders":[]}}"#);
    let rows: Vec<Execution> = h.result();
    assert_eq!(
        rows.iter().map(|row| row.id.as_str()).collect::<Vec<_>>(),
        ["end", "start"]
    );
}

#[test]
fn fills_reported_outside_the_requested_window_are_kept_without_failing_the_read() {
    // BingX filters by its own execution time; a row whose reported time falls
    // outside the window is still this account's fill (TEALSTREET-NEXT-F71).
    let mut h = Harness::new(true);
    h.query(fills(1000.0, 3000.0));
    h.reply(r#"{"code":0,"data":{"fill_orders":[{"tradeId":"after","orderId":"o","side":"BUY","price":"1","qty":"1","time":3500},{"tradeId":"before","orderId":"o","side":"BUY","price":"1","qty":"1","time":500}]}}"#);
    h.tick();
    h.reply(r#"{"code":0,"data":{"fill_orders":[]}}"#);
    let rows: Vec<Execution> = h.result();
    assert_eq!(
        rows.iter().map(|row| row.id.as_str()).collect::<Vec<_>>(),
        ["after", "before"]
    );
    assert!(h.errors.is_empty());
}

#[test]
fn failed_page_reports_error_without_a_partial_success() {
    let mut h = Harness::new(true);
    h.query(fills(1000.0, 3000.0));
    h.reply(r#"{"code":0,"data":{"fill_orders":[{"tradeId":"a","orderId":"o","side":"BUY","price":"1","qty":"1","time":2500},{"tradeId":"b","orderId":"o","side":"BUY","price":"1","qty":"1","time":2500}]}}"#);
    h.tick();
    h.reply(r#"{"code":109400,"msg":"invalid query","data":null}"#);
    assert_eq!(h.results.len(), 1);
    assert!(h.results[0].as_ref().unwrap_err().contains("109400"));
}

#[test]
fn streamed_error_envelope_and_malformed_row_fail_the_command() {
    for body in [
        r#"{"code":109400,"msg":"invalid query","data":[]}"#,
        r#"{"code":0,"data":[{"id":"a","price":"1","qty":"2","quoteQty":"2","time":1000,"buyerMaker":true},{"id":"b","price":"bad","qty":"2","quoteQty":"2","time":1000,"buyerMaker":true}]}"#,
    ] {
        let mut h = Harness::new(false);
        h.query(Query::PublicTrades {
            symbol: "BTCUSDT".into(),
            limit: None,
        });
        h.reply(body);
        assert!(h.results[0].is_err());
    }
}

#[test]
fn order_history_splits_ranges_at_the_seven_day_api_limit() {
    let mut h = Harness::new(true);
    h.query(Query::OrderHistory {
        symbol: Some("BTCUSDT".into()),
        from_ms: Some(0.0),
        to_ms: Some(1_209_600_000.0),
        limit: None,
    });
    assert!(h.requests[0].url.contains("startTime=0"));
    assert!(h.requests[0].url.contains("endTime=604800000"));
    h.reply(r#"{"code":0,"data":[]}"#);
    h.tick();
    assert!(h.requests[0].url.contains("startTime=604800000"));
    assert!(h.requests[0].url.contains("endTime=1209600000"));
    h.reply(r#"{"code":0,"data":[]}"#);
    h.tick();
    assert_eq!(h.results, [Ok("[]".into())]);
}

#[test]
fn public_trade_decoder_accepts_chunked_http_without_buffering_the_list() {
    let mut h = Harness::new(false);
    h.query(Query::PublicTrades {
        symbol: "BTCUSDT".into(),
        limit: None,
    });
    let request = h.requests.remove(0).id;
    h.event(Event::HttpStart {
        request,
        status: 200,
        headers: "",
    });
    let body = br#"{"code":0,"data":[{"id":1,"price":"1","qty":"2","quoteQty":"2","time":1000,"buyerMaker":false}]}"#;
    for chunk in body.chunks(7) {
        h.event(Event::HttpChunk {
            request,
            data: chunk,
        });
    }
    h.event(Event::HttpEnd { request });
    let rows: Vec<Trade> = h.result();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].side, "buy");
}

#[test]
fn full_fill_pages_at_one_millisecond_walk_native_pages_until_empty() {
    let mut h = Harness::new(true);
    h.query(fills(1000.0, 1000.0));
    assert!(h.requests[0].url.contains("pageIndex=1"));
    h.reply(r#"{"code":0,"data":{"fill_orders":[{"tradeId":"a","orderId":"o","side":"BUY","price":"1","qty":"1","time":1000},{"tradeId":"b","orderId":"o","side":"BUY","price":"1","qty":"1","time":1000}]}}"#);
    assert!(h.results.is_empty());
    h.tick();
    assert!(h.requests[0].url.contains("pageIndex=2"));
    assert!(h.requests[0].url.contains("startTs=1000"));
    assert!(h.requests[0].url.contains("endTs=1000"));
    h.reply(r#"{"code":0,"data":{"fill_orders":[{"tradeId":"c","orderId":"o","side":"BUY","price":"1","qty":"1","time":1000},{"tradeId":"d","orderId":"o","side":"BUY","price":"1","qty":"1","time":1000}]}}"#);
    assert!(h.results.is_empty());
    h.tick();
    assert!(h.requests[0].url.contains("pageIndex=3"));
    h.reply(r#"{"code":0,"data":{"fill_orders":[]}}"#);
    let rows: Vec<Execution> = h.result();
    assert_eq!(
        rows.iter().map(|row| row.id.as_str()).collect::<Vec<_>>(),
        ["a", "b", "c", "d"]
    );
}

#[test]
fn ignored_native_page_cursor_fails_instead_of_claiming_completeness() {
    let mut h = Harness::new(true);
    h.query(fills(1000.0, 1000.0));
    let page = r#"{"code":0,"data":{"fill_orders":[{"tradeId":"a","orderId":"o","side":"BUY","price":"1","qty":"1","time":1000},{"tradeId":"b","orderId":"o","side":"BUY","price":"1","qty":"1","time":1000}]}}"#;
    h.reply(page);
    h.tick();
    h.reply(page);
    assert!(h.results[0].as_ref().unwrap_err().contains("pagination"));
    assert!(h.requests.is_empty());
}

#[test]
fn native_fill_pages_reset_across_disjoint_seven_day_windows() {
    let mut h = Harness::new(true);
    h.query(fills(0.0, 1_209_600_000.0));
    assert!(h.requests[0].url.contains("endTs=604800000"));
    h.reply(r#"{"code":0,"data":{"fill_orders":[]}}"#);
    h.tick();
    assert!(h.requests[0].url.contains("startTs=604800001"));
    assert!(h.requests[0].url.contains("endTs=1209600000"));
    assert!(h.requests[0].url.contains("pageIndex=1"));
    h.reply(r#"{"code":0,"data":{"fill_orders":[]}}"#);
    assert_eq!(h.results, [Ok("[]".into())]);
}

#[test]
fn saturated_equal_bound_order_and_income_reads_report_incompleteness() {
    let mut h = Harness::new(true);
    h.query(Query::OrderHistory {
        symbol: None,
        from_ms: Some(1000.0),
        to_ms: Some(1000.0),
        limit: Some(1),
    });
    h.reply(r#"{"code":0,"data":[{"orderId":"a","symbol":"BTC-USDT","side":"BUY","type":"LIMIT","status":"FILLED","origQty":"1","executedQty":"1","price":"1","time":1000}]}"#);
    assert!(h.results[0].as_ref().unwrap_err().contains("incomplete"));
    let mut h = Harness::new(true);
    h.query(Query::Income {
        symbol: None,
        kind: None,
        from_ms: Some(1000.0),
        to_ms: Some(1000.0),
        limit: Some(1),
    });
    h.reply(r#"{"code":0,"data":[{"symbol":"BTC-USDT","incomeType":"FUNDING_FEE","income":"1","asset":"USDT","time":1000,"tranId":"a"}]}"#);
    assert!(h.results[0].as_ref().unwrap_err().contains("incomplete"));
}

#[test]
fn blank_or_missing_mandatory_native_identifiers_fail_without_deduplication() {
    for id in ["", " "] {
        let mut h = Harness::new(true);
        h.query(Query::OrderHistory {
            symbol: None,
            from_ms: Some(1000.0),
            to_ms: Some(2000.0),
            limit: Some(2),
        });
        h.reply(&format!(r#"{{"code":0,"data":[{{"orderId":"{id}","symbol":"BTC-USDT","side":"BUY","type":"LIMIT","status":"FILLED","origQty":"1","executedQty":"1","price":"1","time":1000}}]}}"#));
        assert!(h.results[0].is_err());
        let mut h = Harness::new(true);
        h.query(fills(1000.0, 1000.0));
        h.reply(&format!(r#"{{"code":0,"data":{{"fill_orders":[{{"tradeId":"{id}","orderId":"o","side":"BUY","price":"1","qty":"1","time":1000}}]}}}}"#));
        assert!(h.results[0].is_err());
    }
    let mut h = Harness::new(true);
    h.query(fills(1000.0, 1000.0));
    h.reply(r#"{"code":0,"data":{"fill_orders":[{"orderId":"o","side":"BUY","price":"1","qty":"1","time":1000}]}}"#);
    assert!(h.results[0].is_err());
}

#[test]
fn oversized_iso_year_is_an_error_and_cannot_panic_the_engine() {
    let mut h = Harness::new(true);
    h.query(fills(1000.0, 1000.0));
    h.reply(r#"{"code":0,"data":{"fill_orders":[{"tradeId":"a","orderId":"o","side":"BUY","price":"1","qty":"1","filledTime":"10000000-01-01T00:00:00Z"}]}}"#);
    assert!(h.results[0].as_ref().unwrap_err().contains("timestamp"));
}

#[test]
fn historical_orders_accept_documented_working_status_and_string_boolean() {
    let mut h = Harness::new(true);
    h.query(Query::OrderHistory {
        symbol: None,
        from_ms: None,
        to_ms: None,
        limit: None,
    });
    h.reply(r#"{"code":0,"data":[{"orderId":"a","symbol":"BTC-USDT","side":"BUY","type":"LIMIT","status":"WORKING","origQty":"1","executedQty":"0","price":"1","time":1000,"reduceOnly":"true"}]}"#);
    let rows: Vec<Order> = h.result();
    assert_eq!(rows[0].status, "open");
    assert!(rows[0].reduce_only);
}

#[test]
fn fills_stream_chunked_direct_and_both_nested_aliases_without_losing_rows() {
    let rows = r#"[{"tradeId":9223372036854775818,"orderId":"o","side":"BUY","filledPrice":"10","volume":"0.1","filledTm":"1000","commission":"-0.01","currency":"USDT"}]"#;
    for data in [
        rows.to_owned(),
        format!(r#"{{"fill_orders":{rows}}}"#),
        format!(r#"{{"fill_history_orders":{rows}}}"#),
    ] {
        for width in [1, 7, 1000] {
            let mut h = Harness::new(true);
            h.query(fills(1000.0, 1000.0));
            let request = h.requests.remove(0).id;
            h.event(Event::HttpStart {
                request,
                status: 200,
                headers: "",
            });
            // Code after the array must still be checked after streamed rows.
            let body = format!(r#"{{"data":{data},"code":0,"msg":""}}"#);
            for chunk in body.as_bytes().chunks(width) {
                h.event(Event::HttpChunk {
                    request,
                    data: chunk,
                });
            }
            h.event(Event::HttpEnd { request });
            let rows: Vec<Execution> = h.result();
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].id, "9223372036854775818");
            assert_eq!(rows[0].timestamp, 1.0);
            assert_eq!(
                (rows[0].price, rows[0].qty, rows[0].commission),
                (10.0, 0.1, 0.01)
            );
        }
    }
}

#[test]
fn fills_stream_error_metadata_and_truncation_discard_already_decoded_rows() {
    let row = r#"{"tradeId":"a","orderId":"o","side":"BUY","price":"1","qty":"1","time":1000}"#;
    for body in [
        format!(r#"{{"data":{{"fill_orders":[{row}]}},"code":109400,"msg":"denied"}}"#),
        format!(r#"{{"code":0,"data":{{"fill_history_orders":[{row}"#),
    ] {
        let mut h = Harness::new(true);
        h.query(fills(1000.0, 1000.0));
        h.reply(&body);
        assert_eq!(h.results.len(), 1);
        assert!(h.results[0].is_err());
    }
}

/// A live user's answer on d5649b9a: the order list sits under data.orders, here empty.
#[test]
fn order_history_reads_its_list_under_data_orders() {
    let mut h = Harness::new(true);
    h.query(Query::OrderHistory {
        symbol: None,
        from_ms: None,
        to_ms: None,
        limit: None,
    });
    h.reply(r#"{"code":0,"msg":"","data":{"orders":[]}}"#);
    let rows: Vec<Order> = h.result();
    assert!(rows.is_empty());
}

#[test]
fn history_refusals_keep_typed_kind_closed_cause_and_native_code() {
    use safe_cex_engine::{ErrorCause, ErrorKind};
    for (status, code, kind, cause) in [
        (200, 100410, ErrorKind::RateLimited, "HISTORY_RATE_LIMITED"),
        (200, 100413, ErrorKind::AuthInvalid, "HISTORY_AUTH_INVALID"),
        (
            200,
            100004,
            ErrorKind::AuthPermission,
            "HISTORY_AUTH_PERMISSION",
        ),
        (
            200,
            109400,
            ErrorKind::InvalidInput,
            "HISTORY_INVALID_PARAMS",
        ),
        (200, 999999, ErrorKind::Rejected, "HISTORY_VENUE_ERROR"),
        (
            503,
            100413,
            ErrorKind::VenueUnavailable,
            "HISTORY_VENUE_ERROR",
        ),
    ] {
        let mut h = Harness::new(true);
        h.query(Query::Fills {
            symbol: Some("BTCUSDT".into()),
            order_id: None,
            from_ms: Some(h.now - 1000.0),
            to_ms: Some(h.now),
            limit: None,
        });
        let request = h.requests.remove(0);
        let body = serde_json::json!({"code":code, "msg":"refused"}).to_string();
        h.event(Event::HttpResponse {
            request: request.id,
            response: Response {
                status,
                headers: "",
                body: &body,
            },
        });
        assert_eq!(h.errors.len(), 1);
        let error = &h.errors[0];
        assert_eq!(error.kind, Some(kind));
        assert_eq!(serde_json::to_value(error).unwrap()["causeCode"], cause);
        assert_eq!(error.venue_code.as_deref(), Some(code.to_string().as_str()));
        assert_eq!(error.outcome, None);
        assert!(h.requests.is_empty());
    }
    let mut h = Harness::new(true);
    h.query(Query::Fills {
        symbol: Some("BTCUSDT".into()),
        order_id: None,
        from_ms: Some(h.now - 1000.0),
        to_ms: Some(h.now),
        limit: None,
    });
    h.reply(r#"{"code":0,"data":{}}"#);
    assert_eq!(h.errors[0].kind, Some(ErrorKind::Internal));
    assert_eq!(h.errors[0].cause_code, Some(ErrorCause::HistoryDecode));
}

fn diagnostic_income_query() -> Query {
    Query::Income {
        symbol: None,
        kind: None,
        from_ms: None,
        to_ms: None,
        limit: None,
    }
}

fn diagnostic_orders_query() -> Query {
    Query::OrderHistory {
        symbol: None,
        from_ms: None,
        to_ms: None,
        limit: None,
    }
}

fn diagnostic_income_row() -> serde_json::Value {
    serde_json::json!({"symbol":"BTC-USDT","incomeType":"FUNDING_FEE","income":"0.25",
        "asset":"USDT","time":1702713615000_u64,"tranId":"private-tran-canary","tradeId":"private-trade-canary"})
}

fn diagnostic_order_row() -> serde_json::Value {
    serde_json::json!({"orderId":"private-order-canary","symbol":"BTC-USDT","side":"BUY",
        "type":"LIMIT","status":"NEW","price":"10","avgPrice":"0","origQty":"2",
        "executedQty":"0","time":1702713615000_u64,"updateTime":1702713615000_u64})
}

fn expect_decode_shape(
    query: Query,
    body: &str,
    [schema, reason, field, expected, actual, envelope_code]: [&str; 6],
) {
    let mut h = Harness::new(true);
    h.query(query);
    h.reply(body);
    assert_eq!(h.errors.len(), 1);
    let error = serde_json::to_value(&h.errors[0]).unwrap();
    assert_eq!(error["kind"], "internal");
    assert_eq!(error["causeCode"], "HISTORY_DECODE");
    assert_eq!(
        error["historyDecode"],
        serde_json::json!({"schema":schema,"reason":reason,
        "shape":{"field":field,"expected":expected,"actual":actual,"envelopeCode":envelope_code}})
    );
    let wire = serde_json::to_string(&error).unwrap();
    assert!(
        !wire.contains("private-"),
        "diagnostic must not expose native row values"
    );
    assert!(h.requests.is_empty());
}

#[test]
fn income_decode_identifies_closed_field_and_json_types_without_values() {
    for (name, value, field, expected, actual) in [
        (
            "income",
            serde_json::Value::Null,
            "row.income",
            "numberOrNumericString",
            "null",
        ),
        (
            "incomeType",
            serde_json::json!(7),
            "row.incomeType",
            "string",
            "number",
        ),
        (
            "time",
            serde_json::json!({"private-amount-canary":1}),
            "row.time",
            "numberOrNumericString",
            "object",
        ),
    ] {
        let mut row = diagnostic_income_row();
        row[name] = value;
        let body = serde_json::json!({"code":0,"data":[row]}).to_string();
        expect_decode_shape(
            diagnostic_income_query(),
            &body,
            [
                "bingxIncome",
                "fieldType",
                field,
                expected,
                actual,
                "present",
            ],
        );
    }
    let mut row = diagnostic_income_row();
    row.as_object_mut().unwrap().remove("tranId");
    expect_decode_shape(
        diagnostic_income_query(),
        &serde_json::json!({"code":0,"data":[row]}).to_string(),
        [
            "bingxIncome",
            "fieldType",
            "row.tranId",
            "stringOrInteger",
            "missing",
            "present",
        ],
    );
}

#[test]
fn non_object_history_rows_keep_their_type_without_treating_arrays_as_structs() {
    for (row, actual) in [
        ("[]", "array"),
        ("null", "null"),
        ("false", "boolean"),
        ("7", "number"),
    ] {
        expect_decode_shape(
            diagnostic_income_query(),
            &format!(r#"{{"code":0,"data":[{row}]}}"#),
            [
                "bingxIncome",
                "rowShape",
                "row",
                "object",
                actual,
                "present",
            ],
        );
    }
}

#[test]
fn orders_decode_identifies_closed_field_and_value_refusals_without_values() {
    let mut row = diagnostic_order_row();
    row["origQty"] = serde_json::json!({"private-quantity-canary":2});
    expect_decode_shape(
        diagnostic_orders_query(),
        &serde_json::json!({"code":0,"data":{"orders":[row]}}).to_string(),
        [
            "bingxOrders",
            "fieldType",
            "row.origQty",
            "numberOrNumericString",
            "object",
            "present",
        ],
    );
    let mut row = diagnostic_order_row();
    row["status"] = serde_json::json!("private-status-canary");
    expect_decode_shape(
        diagnostic_orders_query(),
        &serde_json::json!({"code":0,"data":[row]}).to_string(),
        [
            "bingxOrders",
            "orderStatus",
            "row.status",
            "string",
            "string",
            "present",
        ],
    );
}

#[test]
fn history_envelope_diagnostics_distinguish_missing_code_and_wrong_containers() {
    expect_decode_shape(
        diagnostic_income_query(),
        r#"{"data":[]}"#,
        [
            "bingxIncome",
            "envelopeCode",
            "code",
            "integer",
            "missing",
            "absent",
        ],
    );
    expect_decode_shape(
        diagnostic_income_query(),
        r#"{"code":0,"data":"private-body-canary"}"#,
        [
            "bingxIncome",
            "dataShape",
            "data",
            "array",
            "string",
            "present",
        ],
    );
    expect_decode_shape(
        diagnostic_orders_query(),
        r#"{"code":0,"data":{"orders":{}}}"#,
        [
            "bingxOrders",
            "dataShape",
            "data.orders",
            "array",
            "object",
            "present",
        ],
    );
    expect_decode_shape(
        diagnostic_income_query(),
        "<html>private-body-canary</html>",
        [
            "bingxIncome",
            "envelopeShape",
            "root",
            "object",
            "invalidJson",
            "unavailable",
        ],
    );
}

#[test]
fn documented_rest_partiallyfilled_history_status_is_open() {
    let mut h = Harness::new(true);
    h.query(diagnostic_orders_query());
    let mut row = diagnostic_order_row();
    row["status"] = serde_json::json!("PARTIALLYFILLED");
    row["executedQty"] = serde_json::json!("1");
    h.reply(&serde_json::json!({"code":0,"data":{"orders":[row]}}).to_string());
    let rows: Vec<Order> = h.result();
    assert_eq!(rows[0].status, "open");
    assert_eq!(rows[0].filled, 1.0);
}

#[test]
fn documented_rest_failed_history_status_is_canceled() {
    let mut h = Harness::new(true);
    h.query(diagnostic_orders_query());
    let mut row = diagnostic_order_row();
    row["status"] = serde_json::json!("FAILED");
    h.reply(&serde_json::json!({"code":0,"data":[row]}).to_string());
    let rows: Vec<Order> = h.result();
    assert_eq!(rows[0].status, "canceled");
}

#[test]
fn non_json_http_refusal_is_not_relabelled_as_a_row_decode_failure() {
    for query in [diagnostic_income_query(), diagnostic_orders_query()] {
        let mut h = Harness::new(true);
        h.query(query);
        let request = h.requests.remove(0);
        h.event(Event::HttpResponse {
            request: request.id,
            response: Response {
                status: 403,
                headers: "Content-Type: text/html",
                body: "<html>edge refusal</html>",
            },
        });
        assert_eq!(h.errors.len(), 1);
        let error = serde_json::to_value(&h.errors[0]).unwrap();
        assert_eq!(error["kind"], "authPermission");
        assert_eq!(error["causeCode"], "HISTORY_AUTH_PERMISSION");
        assert!(error.get("historyDecode").is_none());
        assert!(h.requests.is_empty());
    }
}
