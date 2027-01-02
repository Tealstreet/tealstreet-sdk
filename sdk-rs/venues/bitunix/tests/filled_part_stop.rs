//! TEAL-1292: while a partly filled entry rests, its filled part gets a stop of its own.
mod support;
use safe_cex_engine::test_support::prepared_actions;
use safe_cex_engine::{Action, Command, Event, HttpRequest, Method, Notice, Outcome, VenueError};
use serde_json::{Value, json};
use support::*;

const PLACE: &str = "/tpsl/place_order";
const CANCEL: &str = "/tpsl/cancel_order";

fn entry(filled: &str) -> Value {
    json!({"symbol":"BTCUSDT","orderId":"one","side":"SELL","orderType":"LIMIT","qty":"3",
        "tradeQty":filled,"price":"100","clientId":"web","effect":"GTC","reduceOnly":false,
        "slPrice":"110","slStopType":"MARK_PRICE"})
}
fn stop(id: &str, price: &str, size: &str) -> Value {
    json!({"symbol":"BTCUSDT","id":id,"positionId":"position-1","side":"BUY","tpPrice":null,
        "slPrice":price,"tpQty":null,"slQty":size,"slStopType":"MARK_PRICE","slOrderType":"MARKET"})
}

struct Run {
    e: TestEngine,
    socket: safe_cex_engine::SocketId,
    command: u32,
    now: f64,
    actions: Vec<Action>,
    /// What the last command asked its two order lists for.
    limits: Vec<String>,
}
impl Run {
    fn new() -> Self {
        let (e, socket) = startup();
        Self {
            e,
            socket,
            command: 0,
            now: 100.,
            actions: Vec::new(),
            limits: Vec::new(),
        }
    }
    fn settle(&mut self) {
        self.actions = prepared_actions(&mut self.e, self.now);
    }
    fn answer(&mut self, request: &HttpRequest, body: &str) {
        self.e.handle(
            self.now,
            Event::HttpResponse {
                request: request.id,
                response: safe_cex_engine::Response {
                    status: 200,
                    headers: "",
                    body,
                },
            },
        );
        self.settle();
    }
    /// Fires the pause that is running.
    fn wake(&mut self) {
        let due = self.actions.iter().find_map(|action| match action {
            Action::SetTimer { timer, at_ms } => Some((*timer, *at_ms)),
            _ => None,
        });
        let (timer, at) = due.expect("a pause");
        self.now = at;
        self.e.handle(at, Event::TimerFired { timer });
        self.settle();
    }
    fn sent(&self, path: &str) -> HttpRequest {
        let found = self.actions.iter().find_map(|action| match action {
            Action::Http(request) if request.url.contains(path) => Some(request.clone()),
            _ => None,
        });
        found.unwrap_or_else(|| panic!("{path}: {:?}", self.actions))
    }
    fn writes(&self) -> usize {
        let is_write =
            |action: &&Action| matches!(action, Action::Http(r) if r.method != Method::Get);
        self.actions.iter().filter(is_write).count()
    }
    fn asked(&self) -> Vec<&str> {
        let asked = self.actions.iter().filter_map(|action| match action {
            Action::Http(request) => Some(request.url.as_str()),
            _ => None,
        });
        asked.collect()
    }
    fn body(&self, path: &str) -> Value {
        serde_json::from_str(self.sent(path).body.as_deref().unwrap()).unwrap()
    }
    fn result(&self) -> Option<Result<(), VenueError>> {
        self.actions.iter().find_map(|action| match action {
            Action::Notice(Notice::CommandDone { command, .. }) if *command == self.command => {
                Some(Ok(()))
            }
            Action::Notice(Notice::CommandFailed { command, error })
                if *command == self.command =>
            {
                Some(Err(error.clone()))
            }
            _ => None,
        })
    }
    fn done(&self) -> bool {
        matches!(self.result(), Some(Ok(())))
    }
    /// The command, with its three lists answered.
    fn keep(&mut self, held: &str, orders: &[Value], stops: &[Value]) {
        self.keep_orders(held, orders);
        let request = self.sent("/tpsl/get_pending_orders");
        self.limits.extend(limit(&request));
        self.answer(&request, &listed(stops));
    }
    /// Up to its list of orders.
    fn keep_orders(&mut self, held: &str, orders: &[Value]) {
        self.command += 1;
        self.now += 100.;
        self.e.handle(
            self.now,
            Event::Command(Command::CoverFilledPart {
                command: self.command,
                id: "one".into(),
            }),
        );
        self.settle();
        let positions = POSITIONS.replace("\"qty\":\"0.01\"", &format!("\"qty\":\"{held}\""));
        self.answer(&self.sent("/position/get_pending_positions"), &positions);
        let orders = json!({"code":0,"data":{"orderList":orders}}).to_string();
        let request = self.sent("/trade/get_pending_orders");
        self.limits = limit(&request).into_iter().collect();
        self.answer(&request, &orders);
    }
    /// The separate stop is accepted as `id` and then listed.
    fn placed(&mut self, id: &str, size: &str) {
        let body = self.body(PLACE);
        assert_eq!(body["slQty"], size);
        let ack = json!({"code":0,"data":{"orderId":id,"clientId":null},"msg":"Success"});
        self.answer(&self.sent(PLACE), &ack.to_string());
        let shown = listed(&[stop(id, "110", size)]);
        self.answer(&self.sent("/tpsl/get_pending_orders?limit="), &shown);
        assert!(self.done(), "{:?}", self.result());
    }
    /// How our stops ended, as Bitunix's history says it.
    fn history(&mut self, rows: &[Value]) {
        let body = json!({"code":0,"data":{"total":rows.len().to_string(),"orderList":rows}});
        let request = self.sent("/tpsl/get_history_orders");
        self.answer(&request, &body.to_string());
    }
    /// The answer to the stop just sent is lost.
    fn lose(&mut self) {
        let request = self.sent(PLACE);
        self.e.handle(
            self.now,
            Event::HttpFailed {
                request: request.id,
                error: "timeout",
            },
        );
        self.settle();
        let lost = self.result().unwrap().unwrap_err();
        assert_eq!(lost.outcome, Some(Outcome::Unknown), "{lost:?}");
    }
    fn nothing_sent(&self) {
        assert!(self.done(), "{:?} {:?}", self.result(), self.asked());
        assert_eq!(self.writes(), 0);
    }
    fn said(&self) -> String {
        let said = self.actions.iter().filter_map(|action| match action {
            Action::Notice(Notice::Event(event)) if event.code == "order.partially_filled" => {
                Some(event.message.as_str())
            }
            _ => None,
        });
        said.collect::<Vec<_>>().join(" ")
    }
}
fn ended(id: &str, size: &str, status: &str) -> Value {
    let mut row = stop(id, "110", size);
    row["status"] = status.into();
    row
}
fn limit(request: &HttpRequest) -> Option<String> {
    let query = request.url.split_once('?')?.1;
    query
        .split('&')
        .find(|part| part.starts_with("limit="))
        .map(str::to_owned)
}
fn listed(stops: &[Value]) -> String {
    json!({"code":0,"data":stops,"msg":"Success"}).to_string()
}

