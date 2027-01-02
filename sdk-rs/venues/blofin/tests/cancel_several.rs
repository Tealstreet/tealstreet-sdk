//! TEAL-1306: a cancel of several orders sends every cancel it can, in BloFin's own
//! batches with its pause between two, and answers for each order.
mod support;
use safe_cex_engine::{Action, Command, ErrorKind, Event, Method, Notice, Outcome, VenueError};
use serde_json::{Value, json};
use support::*;

const REFUSED: (&str, &str) = ("103003", "refused");
const ACCEPTED: (&str, &str) = ("0", "");
/// Two plain orders and one trigger order: BloFin's two routes.
const IDS: [&str; 3] = ["12", "13", "81"];

fn limit(id: usize) -> String {
    format!(
        r#"{{"arg":{{"channel":"orders"}},"data":[{{"instId":"BTC-USDT","orderCategory":"normal","orderId":"{id}","orderType":"limit","side":"buy","marginMode":"cross","positionSide":"net","size":"10","price":"60000","state":"live"}}]}}"#
    )
}
fn trigger(id: usize) -> String {
    format!(
        r#"{{"arg":{{"channel":"orders-algo"}},"data":[{{"instId":"BTC-USDT","algoId":"{id}","orderType":"trigger","side":"buy","size":"3","triggerPrice":"61000","orderPrice":"60900","triggerPriceType":"mark","marginMode":"cross","positionSide":"net","state":"live"}}]}}"#
    )
}

fn listed(rows: &[String]) -> Harness {
    let mut h = Harness::new();
    h.open_private();
    h.seed();
    for row in rows {
        h.ws(row);
    }
    h.pending.clear();
    h.requests.clear();
    h.actions.clear();
    h
}

fn resting() -> Harness {
    listed(&[limit(12), limit(13), trigger(81)])
}

fn cancel(h: &mut Harness, ids: &[&str]) {
    h.handle(
        h.now.max(1.0) + 1.0,
        Event::Command(Command::CancelOrders {
            command: 7,
            ids: ids.iter().map(|id| (*id).to_owned()).collect(),
        }),
    );
    h.collect();
}

/// The IDs each cancel request names, each answered by `answer`; BloFin's pauses pass.
fn settle(
    h: &mut Harness,
    answer: impl Fn(&str) -> (&'static str, &'static str),
) -> Vec<Vec<String>> {
    let mut sent = Vec::new();
    for _ in 0..60 {
        while let Some(at) = h
            .pending
            .iter()
            .position(|r| r.method == Method::Post && r.url.contains("/trade/cancel-"))
        {
            let request = h.pending.remove(at);
            let body: Value = serde_json::from_str(request.body.as_deref().unwrap()).unwrap();
            let batch = body.as_array();
            let field = ["orderId", "tpslId", "algoId"]
                .into_iter()
                .find(|field| batch.map_or(&body, |rows| &rows[0])[*field].is_string())
                .unwrap();
            let ids: Vec<String> = batch
                .map_or(std::slice::from_ref(&body), Vec::as_slice)
                .iter()
                .map(|row| row[field].as_str().unwrap().to_owned())
                .collect();
            let rows: Vec<_> = ids
                .iter()
                .map(|id| {
                    let (code, msg) = answer(id);
                    json!({field:id,"code":code,"msg":msg})
                })
                .collect();
            let refused = ids.iter().filter(|id| answer(id).0 != "0").count();
            let code = if refused == 0 {
                "0"
            } else if refused == ids.len() {
                "1"
            } else {
                "2"
            };
            h.respond(request, &json!({"code":code,"data":rows}).to_string());
            sent.push(ids);
        }
        advance(h, 100.0);
    }
    sent
}

fn advance(h: &mut Harness, ms: f64) {
    let until = h.now + ms;
    let mut armed: Vec<(safe_cex_engine::TimerId, f64)> = Vec::new();
    for action in &h.actions {
        match action {
            Action::SetTimer { timer, at_ms } => {
                armed.retain(|(own, _)| own != timer);
                armed.push((*timer, *at_ms));
            }
            Action::ClearTimer { timer } => armed.retain(|(own, _)| own != timer),
            _ => {}
        }
    }
    let due: Vec<_> = armed.into_iter().filter(|(_, at)| *at <= until).collect();
    h.actions.retain(|action| {
        !matches!(action, Action::SetTimer { timer, .. } if due.iter().any(|(own, _)| own == timer))
    });
    for (timer, at) in due {
        h.handle(at.max(h.now), Event::TimerFired { timer });
        h.collect();
    }
    h.collect_at(until);
}

