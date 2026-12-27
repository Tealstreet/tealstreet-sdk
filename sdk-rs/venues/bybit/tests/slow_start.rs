//! Startup on a link too slow for the whole catalogue in one read (TEAL-119): finished pages
//! stay, the next try asks for less, and a list stitched across a failure must prove its paging.
mod support;
use safe_cex_engine::Event;
use safe_cex_engine::HttpRequest;
use safe_cex_venue_bybit::Variant;
use serde_json::{Value, json};
use support::{Harness, INSTRUMENTS, Options, PRELAUNCH};

const LIST: &str = "/v5/market/instruments-info";
/// How long a full page and a smaller one may take.
const FULL_MS: f64 = 45_000.0;
const SMALLER_MS: f64 = 65_000.0;
/// The worker starts the engine over after this long without a finished read.
const WORKER_IDLE_MS: f64 = 120_000.0;

/// The page Bybit sends for these coins, with its `first=..&last=..` cursor form.
fn page(coins: &[&str], more: bool) -> String {
    let mut body: Value = serde_json::from_str(INSTRUMENTS).unwrap();
    let row = body["result"]["list"][0].clone();
    let rows: Vec<Value> = coins
        .iter()
        .map(|coin| {
            let mut row = row.clone();
            row["symbol"] = json!(format!("{coin}USDT"));
            row["baseCoin"] = json!(coin);
            row
        })
        .collect();
    body["result"]["list"] = json!(rows);
    body["result"]["nextPageCursor"] = json!(if more { cursor(coins) } else { String::new() });
    body.to_string()
}
fn cursor(coins: &[&str]) -> String {
    format!(
        "first%3D{}USDT%26last%3D{}USDT",
        coins[0],
        coins[coins.len() - 1]
    )
}
fn start() -> Harness {
    let mut h = Harness::started(Options {
        public_data_only: true,
        ..Options::default()
    });
    h.respond("status=PreLaunch", 200, PRELAUNCH);
    h
}
fn param(request: &HttpRequest, name: &str) -> Option<String> {
    let (_, query) = request.url.split_once('?')?;
    query
        .split('&')
        .find_map(|pair| pair.strip_prefix(&format!("{name}=")).map(str::to_owned))
}
/// The next list request, once its backoff has run.
fn next(h: &mut Harness) -> HttpRequest {
    for _ in 0..120 {
        if h.has_request(LIST) {
            return h.take(LIST);
        }
        h.advance(500.0);
    }
    panic!("no list request: {:?}", h.paths());
}
fn times_out(h: &mut Harness) {
    h.take(LIST);
    h.advance(FULL_MS);
}
fn symbols(h: &Harness) -> Vec<String> {
    let markets = h.engine.store().markets();
    markets.iter().map(|m| m.symbol.clone()).collect()
}
fn loaded(h: &Harness) -> bool {
    !h.engine.store().markets().is_empty()
}

#[test]
fn pages_that_each_take_a_minute_load_after_the_full_page_times_out() {
    let mut h = start();
    let full = h.take(LIST);
    assert_eq!(param(&full, "limit").as_deref(), Some("1000"));
    h.advance(FULL_MS);
    let pages: [&[&str]; 4] = [&["AAA", "BBB"], &["CCC", "DDD"], &["EEE"], &["FFF"]];
    let mut asked = None;
    for (index, coins) in pages.iter().enumerate() {
        let request = next(&mut h);
        assert_eq!(param(&request, "limit").as_deref(), Some("250"));
        assert_eq!(param(&request, "cursor").is_some(), asked.is_some());
        asked = Some(cursor(coins));
        h.advance(60_000.0);
        assert!(!loaded(&h), "nothing is published before the last page");
        h.reply(request.id, 200, &page(coins, index + 1 < pages.len()));
    }
    assert_eq!(
        symbols(&h),
        [
            "AAAUSDT", "BBBUSDT", "CCCUSDT", "DDDUSDT", "EEEUSDT", "FFFUSDT"
        ]
    );
    assert!(h.startup_failures.is_empty());
}

#[test]
fn a_full_page_and_one_smaller_page_fit_in_the_workers_idle_window() {
    let mut h = start();
    let from = h.now;
    h.take(LIST);
    h.advance(FULL_MS - 1.0);
    assert!(!h.has_request(LIST));
    h.advance(1.0);
    let smaller = next(&mut h);
    assert_eq!(param(&smaller, "limit").as_deref(), Some("250"));
    // `next` looks every 500 ms, so the read may already be that old.
    h.advance(SMALLER_MS - 1_000.0);
    assert!(h.now - from < WORKER_IDLE_MS - 5_000.0);
    h.reply(smaller.id, 200, &page(&["AAA"], false));
    assert_eq!(symbols(&h), ["AAAUSDT"]);
}

