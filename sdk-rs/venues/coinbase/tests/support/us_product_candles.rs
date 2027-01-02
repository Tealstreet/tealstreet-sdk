//! TEALSTREET-NEXT-FT5: a US account's chart reads its history from an engine without a key, which
//! lists perpetuals only, so the chart stayed empty.
use crate::{Coinbase, Options};
use safe_cex_engine::model::Interval;
use safe_cex_engine::{Action, Command, Engine, Event, HttpRequest, Notice, Response};
use serde_json::{Value, json};

const AT: f64 = 1_800_000_000_000.;

struct Keyless {
    engine: Engine<Coinbase>,
    now: f64,
    timers: Vec<(f64, safe_cex_engine::TimerId)>,
    notices: Vec<Notice>,
}
impl Keyless {
    fn new() -> Self {
        let options = Options {
            public_data_only: true,
            ..Default::default()
        };
        let mut engine =
            safe_cex_engine::test_support::seeded_engine(Coinbase::new(options).unwrap());
        engine.start(AT);
        Self {
            engine,
            now: AT,
            timers: vec![],
            notices: vec![],
        }
    }
    fn requests(&mut self) -> Vec<HttpRequest> {
        let mut requests = vec![];
        for action in safe_cex_engine::test_support::prepared_actions(&mut self.engine, self.now) {
            match action {
                Action::Http(request) => requests.push(request),
                Action::SetTimer { timer, at_ms } => self.timers.push((at_ms, timer)),
                Action::ClearTimer { timer } => self.timers.retain(|(_, own)| *own != timer),
                Action::Notice(notice) => self.notices.push(notice),
                _ => {}
            }
        }
        requests
    }
    fn reply(&mut self, request: &HttpRequest, body: &Value) {
        self.engine.handle(
            self.now,
            Event::HttpResponse {
                request: request.id,
                response: Response {
                    status: 200,
                    headers: "",
                    body: &body.to_string(),
                },
            },
        );
    }
    /// Answers the perpetuals' own start from the live tape, until they are listed and any read that
    /// waited for them has gone out.
    fn listed(&mut self) -> Vec<HttpRequest> {
        for _ in 0..50 {
            let (own, other): (Vec<_>, Vec<_>) = (self.requests().into_iter())
                .partition(|request| request.url.starts_with("https://drb.coinbase.com/"));
            for request in &own {
                let asked: Value = serde_json::from_str(request.body.as_deref().unwrap()).unwrap();
                let mut body: Value = include_str!("../fixtures/drb-public.jsonl")
                    .lines()
                    .map(|line| serde_json::from_str::<Value>(line).unwrap())
                    .find(|row| row["type"] == "http" && row["method"] == asked["method"])
                    .map(|row| serde_json::from_str(row["body"].as_str().unwrap()).unwrap())
                    .unwrap();
                body["id"] = asked["id"].clone();
                self.reply(request, &body);
            }
            let loaded = self.engine.store().loaded();
            if !other.is_empty() || own.is_empty() && loaded.markets && loaded.tickers {
                return other;
            }
            if own.is_empty() {
                self.timers.sort_by(|a, b| a.0.total_cmp(&b.0));
                let (at, timer) = self.timers.remove(0);
                self.now = self.now.max(at);
                self.engine.handle(self.now, Event::TimerFired { timer });
            }
        }
        panic!("the perpetuals load");
    }
    fn candles(&mut self, symbol: &str) {
        self.engine.handle(
            self.now,
            Event::Command(Command::FetchCandles {
                command: 7,
                symbol: symbol.into(),
                interval: Interval::M1,
                limit: Some(2),
                from_ms: Some(AT - 120_000.),
                to_ms: Some(AT),
            }),
        );
    }
}

#[test]
fn a_us_product_has_candles_though_only_perpetuals_are_listed() {
    for (symbol, before_the_markets) in [
        ("BTC-USD", false),
        ("BIT-29JAN27-CDE", false),
        ("BTC-USD", true),
    ] {
        let mut keyless = Keyless::new();
        let requests = if before_the_markets {
            keyless.candles(symbol);
            keyless.listed()
        } else {
            assert!(keyless.listed().is_empty());
            keyless.candles(symbol);
            keyless.requests()
        };
        let [request] = requests.as_slice() else {
            panic!("one read: {requests:?}");
        };
        let start = AT as u64 / 1000 - 120;
        let url = format!(
            "https://api.coinbase.com/api/v3/brokerage/market/products/{symbol}/candles?granularity=ONE_MINUTE&start={start}&"
        );
        assert!(request.url.starts_with(&url), "{}", request.url);
        assert!(request.headers.is_empty(), "sent without a key");
        let row = |at: u64| json!({"start":at.to_string(),"low":"1","high":"3","open":"2","close":"2.5","volume":"4"});
        keyless.reply(request, &json!({"candles":[row(start + 60), row(start)]}));
        keyless.requests();
        let rows: Value = (keyless.notices.iter())
            .find_map(|notice| match notice {
                Notice::CommandDone { command: 7, result } => serde_json::from_str(result).ok(),
                _ => None,
            })
            .unwrap_or_else(|| panic!("{symbol}: {:?}", keyless.notices));
        assert_eq!(rows.as_array().unwrap().len(), 2, "{rows}");
        assert_eq!(rows[0]["timestamp"].as_f64(), Some(start as f64));
    }
}

#[test]
fn an_unknown_perpetual_is_refused_by_name_without_a_request() {
    for symbol in ["NOPE_USDC-PERPETUAL", "BTC-PERP-INTX", "../BTC-USD"] {
        let mut keyless = Keyless::new();
        assert!(keyless.listed().is_empty());
        keyless.candles(symbol);
        assert!(keyless.requests().is_empty());
        assert!(
            keyless.notices.iter().any(|notice| matches!(notice,
                Notice::CommandFailed { command: 7, error } if error.message.ends_with(symbol))),
            "{symbol}: {:?}",
            keyless.notices
        );
    }
}
