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
    command: u32,
    now: f64,
    actions: Vec<Action>,
}
impl Run {
    fn new() -> Self {
        let (e, _) = startup();
        Self {
            e,
            command: 0,
            now: 100.,
            actions: Vec::new(),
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
        self.answer(&self.sent("/trade/get_pending_orders"), &orders);
        self.answer(&self.sent("/tpsl/get_pending_orders"), &listed(stops));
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
    fn history(&mut self, id: &str, status: &str) {
        let mut row = stop(id, "110", "1");
        row["status"] = status.into();
        let body = json!({"code":0,"data":{"total":"1","orderList":[row]}}).to_string();
        self.answer(&self.sent("/tpsl/get_history_orders"), &body);
    }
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
    assert!(run.done() && run.writes() == 0, "{:?}", run.asked());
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
        run.keep(held, &[order.clone()], &[]);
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
    assert!(run.done() && run.writes() == 0, "its own is not listed yet");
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
    run.history("50", "CANCELED");
    assert!(run.done() && run.writes() == 0, "{:?}", run.asked());
}

#[test]
fn a_refused_stop_can_be_tried_again_and_a_lost_one_is_not() {
    let mut run = Run::new();
    run.keep("1", &[entry("1")], &[]);
    run.answer(
        &run.sent(PLACE),
        r#"{"code":30013,"data":null,"msg":"Refused"}"#,
    );
    let refused = run.result().unwrap().unwrap_err();
    assert_eq!(refused.outcome, Some(Outcome::Rejected), "{refused:?}");
    run.keep("1", &[entry("1")], &[]);
    let request = run.sent(PLACE);
    run.e.handle(
        run.now,
        Event::HttpFailed {
            request: request.id,
            error: "timeout",
        },
    );
    run.settle();
    let lost = run.result().unwrap().unwrap_err();
    assert_eq!(lost.outcome, Some(Outcome::Unknown), "{lost:?}");
    run.keep("1", &[entry("1")], &[]);
    assert!(run.done() && run.writes() == 0, "{:?}", run.asked());
}
