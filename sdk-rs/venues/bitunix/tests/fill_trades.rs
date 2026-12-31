//! An order's later fills are priced by their real trades, looked up together (TEAL-1453).
mod support;
use safe_cex_engine::{Action, Event, HttpRequest, Response, SocketId, TimerId};
use support::*;

const TRADES: &str = "/trade/get_history_trades";
/// A trade's ID, and its amount and price.
type Known = (Option<String>, String, f64, f64);

struct Harness {
    engine: TestEngine,
    socket: SocketId,
    now: f64,
    timers: Vec<(TimerId, f64)>,
    looked: Vec<HttpRequest>,
    /// The open orders Bitunix lists; its other account reads stay unanswered.
    listed: String,
}
impl Harness {
    fn new() -> Self {
        let (engine, socket) = startup();
        let mut h = Self {
            engine,
            socket,
            now: 100.0,
            timers: Vec::new(),
            looked: Vec::new(),
            listed: String::new(),
        };
        h.collect();
        h.fills();
        h
    }
    fn collect(&mut self) {
        for action in safe_cex_engine::test_support::prepared_actions(&mut self.engine, self.now) {
            match action {
                Action::Http(request) if request.url.contains(TRADES) => self.looked.push(request),
                Action::Http(request)
                    if !self.listed.is_empty() && request.url.contains("get_pending_orders") =>
                {
                    let body = if request.url.contains("/tpsl/") {
                        r#"{"code":0,"data":[]}"#.into()
                    } else {
                        format!(r#"{{"code":0,"data":{{"orderList":[{}]}}}}"#, self.listed)
                    };
                    self.respond(&request, 200, &body);
                }
                Action::WsConnect { socket, url, .. } if url.contains("/private/") => {
                    self.socket = socket;
                    self.engine.handle(self.now, Event::WsOpened { socket });
                    self.collect();
                }
                Action::SetTimer { timer, at_ms } => {
                    self.timers.retain(|(known, _)| *known != timer);
                    self.timers.push((timer, at_ms));
                }
                Action::ClearTimer { timer } => self.timers.retain(|(known, _)| *known != timer),
                _ => {}
            }
        }
    }
    /// Runs every timer due in the next `ms`.
    fn wait(&mut self, ms: f64) {
        let until = self.now + ms;
        loop {
            let due = (self.timers.iter().enumerate())
                .filter(|(_, (_, at))| *at <= until)
                .min_by(|a, b| a.1.1.total_cmp(&b.1.1))
                .map(|(index, _)| index);
            let Some(index) = due else { break };
            let (timer, at) = self.timers.remove(index);
            self.now = self.now.max(at);
            self.engine.handle(self.now, Event::TimerFired { timer });
            self.collect();
        }
        self.now = until;
    }
    fn order(&mut self, id: &str, fields: &str) {
        let text = format!(
            r#"{{"ch":"order","data":{{"symbol":"BTCUSDT","orderId":"{id}","side":"BUY","type":"LIMIT","qty":"10","price":"60000",{fields}}}}}"#
        );
        self.engine.handle(
            self.now,
            Event::WsMessage {
                socket: self.socket,
                text: &text,
            },
        );
        self.collect();
    }
    fn create(&mut self, id: &str, created: u64) {
        self.order(
            id,
            &format!(r#""event":"CREATE","ctime":"{created}","dealAmount":"0""#),
        );
    }
    fn total(&mut self, id: &str, created: u64, total: &str, average: &str) {
        self.order(
            id,
            &format!(
                r#""event":"UPDATE","ctime":"{created}","dealAmount":"{total}","averagePrice":"{average}""#
            ),
        );
    }
    /// The one look-up that is out.
    fn asked(&mut self) -> HttpRequest {
        assert_eq!(self.looked.len(), 1, "one look-up");
        self.looked.remove(0)
    }
    fn respond(&mut self, request: &HttpRequest, status: u16, body: &str) {
        self.engine.handle(
            self.now,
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
    fn answer(&mut self, rows: &[String]) {
        let request = self.asked();
        let body = list(rows);
        self.respond(&request, 200, &body);
    }
    fn fills(&mut self) -> Vec<Known> {
        let Some(frame) = self.engine.take_frame(self.now) else {
            return vec![];
        };
        let fills = safe_cex_engine::wire::fills(frame).unwrap_or_default();
        fills
            .into_iter()
            .map(|fill| {
                // The frame writes the order ID where a fill has none of its own.
                let id = fill.id.filter(|id| *id != fill.order_id);
                (id, fill.order_id, fill.amount, fill.price)
            })
            .collect()
    }
}
fn list(rows: &[String]) -> String {
    format!(
        r#"{{"code":0,"data":{{"total":"{}","tradeList":[{}]}}}}"#,
        rows.len(),
        rows.join(",")
    )
}
fn trade(id: &str, order: &str, at: u64, quantity: &str, price: &str) -> String {
    format!(
        r#"{{"tradeId":"{id}","orderId":"{order}","symbol":"BTCUSDT","side":"BUY","qty":"{quantity}","price":"{price}","ctime":"{at}"}}"#
    )
}
fn known(id: &str, order: &str, amount: f64, price: f64) -> Known {
    (Some(id.into()), order.into(), amount, price)
}
fn unknown(order: &str, amount: f64) -> Known {
    (None, order.into(), amount, 0.0)
}

#[test]
fn a_later_fill_waits_for_its_trade_and_is_announced_once_at_its_price() {
    let mut h = Harness::new();
    h.create("a", 5_000);
    h.total("a", 5_000, "5", "60000.1");
    assert_eq!(h.fills(), [(None, "a".into(), 5.0, 60000.1)], "at once");
    // 0.001 at 59990 moves an average cut off at 0.1 not at all, or by a whole step.
    h.total("a", 5_000, "5.001", "60000");
    h.wait(499.0);
    assert!(h.looked.is_empty() && h.fills().is_empty());
    assert_eq!(h.engine.store().order("a").unwrap().filled, 5.001);
    h.wait(1.0);
    let request = &h.looked[0];
    assert!(
        request.url.ends_with("?limit=100&orderId=a&symbol=BTCUSDT"),
        "{}",
        request.url
    );
    h.answer(&[
        trade("t2", "a", 5_200, "0.001", "59990"),
        trade("t1", "a", 5_100, "5", "60000.1"),
    ]);
    assert_eq!(h.fills(), [known("t2", "a", 0.001, 59990.0)]);
    h.total("a", 5_000, "5.001", "60000");
    h.wait(120_000.0);
    assert!(h.looked.is_empty() && h.fills().is_empty(), "once");
}

#[test]
fn one_look_up_answers_for_every_fill_that_waits() {
    let mut h = Harness::new();
    for (id, created) in [("a", 5_000), ("b", 4_000), ("c", 6_000)] {
        h.create(id, created);
        h.total(id, created, "1", "60000");
        h.total(id, created, "2", "60000");
        h.total(id, created, "3", "60000");
        h.wait(100.0);
    }
    h.fills();
    h.wait(500.0);
    let url = h.looked[0].url.clone();
    assert!(
        url.ends_with("?limit=100&startTime=3000&symbol=BTCUSDT"),
        "from the oldest order: {url}"
    );
    let rows: Vec<_> = ["c", "b", "a"]
        .iter()
        .flat_map(|id| {
            [
                trade(&format!("{id}3"), id, 7_002, "1", "60003"),
                trade(&format!("{id}2"), id, 7_001, "1", "60002"),
                trade(&format!("{id}1"), id, 7_000, "1", "60001"),
            ]
        })
        .chain([trade("x", "elsewhere", 6_999, "1", "1")])
        .collect();
    h.answer(&rows);
    let mut fills = h.fills();
    fills.sort_by(|a, b| a.0.cmp(&b.0));
    let expected: Vec<_> = ["a", "b", "c"]
        .iter()
        .flat_map(|id| {
            [
                known(&format!("{id}2"), id, 1.0, 60002.0),
                known(&format!("{id}3"), id, 1.0, 60003.0),
            ]
        })
        .collect();
    assert_eq!(fills, expected);
}

/// Live 2026-12-31: times are whole seconds, IDs are random, and the list gives one second's trades
/// in another order from one read to the next. An order works through the book, so a buy pays more
/// with each trade.
#[test]
fn neither_the_lists_order_nor_the_ids_say_which_trade_came_first() {
    let rows = [
        trade("1043", "a", 5_000, "1", "60002"),
        trade("99871", "a", 6_000, "1", "59990"),
        trade("20", "a", 5_000, "1", "60001"),
        trade("777", "a", 5_000, "1", "60000"),
    ];
    for turn in 0..rows.len() {
        let mut h = Harness::new();
        h.create("a", 5_000);
        for total in ["1", "2", "3", "4"] {
            h.total("a", 5_000, total, "60000");
        }
        h.fills();
        h.wait(500.0);
        let mut listed = rows.clone();
        listed.rotate_left(turn);
        h.answer(&listed);
        assert_eq!(
            h.fills(),
            [
                known("20", "a", 1.0, 60001.0),
                known("1043", "a", 1.0, 60002.0),
                known("99871", "a", 1.0, 59990.0)
            ]
        );
    }
}

#[test]
fn an_earlier_trade_that_is_listed_late_costs_no_later_one_its_price() {
    let mut h = Harness::new();
    h.create("a", 5_000);
    for total in ["1", "2", "3"] {
        h.total("a", 5_000, total, "60000");
    }
    h.fills();
    h.wait(500.0);
    let (t1, t2, t3) = (
        trade("t1", "a", 5_000, "1", "60000"),
        trade("t2", "a", 6_000, "1", "60001"),
        trade("t3", "a", 7_000, "1", "60002"),
    );
    h.answer(&[t3.clone(), t1.clone()]);
    assert!(h.fills().is_empty());
    h.wait(2_000.0);
    h.answer(&[t3, t2, t1]);
    assert_eq!(
        h.fills(),
        [
            known("t2", "a", 1.0, 60001.0),
            known("t3", "a", 1.0, 60002.0)
        ]
    );
    h.wait(120_000.0);
    assert!(h.looked.is_empty() && h.fills().is_empty(), "once");
}

#[test]
fn only_the_part_whose_trade_never_comes_has_no_price() {
    // It stays away for good, or is listed after it was given up on.
    for late in [false, true] {
        let mut h = Harness::new();
        h.create("a", 5_000);
        for total in ["1", "2", "4"] {
            h.total("a", 5_000, total, "60000");
        }
        h.fills();
        let mut rows = vec![
            trade("t3", "a", 7_000, "2", "60002"),
            trade("t1", "a", 5_000, "1", "60000"),
        ];
        let mut fills = Vec::new();
        while fills.is_empty() && h.now < 60_000.0 {
            h.wait(500.0);
            if h.now == 5_100.0 {
                // A later fill does not wait longer for it, nor is it given up on with it.
                h.total("a", 5_000, "5", "60000");
            }
            if !h.looked.is_empty() {
                h.answer(&rows);
                fills = h.fills();
            }
        }
        assert_eq!(h.now, 30_100.0);
        assert_eq!(fills, [known("t3", "a", 2.0, 60002.0), unknown("a", 1.0)]);
        rows.insert(0, trade("t4", "a", 8_000, "1", "60003"));
        if late {
            rows.push(trade("t2", "a", 6_000, "1", "60001"));
        }
        h.wait(5_000.0);
        h.answer(&rows);
        assert_eq!(h.fills(), [known("t4", "a", 1.0, 60003.0)], "late {late}");
    }
}

#[test]
fn a_fill_that_waits_through_a_reconnect_is_announced_exactly_once() {
    let mut h = Harness::new();
    h.create("a", 5_000);
    h.total("a", 5_000, "1", "60000");
    h.total("a", 5_000, "2", "60000");
    h.fills();
    h.listed = r#"{"symbol":"BTCUSDT","orderId":"a","side":"BUY","orderType":"LIMIT","qty":"10","price":"60000","tradeQty":"2","avgPrice":"60000"}"#.into();
    let old = h.socket;
    h.engine.handle(
        h.now,
        Event::WsClosed {
            socket: old,
            code: 1006,
        },
    );
    h.collect();
    h.wait(400.0);
    assert!(h.fills().is_empty());
    // The look-up goes out whether or not the stream is back.
    h.wait(5_000.0);
    assert_ne!(h.socket, old, "reconnected");
    h.total("a", 5_000, "2", "60000");
    let rows = [
        trade("t2", "a", 6_000, "1", "60001"),
        trade("t1", "a", 5_000, "1", "60000"),
    ];
    h.answer(&rows);
    assert_eq!(h.fills(), [known("t2", "a", 1.0, 60001.0)]);
    h.total("a", 5_000, "2", "60000");
    h.wait(10_000.0);
    assert!(h.looked.is_empty() && h.fills().is_empty(), "once");
}

#[test]
fn look_ups_are_never_closer_than_two_seconds() {
    let mut h = Harness::new();
    h.create("a", 5_000);
    h.total("a", 5_000, "1", "60000");
    let mut asked = Vec::new();
    for step in 0..40 {
        h.total(
            "a",
            5_000,
            &format!("{}", 1.1 + f64::from(step) / 10.0),
            "60000",
        );
        h.wait(250.0);
        if !h.looked.is_empty() {
            asked.push(h.now);
            h.answer(&[trade("t1", "a", 5_100, "1", "60000")]);
        }
    }
    assert!(asked.len() >= 4, "{asked:?}");
    assert!(
        asked.windows(2).all(|pair| pair[1] - pair[0] >= 1_750.0),
        "{asked:?}"
    );
}

#[test]
fn trades_are_announced_once_they_add_up_to_the_last_total_and_no_further() {
    let mut h = Harness::new();
    h.create("a", 5_000);
    h.total("a", 5_000, "1", "60000");
    h.total("a", 5_000, "3", "60000");
    h.total("a", 5_000, "4", "60000");
    h.fills();
    h.wait(500.0);
    let first = [
        trade("t3", "a", 5_300, "1.5", "60002"),
        trade("t2", "a", 5_200, "0.5", "60001"),
        trade("t1", "a", 5_100, "1", "60000"),
    ];
    h.answer(&first);
    assert!(h.fills().is_empty());
    h.wait(2_000.0);
    // Its last trade is there now, and one the stream has not told of yet.
    let mut rows = vec![
        trade("t5", "a", 5_500, "1", "60009"),
        trade("t4", "a", 5_400, "1", "60003"),
    ];
    rows.extend(first);
    h.answer(&rows);
    assert_eq!(
        h.fills(),
        [
            known("t2", "a", 0.5, 60001.0),
            known("t3", "a", 1.5, 60002.0),
            known("t4", "a", 1.0, 60003.0)
        ]
    );
    h.total("a", 5_000, "5", "60000");
    h.wait(2_000.0);
    h.answer(&rows);
    assert_eq!(h.fills(), [known("t5", "a", 1.0, 60009.0)]);
}

#[test]
fn a_fill_whose_trade_never_comes_is_announced_once_without_a_price() {
    let mut h = Harness::new();
    h.create("a", 5_000);
    h.total("a", 5_000, "1", "60000");
    h.total("a", 5_000, "1.5", "60000");
    h.fills();
    let mut waited = Vec::new();
    let mut fills = Vec::new();
    while fills.is_empty() && h.now < 60_000.0 {
        h.wait(500.0);
        if h.now == 5_100.0 {
            h.total("a", 5_000, "2", "60000");
        }
        if !h.looked.is_empty() {
            waited.push(h.now - 100.0);
            h.answer(&[trade("t1", "a", 5_100, "1", "60000")]);
            fills = h.fills();
        }
    }
    assert_eq!(fills, [unknown("a", 0.5)]);
    assert_eq!(
        waited,
        [
            500.0, 2_500.0, 5_500.0, 7_500.0, 11_500.0, 19_500.0, 30_000.0
        ]
    );
    // The later fill still waits, and starts where that one ended.
    h.wait(5_000.0);
    h.answer(&[
        trade("t3", "a", 5_300, "0.5", "60005"),
        trade("t2", "a", 5_200, "0.5", "60004"),
        trade("t1", "a", 5_100, "1", "60000"),
    ]);
    assert_eq!(h.fills(), [known("t3", "a", 0.5, 60005.0)]);
}

#[test]
fn a_limit_pauses_the_look_ups_and_the_fill_goes_on_waiting() {
    let mut h = Harness::new();
    h.create("a", 5_000);
    h.total("a", 5_000, "1", "60000");
    h.total("a", 5_000, "2", "60000");
    h.fills();
    h.wait(500.0);
    let request = h.asked();
    h.respond(&request, 429, r#"{"code":10006,"msg":"too frequent"}"#);
    h.wait(59_000.0);
    assert!(h.looked.is_empty() && h.fills().is_empty());
    h.wait(1_100.0);
    h.answer(&[
        trade("t2", "a", 5_200, "1", "60001"),
        trade("t1", "a", 5_100, "1", "60000"),
    ]);
    assert_eq!(h.fills(), [known("t2", "a", 1.0, 60001.0)]);
}

#[test]
fn an_unreachable_bitunix_ends_the_wait_after_fifteen_minutes() {
    let mut h = Harness::new();
    h.create("a", 5_000);
    h.total("a", 5_000, "1", "60000");
    h.total("a", 5_000, "2", "60000");
    h.fills();
    let mut announced = None;
    for _ in 0..1_000 {
        h.wait(1_000.0);
        if !h.looked.is_empty() {
            let request = h.asked();
            h.respond(&request, 500, "");
            if announced.is_none() && !h.fills().is_empty() {
                announced = Some(h.now);
            }
        }
    }
    let at = announced.expect("announced without a price");
    assert!((900_000.0..=931_000.0).contains(&at), "{at}");
    assert!(h.looked.is_empty());
}

#[test]
fn a_full_page_is_read_on_and_a_row_that_moves_to_the_next_counts_once() {
    let mut h = Harness::new();
    h.create("a", 5_000);
    h.total("a", 5_000, "1", "60000");
    h.total("a", 5_000, "2", "60000");
    h.fills();
    h.wait(500.0);
    let newer: Vec<_> = (0..99)
        .map(|n| trade(&format!("n{n:02}"), "a", 6_000, "0.01", "60001"))
        .chain([trade("t2", "a", 5_200, "0.01", "60002")])
        .collect();
    h.answer(&newer);
    // Pages are a quarter of a second apart, and a new fill does not disturb them.
    h.wait(200.0);
    h.total("a", 5_000, "2", "60000");
    assert!(h.looked.is_empty() && h.fills().is_empty());
    h.wait(50.0);
    assert!(h.looked[0].url.contains("skip=100"), "{}", h.looked[0].url);
    h.answer(&[
        trade("t2", "a", 5_200, "0.01", "60002"),
        trade("t1", "a", 5_100, "1", "60000"),
    ]);
    let fills = h.fills();
    assert_eq!(fills.len(), 100);
    assert_eq!(fills[0], known("t2", "a", 0.01, 60002.0));
}

#[test]
fn a_first_fill_without_an_average_waits_for_its_trade_too() {
    let mut h = Harness::new();
    h.create("a", 5_000);
    h.order("a", r#""event":"UPDATE","ctime":"5000","dealAmount":"1""#);
    assert!(h.fills().is_empty());
    h.wait(500.0);
    h.answer(&[trade("t1", "a", 5_100, "1", "59999")]);
    assert_eq!(h.fills(), [known("t1", "a", 1.0, 59999.0)]);
}