fn end(h: &Harness) -> Result<&str, &VenueError> {
    let mut ends = h.actions.iter().filter_map(|action| match action {
        Action::Notice(Notice::CommandDone { command: 7, result }) => Some(Ok(result.as_str())),
        Action::Notice(Notice::CommandFailed { command: 7, error }) => Some(Err(error)),
        _ => None,
    });
    let own = ends.next().expect("a terminal");
    assert!(ends.next().is_none(), "one terminal");
    own
}

fn statuses(error: &VenueError) -> Vec<String> {
    let rows = serde_json::to_value(error.elements.as_ref().unwrap()).unwrap();
    let rows = rows.as_array().unwrap().iter().enumerate();
    rows.map(|(index, row)| {
        assert_eq!(row["index"], index, "the caller's order");
        row["status"].as_str().unwrap().to_owned()
    })
    .collect()
}

#[test]
fn a_missing_order_in_any_place_blocks_no_other() {
    for at in 0..=3 {
        let mut h = resting();
        let mut ids = IDS.to_vec();
        ids.insert(at, "404");
        cancel(&mut h, &ids);
        assert_eq!(settle(&mut h, |_| ACCEPTED), [vec!["12", "13"], vec!["81"]]);
        let error = end(&h).unwrap_err();
        assert_eq!(error.outcome, None);
        let mut expected = ["applied"; 4];
        expected[at] = "notSent";
        assert_eq!(statuses(error), expected);
    }
}

#[test]
fn a_refused_cancel_in_any_place_stops_no_other() {
    for at in 0..3 {
        let mut h = resting();
        cancel(&mut h, &IDS);
        let sent = settle(&mut h, |id| if id == IDS[at] { REFUSED } else { ACCEPTED });
        assert_eq!(sent.concat(), IDS);
        let error = end(&h).unwrap_err();
        assert_eq!(error.outcome, None);
        let mut expected = ["applied"; 3];
        expected[at] = "notSent";
        assert_eq!(statuses(error), expected);
    }
}

/// A refusal in one batch leaves the batches BloFin never got their turn.
#[test]
fn a_refused_row_leaves_the_next_batch_its_cancels() {
    let rows: Vec<String> = (100..125).map(limit).collect();
    let ids: Vec<String> = (100..125).map(|id| id.to_string()).collect();
    let ids: Vec<&str> = ids.iter().map(String::as_str).collect();
    let mut h = listed(&rows);
    cancel(&mut h, &ids);
    let sent = settle(&mut h, |id| if id == "102" { REFUSED } else { ACCEPTED });
    assert!(sent.len() > 1, "more than one batch: {sent:?}");
    assert_eq!(sent.concat(), ids, "each order's cancel is sent once");
    let mut expected = vec!["applied"; 25];
    expected[2] = "notSent";
    assert_eq!(statuses(end(&h).unwrap_err()), expected);
}

#[test]
fn a_rate_limit_or_a_key_problem_stops_the_rest_unsent() {
    for (status, body, kind) in [
        (
            429,
            r#"{"code":"429","msg":"Too Many Requests"}"#,
            ErrorKind::RateLimited,
        ),
        (
            200,
            r#"{"code":"152401","msg":"Access key does not exist"}"#,
            ErrorKind::AuthInvalid,
        ),
    ] {
        let mut h = resting();
        cancel(&mut h, &IDS);
        let first = h.take("cancel-batch-orders");
        h.respond_status(first, status, body);
        assert!(settle(&mut h, |_| ACCEPTED).is_empty(), "{kind:?}");
        let error = end(&h).unwrap_err();
        assert_eq!(error.kind, Some(kind));
        assert_eq!(statuses(error)[2], "notSent");
        assert!(!statuses(error).contains(&"applied".to_owned()));
    }
}