/// Spot sends no `limit` or cursor: a retry could not ask for less, so it is not cut short.
#[test]
fn the_spot_list_keeps_the_whole_discovery_window() {
    let mut h = Harness::started(Options {
        public_data_only: true,
        variant: Variant::Spot,
        ..Options::default()
    });
    let list = h.take(LIST);
    assert_eq!(param(&list, "limit"), None);
    h.advance(89_000.0);
    assert!(!h.has_request(LIST));
    h.advance(1_000.0);
    assert_eq!(param(&next(&mut h), "limit"), None);
}

#[test]
fn a_page_that_times_out_is_asked_again_smaller_without_the_finished_ones() {
    let mut h = start();
    h.respond(LIST, 200, &page(&["AAA", "BBB"], true));
    let second = h.take(LIST);
    let at = param(&second, "cursor").expect("the second page has a cursor");
    h.advance(FULL_MS);
    for limit in ["250", "62", "50", "50"] {
        let again = next(&mut h);
        assert_eq!(param(&again, "cursor").as_ref(), Some(&at));
        assert_eq!(param(&again, "limit").as_deref(), Some(limit));
        h.advance(SMALLER_MS);
    }
    let again = next(&mut h);
    h.reply(again.id, 200, &page(&["CCC"], true));
    let last = next(&mut h);
    assert_ne!(param(&last, "cursor").as_ref(), Some(&at));
    assert!(!loaded(&h));
    h.reply(last.id, 200, &page(&["DDD"], false));
    assert_eq!(symbols(&h), ["AAAUSDT", "BBBUSDT", "CCCUSDT", "DDDUSDT"]);
}

#[test]
fn a_cut_connection_keeps_the_pages_and_their_size() {
    let mut h = start();
    h.respond(LIST, 200, &page(&["AAA"], true));
    let second = h.take(LIST);
    h.event(Event::HttpFailed {
        request: second.id,
        error: "scripted outage",
    });
    let again = next(&mut h);
    assert_eq!(param(&again, "cursor"), param(&second, "cursor"));
    assert_eq!(param(&again, "limit").as_deref(), Some("1000"));
    h.reply(again.id, 503, "busy");
    let again = next(&mut h);
    assert_eq!(param(&again, "cursor"), param(&second, "cursor"));
    h.reply(again.id, 200, &page(&["BBB"], false));
    assert_eq!(symbols(&h), ["AAAUSDT", "BBBUSDT"]);
}

/// A resumed page that does not follow the held ones proves nothing about what lies between.
#[test]
fn a_resumed_page_that_does_not_carry_on_starts_the_list_over() {
    let same_cursor = {
        let mut body: Value = serde_json::from_str(&page(&["CCC"], true)).unwrap();
        body["result"]["nextPageCursor"] = json!(cursor(&["AAA", "BBB"]));
        body.to_string()
    };
    for (case, status, answer) in [
        ("an empty last page", 200, page_of_none()),
        ("the first page again", 200, page(&["AAA", "BBB"], false)),
        ("an overlap", 200, page(&["BBB", "CCC"], false)),
        ("the same cursor", 200, same_cursor),
        (
            "a refused cursor",
            200,
            r#"{"retCode":10001,"retMsg":"params error: cursor","result":{}}"#.to_owned(),
        ),
        (
            "a success without a list",
            200,
            r#"{"retCode":0,"retMsg":"OK","result":{}}"#.to_owned(),
        ),
    ] {
        let mut h = start();
        h.respond(LIST, 200, &page(&["AAA", "BBB"], true));
        times_out(&mut h);
        let resumed = next(&mut h);
        assert!(param(&resumed, "cursor").is_some());
        h.reply(resumed.id, status, &answer);
        assert!(!loaded(&h), "{case} was published as the whole list");
        let again = next(&mut h);
        assert_eq!(param(&again, "cursor"), None, "{case}");
        assert_eq!(param(&again, "limit").as_deref(), Some("250"), "{case}");
        h.reply(again.id, 200, &page(&["AAA", "BBB", "CCC"], false));
        assert_eq!(symbols(&h), ["AAAUSDT", "BBBUSDT", "CCCUSDT"], "{case}");
    }
}
fn page_of_none() -> String {
    PRELAUNCH.to_owned()
}