#[test]
fn the_filled_part_gets_one_stop_and_new_fills_only_theirs() {
    let mut run = Run::new();
    run.keep("1", &[entry("1")], &[]);
    let body = run.body(PLACE);
    assert_eq!(body["positionId"], "position-1");
    assert_eq!(body["slPrice"], "110");
    assert_eq!(body["slStopType"], "MARK_PRICE");
    assert_eq!(body["slOrderType"], "MARKET");
    assert!(body.get("clientId").is_none() && body.get("tpPrice").is_none());
    run.placed("50", "1");

    run.keep("1", &[entry("1")], &[stop("50", "110", "1")]);
    run.history(&[]);
    run.nothing_sent();
    // Its mark is on the listed row, so everyone who asks what is due sees it as ours.
    let mark = run.e.store().order("50").unwrap().client_order_id.clone();
    assert!(mark.is_some_and(|mark| mark.starts_with("f9")));
    run.keep("2.5", &[entry("2.5")], &[stop("50", "110", "1")]);
    run.placed("51", "1.5");
}

#[test]
fn a_nearer_or_whole_stop_of_the_traders_is_enough_and_a_farther_one_is_not() {
    let whole = json!({"symbol":"BTCUSDT","id":"9","positionId":"position-1","side":"BUY",
        "tpPrice":null,"slPrice":"120","tpQty":"1","slQty":"1","slStopType":"MARK_PRICE"});
    for (own, places) in [
        (stop("9", "105", "1"), false),
        (stop("9", "110", "1"), false),
        (whole, false),
        (stop("9", "120", "1"), true),
    ] {
        let mut run = Run::new();
        run.keep("1", &[entry("1")], std::slice::from_ref(&own));
        assert_eq!(run.writes() == 1, places, "{own}");
        assert_eq!(run.done(), !places, "{own}");
    }
}