/// A row the answer leaves out is unknown: its cancel is never sent again, and BloFin's later
/// cancels stay unsent (stop-after-UNKNOWN).
#[test]
fn a_row_the_answer_leaves_out_is_unknown_and_not_resent() {
    let mut h = resting();
    cancel(&mut h, &IDS);
    let first = h.take("cancel-batch-orders");
    h.respond(
        first,
        r#"{"code":"0","data":[{"orderId":"12","code":"0"}]}"#,
    );
    let sent = settle(&mut h, |_| ACCEPTED);
    assert!(sent.is_empty(), "{sent:?}");
    let error = end(&h).unwrap_err();
    assert_eq!(error.outcome, Some(Outcome::Unknown));
    assert_eq!(statuses(error), ["applied", "unknown", "notSent"]);
}

/// A list read that dropped a resting order is no proof that it ended.
#[test]
fn an_order_an_out_of_date_list_dropped_still_gets_its_cancel() {
    let mut h = resting();
    let kept = h.e.store().orders()[..1].to_vec();
    h.e.store_mut().set_orders(kept);
    cancel(&mut h, &IDS);
    let mut sent = settle(&mut h, |_| ACCEPTED).concat();
    sent.sort();
    assert_eq!(sent, IDS);
    assert!(end(&h).is_ok());
}

/// BloFin's three routes named in the reverse of the order it sends them.
const MIXED: [&str; 3] = ["81", "91__stop_loss", "12"];

fn mixed() -> Harness {
    let stop = r#"{"arg":{"channel":"orders-algo"},"data":[{"instId":"BTC-USDT","tpslId":"91","side":"sell","size":"-1","marginMode":"cross","positionSide":"net","slTriggerPrice":"55000","slOrderPrice":"-1","state":"live"}]}"#;
    listed(&[trigger(81), stop.to_owned(), limit(12)])
}

#[test]
fn each_kind_keeps_its_own_result_whatever_order_they_go_in() {
    for (refused, expected) in [
        ("12", ["applied", "applied", "notSent"]),
        ("91", ["applied", "notSent", "applied"]),
        ("81", ["notSent", "applied", "applied"]),
    ] {
        let mut h = mixed();
        cancel(&mut h, &MIXED);
        let sent = settle(&mut h, |id| if id == refused { REFUSED } else { ACCEPTED });
        assert_eq!(sent.concat(), ["12", "91", "81"]);
        assert_eq!(statuses(end(&h).unwrap_err()), expected, "{refused}");
    }
}

/// An order already gone is an answer: it stops nothing and is told as unproven.
#[test]
fn an_order_already_gone_stops_no_other_kind() {
    let mut h = mixed();
    cancel(&mut h, &MIXED);
    let sent = settle(&mut h, |id| match id {
        "12" => (
            "1000",
            "Order has been filled, triggered, canceled or does not exist",
        ),
        "81" => REFUSED,
        _ => ACCEPTED,
    });
    assert_eq!(sent.concat(), ["12", "91", "81"]);
    let rows = statuses(end(&h).unwrap_err());
    assert_eq!(rows, ["notSent", "applied", "unknown"]);
}

#[test]
fn a_rate_limit_or_a_key_problem_on_one_kind_stops_the_next() {
    for (status, body) in [
        (429, r#"{"code":"429","msg":"Too Many Requests"}"#),
        (
            200,
            r#"{"code":"152401","msg":"Access key does not exist"}"#,
        ),
    ] {
        let mut h = mixed();
        cancel(&mut h, &MIXED);
        let first = h.take("cancel-batch-orders");
        h.respond(
            first,
            r#"{"code":"0","data":[{"orderId":"12","code":"0"}]}"#,
        );
        advance(&mut h, 350.0);
        let stop = h.take("cancel-tpsl");
        h.respond_status(stop, status, body);
        assert!(settle(&mut h, |_| ACCEPTED).is_empty());
        let rows = statuses(end(&h).unwrap_err());
        assert_eq!((&*rows[0], &*rows[2]), ("notSent", "applied"));
        assert_ne!(rows[1], "applied");
    }
}

/// BloFin's own pause between two kinds: 350 ms after a plain batch, 1000 ms after a TP/SL one.
#[test]
fn a_pause_separates_two_kinds_of_cancel() {
    let mut h = mixed();
    cancel(&mut h, &MIXED);
    let waits = [
        (
            "cancel-batch-orders",
            r#"{"code":"0","data":[{"orderId":"12","code":"0"}]}"#,
            350.0,
        ),
        (
            "cancel-tpsl",
            r#"{"code":"0","data":[{"tpslId":"91","code":"0"}]}"#,
            1000.0,
        ),
    ];
    for (path, body, wait) in waits {
        let request = h.take(path);
        h.respond(request, body);
        advance(&mut h, wait - 1.0);
        let cancels = |h: &Harness| {
            (h.pending.iter())
                .filter(|r| r.url.contains("/trade/cancel-"))
                .count()
        };
        assert_eq!(cancels(&h), 0, "{path}");
        advance(&mut h, 1.0);
        assert_eq!(cancels(&h), 1, "{path}");
    }
}

/// BloFin refused to take one leg off its order and lists no other leg on it, so the order's
/// cancel went out. Whatever comes back for that one, or nothing, the leg may be gone and is never
/// told as not sent. The same beside another order, since the pair goes as a part of its own (TEAL-1547).
#[test]
fn a_fallback_cancel_without_a_clear_answer_leaves_its_leg_unknown() {
    let pair = json!({"arg": {"channel": "orders-algo"}, "data": [{
        "instId": "BTC-USDT", "tpslId": "91", "side": "sell", "size": "4",
        "marginMode": "cross", "positionSide": "net", "tpTriggerPrice": "65000",
        "slTriggerPrice": "55000", "slTriggerPriceType": "mark", "state": "live"
    }]});
    for (status, body) in [
        (Some(502), "bad gateway"),
        (Some(200), "<html></html>"),
        (Some(200), r#"{"code":"0","data":[]}"#),
        (None, ""),
    ] {
        for (ids, removals) in [
            (&["91__take_profit"][..], 1),
            (&["91__take_profit", "12"], 1),
        ] {
            let mut h = Harness::new();
            h.open_private();
            h.seed();
            h.ws(&pair.to_string());
            h.ws(&json!({"arg": {"channel": "orders"}, "data": [{
                "instId": "BTC-USDT", "orderCategory": "normal", "orderId": "12",
                "orderType": "limit", "side": "buy", "marginMode": "cross",
                "positionSide": "net", "size": "10", "price": "60000", "state": "live"
            }]})
            .to_string());
            h.pending.clear();
            cancel(&mut h, ids);
            let (mut removed, mut fallback) = (0, 0);
            for _ in 0..40 {
                h.collect();
                let Some(at) = h.pending.iter().position(|r| {
                    r.method == Method::Post
                        || r.url.contains("/order-detail")
                        || r.url.contains("tpslId=91")
                }) else {
                    advance(&mut h, 1000.);
                    continue;
                };
                let request = h.pending.remove(at);
                let (status, body) = if request.url.contains("amend-tpsl") {
                    removed += 1;
                    let refused = r#"{"code":"102014","msg":"amend refused","data":null}"#;
                    (Some(200), refused)
                } else if request.url.contains("cancel-tpsl") {
                    fallback += 1;
                    (status, body)
                } else if request.url.contains("orders-tpsl-pending") {
                    let left = r#"{"code":"0","data":[{"tpslId":"91","tpTriggerPrice":"65000","slTriggerPrice":""}]}"#;
                    (Some(200), left)
                } else if request.url.contains("/order-detail") {
                    let ended = r#"{"code":"0","data":{"instId":"BTC-USDT","orderId":"12","orderType":"limit","side":"buy","size":"10","filledSize":"0","price":"60000","state":"canceled"}}"#;
                    (Some(200), ended)
                } else {
                    assert!(request.url.contains("cancel-batch"), "{}", request.url);
                    let done = r#"{"code":"0","data":[{"orderId":"12","code":"0","msg":""}]}"#;
                    (Some(200), done)
                };
                let request = request.id;
                let event = match status {
                    Some(status) => Event::HttpResponse {
                        request,
                        response: safe_cex_engine::Response {
                            status,
                            headers: "",
                            body,
                        },
                    },
                    None => Event::HttpFailed {
                        request,
                        error: "socket closed",
                    },
                };
                h.handle(h.now, event);
            }
            assert_eq!(
                (removed, fallback),
                (removals, 1),
                "{status:?} {body}: sent once"
            );
            let [error] = h.failures.as_slice() else {
                panic!("one failure: {:?}", h.failures)
            };
            assert_eq!(error.outcome, Some(Outcome::Unknown), "{status:?} {body}");
            assert_eq!(statuses(error)[0], "unknown", "{status:?} {body}");
        }
    }
}