#[test]
fn nothing_is_placed_without_a_fill_a_stop_or_a_position() {
    let mut bare = entry("1");
    bare["slPrice"] = Value::Null;
    for (held, order) in [("1", entry("0")), ("1", bare), ("0", entry("1"))] {
        let mut run = Run::new();
        run.keep(held, std::slice::from_ref(&order), &[]);
        assert!(run.done() && run.writes() == 0, "{order}");
    }
}

/// Bitunix sizes the entry's own stop to what had filled, after a whole fill and a cancel alike.
#[test]
fn ours_goes_once_the_ended_entrys_own_stop_is_listed() {
    let mut run = Run::new();
    run.keep("1", &[entry("1")], &[]);
    run.placed("50", "1");
    run.keep("1", &[], &[stop("50", "110", "1")]);
    run.history(&[]);
    run.nothing_sent();
    run.keep("1", &[], &[stop("50", "110", "1"), stop("60", "110", "1")]);
    assert_eq!(run.body(CANCEL)["orderId"], "50");
    assert_eq!(run.writes(), 1);
}

#[test]
fn one_the_trader_cancelled_is_never_put_back() {
    let mut run = Run::new();
    run.keep("1", &[entry("1")], &[]);
    run.placed("50", "1");
    run.keep("1", &[entry("1")], &[]);
    run.history(&[ended("50", "1", "CANCELED")]);
    run.nothing_sent();
    run.keep("2", &[entry("2")], &[]);
    run.placed("51", "1");
}

#[test]
fn a_refused_stop_can_be_tried_again() {
    let mut run = Run::new();
    run.keep("1", &[entry("1")], &[]);
    let refusal = r#"{"code":30013,"data":null,"msg":"Refused"}"#;
    run.answer(&run.sent(PLACE), refusal);
    let refused = run.result().unwrap().unwrap_err();
    assert_eq!(refused.outcome, Some(Outcome::Rejected), "{refused:?}");
    run.keep("1", &[entry("1")], &[]);
    run.placed("50", "1");
}

#[test]
fn a_lost_stop_is_sent_again_only_once_it_can_no_longer_land() {
    let mut run = Run::new();
    run.keep("1", &[entry("1")], &[]);
    run.lose();
    for _ in 0..2 {
        run.keep("1", &[entry("1")], &[]);
        run.history(&[]);
        let error = run.result().unwrap().unwrap_err();
        assert!(error.message.contains("may still be open"), "{error:?}");
        assert_eq!(error.outcome, Some(Outcome::NotSent));
        assert_eq!(run.writes(), 0);
    }
    run.now += 60_000.;
    run.keep("1", &[entry("1")], &[]);
    run.history(&[]);
    run.placed("51", "1");
}

/// Bitunix gives it no name of ours, but it covers the part all the same.
#[test]
fn a_lost_stop_that_landed_is_not_sent_again() {
    let mut run = Run::new();
    run.keep("1", &[entry("1")], &[]);
    run.lose();
    for asks in [true, true, false] {
        run.now += 61_000.;
        run.keep("1", &[entry("1")], &[stop("50", "110", "1")]);
        if asks {
            run.history(&[]);
        }
        run.nothing_sent();
    }
}

#[test]
fn a_full_list_or_history_proves_nothing_missing() {
    let others: Vec<_> = (100..200)
        .map(|id| {
            let mut other = ended(&id.to_string(), "1", "CANCELED");
            other["slPrice"] = "150".into();
            other["ctime"] = "9000000000000".into();
            other
        })
        .collect();
    for full_list in [true, false] {
        let mut run = Run::new();
        run.keep("1", &[entry("1")], &[]);
        run.lose();
        for _ in 0..2 {
            run.now += 61_000.;
            let (list, past) = match full_list {
                true => (&others[..], &[][..]),
                false => (&[][..], &others[..]),
            };
            run.keep("1", &[entry("1")], list);
            run.history(past);
            assert!(matches!(run.result(), Some(Err(_))), "{full_list}");
            assert_eq!(run.writes(), 0, "{full_list}");
        }
    }
    // An entry a full list leaves out has not ended: its stop stays.
    let mut run = Run::new();
    run.keep("1", &[entry("1")], &[]);
    run.placed("50", "1");
    let orders: Vec<_> = (100..200)
        .map(|id| {
            let mut other = entry("0");
            other["orderId"] = id.to_string().into();
            other
        })
        .collect();
    run.keep_orders("1", &orders);
    let error = run.result().unwrap().unwrap_err();
    assert!(error.message.contains("did not say"), "{error:?}");
    assert_eq!(run.writes(), 0);
}

#[test]
fn ours_go_once_the_position_is_closed() {
    let mut run = Run::new();
    run.keep("1", &[entry("1")], &[]);
    run.placed("50", "1");
    run.keep("0", &[entry("1")], &[stop("50", "110", "1")]);
    run.history(&[]);
    assert_eq!(run.body(CANCEL)["orderId"], "50");
    let ack = json!({"code":0,"data":{"orderId":"50"},"msg":"Success"});
    run.answer(&run.sent(CANCEL), &ack.to_string());
    run.history(&[ended("50", "1", "CANCELED")]);
    assert!(run.done(), "{:?} {:?}", run.result(), run.asked());
    assert!(!run.said().is_empty());
}

#[test]
fn the_lists_are_asked_for_whole() {
    let mut run = Run::new();
    run.keep("1", &[entry("1")], &[]);
    assert_eq!(run.limits, ["limit=100", "limit=100"]);
}

/// Bitunix's message about a fill doesn't say at what price the entry's stop is (TEAL-1559). The stop of the
/// filled part doesn't wait for that; after a message about anything else it does.
#[test]
fn a_fill_just_told_of_gets_its_stop_at_once() {
    for (filled, places) in [("2", true), ("1", false)] {
        let mut run = Run::new();
        let message = json!({"ch":"order","data":{"event":"UPDATE","symbol":"BTCUSDT","orderId":"one",
            "side":"Sell","type":"Limit","qty":"3","price":"100","orderStatus":"PART_FILLED","dealAmount":filled,
            "averagePrice":"100","clientId":"web","tpStopType":"Last","tpOrderType":"Market","slStopType":"Mark"}});
        let event = Event::WsMessage {
            socket: run.socket,
            text: &message.to_string(),
        };
        run.e.handle(run.now, event);
        run.settle();
        run.keep(filled, &[entry(filled)], &[]);
        assert_eq!(run.writes() == 1, places, "{filled}: {:?}", run.asked());
        if places {
            assert_eq!(run.body(PLACE)["slPrice"], "110");
        }
    }
}

/// A short's separate stop at 110 that fired against the rest of its own order, looked at `age` after the last
/// price, up to the read after the history.
fn fired(stored: f64, age: f64) -> Run {
    let mut run = Run::new();
    run.keep("1", &[entry("1")], &[]);
    run.placed("50", "1");
    let store = run.e.store_mut();
    store.update_ticker("BTCUSDT", |t| (t.mark, t.last) = (stored, stored));
    store.observe_ticker_fields("BTCUSDT", (1 << 2) | (1 << 3));
    run.now += age;
    run.keep("1", &[entry("2")], &[]);
    run.history(&[ended("50", "1", "FILLED")]);
    run
}
const PRICE: &str = "/market/tickers?symbols=BTCUSDT";
fn price(mark: &str) -> String {
    json!({"code":0,"data":[{"symbol":"BTCUSDT","markPrice":mark,"lastPrice":"100","open":"100","last":"0",
        "quoteVol":"1","baseVol":"1","high":"1","low":"1"}],"msg":"Success"})
    .to_string()
}

#[test]
fn a_fired_stop_is_placed_again_by_a_price_just_read_never_by_an_old_one() {
    for (stored, now, placed) in [(111., "109", true), (109., "111", false)] {
        let mut run = fired(stored, 10_000.);
        assert_eq!(run.writes(), 0);
        run.answer(&run.sent(PRICE), &price(now));
        if placed {
            run.placed("51", "1");
        } else {
            run.nothing_sent();
            let said = run.said();
            assert!(said.contains("still open without a stop"), "{said}");
        }
    }
    let mut run = fired(109., 1_000.);
    run.placed("51", "1");
}

#[test]
fn without_a_price_a_fired_stop_is_not_placed_again_and_that_is_told() {
    let mut run = fired(109., 10_000.);
    for body in [r#"{"code":2,"msg":"busy"}"#, &price("0")] {
        run.answer(&run.sent(PRICE), body);
        assert!(run.result().is_none(), "{:?}", run.result());
        run.wake();
    }
    run.answer(&run.sent(PRICE), &price("0"));
    run.nothing_sent();
    let said = run.said();
    assert!(said.contains("still open without a stop"), "{said}");

    // A call that fails outright ends this look with an error, and the host asks again.
    let mut run = fired(109., 10_000.);
    let (request, error) = (run.sent(PRICE).id, "timeout");
    run.e.handle(run.now, Event::HttpFailed { request, error });
    run.settle();
    let failed = run.result().unwrap().unwrap_err();
    assert_eq!(failed.outcome, Some(Outcome::NotSent), "{failed:?}");
    assert_eq!(run.writes(), 0);
}
