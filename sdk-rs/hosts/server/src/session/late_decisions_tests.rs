//! TEAL-1287: DELEGATED says "placed" only when Paradex has taken the order.
use super::*;
use crate::out::Receiver;

struct Client {
    late: LateDecisions,
    out: Out,
    sent: Receiver,
    pending: Arc<Mutex<HashMap<u32, Pending>>>,
}

impl Client {
    /// `replies`, sent as commands 1, 2, …, wait for their answers.
    fn placing(venue: &str, replies: Vec<methods::Reply>) -> Self {
        let (out, sent, _) = Out::channel(32);
        let pending = replies.into_iter().zip(1..).map(|(reply, id)| {
            let pending = Pending {
                request_id: format!("intent-{id}").into(),
                method: "placeOrder".into(),
                reply,
                group: None,
                incomplete: None,
                rounded_sizes: Vec::new(),
                sent_sizes: Vec::new(),
                audit: None,
                whole_orders: None,
                legs: Default::default(),
            };
            (id, pending)
        });
        Self {
            late: LateDecisions::new(venue),
            pending: Arc::new(Mutex::new(pending.collect())),
            out,
            sent,
        }
    }

    /// Every frame the client is sent after `notice`, as (type or op, payload).
    fn hears(&mut self, notice: Value) -> Vec<(String, Value)> {
        self.late.receive(&self.out, "acct", notice, &self.pending);
        self.sent()
    }

    fn sent(&mut self) -> Vec<(String, Value)> {
        std::iter::from_fn(|| self.sent.try_recv().ok())
            .map(|frame| {
                let frame: Value = serde_json::from_str(&frame).unwrap();
                match frame["d"]["op"].as_str() {
                    Some(op) => (op.to_owned(), frame["d"]["data"].clone()),
                    None => (frame["t"].as_str().unwrap().to_owned(), frame["d"].clone()),
                }
            })
            .collect()
    }
}

fn intent(protective_legs: usize) -> methods::Reply {
    methods::Reply::Intent {
        client_order_id: None,
        seq: 1,
        protective_legs,
    }
}

fn answer(command: u32, ids: &[&str]) -> Value {
    json!({"type": "done", "command": command, "result": json!(ids).to_string()})
}

fn taken(id: &str) -> Value {
    json!({"type": "event", "level": "info", "code": "order.accepted", "message": "Order accepted",
        "fields": {"orderId": id}})
}

fn refused(id: &str, message: &str) -> Value {
    json!({"type": "event", "level": "error", "code": "order.rejected", "message": message,
        "fields": {"orderId": id, "orderType": "limit"}})
}

fn ops(frames: &[(String, Value)]) -> Vec<&str> {
    frames.iter().map(|(op, _)| op.as_str()).collect()
}

fn outcome(frames: &[(String, Value)]) -> &Value {
    &frames
        .iter()
        .find(|(op, _)| op == "order.outcome" || op == "order.actionOutcome")
        .unwrap_or_else(|| panic!("{frames:?}"))
        .1
}

#[tokio::test(start_paused = true)]
async fn placed_is_told_only_once_paradex_takes_the_order() {
    let mut client = Client::placing("paradex", vec![intent(0)]);
    assert!(client.hears(answer(1, &["a"])).is_empty());
    let frames = client.hears(taken("a"));
    assert_eq!(outcome(&frames)["outcome"], "placed");
    assert_eq!(outcome(&frames)["venueOrderId"], "a");
    assert!(client.pending.lock().unwrap().is_empty());
    assert!(client.late.deadline().is_none());

    // The decision can beat the answer.
    let mut client = Client::placing("paradex", vec![intent(0)]);
    client.hears(taken("a"));
    let frames = client.hears(answer(1, &["a"]));
    assert_eq!(outcome(&frames)["outcome"], "placed");
}

#[tokio::test(start_paused = true)]
async fn a_late_refusal_is_the_receipt_and_is_told_once() {
    for refusal_first in [false, true] {
        let mut client = Client::placing("paradex", vec![intent(0)]);
        let mut notices = [answer(1, &["a"]), refused("a", "Paradex order rejected: X")];
        if refusal_first {
            notices.reverse();
        }
        let frames: Vec<_> = notices
            .into_iter()
            .flat_map(|notice| client.hears(notice))
            .collect();
        assert_eq!(outcome(&frames)["outcome"], "refused", "{frames:?}");
        assert_eq!(
            outcome(&frames)["error"]["message"],
            "Paradex order rejected: X"
        );
        assert_eq!(outcome(&frames)["error"]["outcome"], "rejected");
        assert!(!ops(&frames).contains(&"error"), "{frames:?}");
        assert!(ops(&frames).contains(&"engine-event"), "{frames:?}");
    }
}

#[tokio::test(start_paused = true)]
async fn another_orders_refusal_is_shown_at_once() {
    let mut client = Client::placing("paradex", vec![intent(0)]);
    client.hears(answer(1, &["a"]));
    let frames = client.hears(refused("other", "elsewhere"));
    assert_eq!(ops(&frames), ["engine-event", "error"]);
    assert_eq!(errors(&frames), ["elsewhere"]);
    let frames = client.hears(taken("a"));
    assert_eq!(outcome(&frames)["outcome"], "placed");
    assert!(errors(&frames).is_empty(), "told once: {frames:?}");
}

/// Before its answer, a placement's own refusal and another order's look the same.
#[tokio::test(start_paused = true)]
async fn a_refusal_before_the_answer_is_shown_once_the_answer_is_another_order() {
    let mut client = Client::placing("paradex", vec![intent(0)]);
    let frames = client.hears(refused("other", "elsewhere"));
    assert_eq!(ops(&frames), ["engine-event"]);
    let frames = client.hears(answer(1, &["a"]));
    assert_eq!(errors(&frames), ["elsewhere"], "{frames:?}");
    assert_eq!(client.pending.lock().unwrap().len(), 1, "a still waits");
}

#[tokio::test(start_paused = true)]
async fn a_kept_refusal_is_never_lost() {
    // The placement ended elsewhere, such as on an expired token, or is never answered.
    for is_ended in [true, false] {
        let mut client = Client::placing("paradex", vec![intent(0)]);
        client.hears(refused("other", "elsewhere"));
        if is_ended {
            client.pending.lock().unwrap().clear();
        }
        let due = client
            .late
            .deadline()
            .expect("a kept refusal has its own time");
        tokio::time::advance(due - tokio::time::Instant::now()).await;
        client.late.settle(&client.out, "acct", &client.pending);
        assert_eq!(errors(&client.sent()), ["elsewhere"]);
        assert!(client.late.deadline().is_none());
    }

    // The account dropped the client, whose placement may or may not have been answered.
    for is_answered in [true, false] {
        let mut client = Client::placing("paradex", vec![intent(0)]);
        if is_answered {
            client.hears(answer(1, &["a", "b"]));
        }
        client.hears(refused("a", "no margin"));
        client.late.close(&client.out, "acct");
        assert_eq!(errors(&client.sent()), ["no margin"]);
    }
}

/// Every frame the client is sent after a fill of the order `id`.
fn filled(client: &mut Client, id: &str) -> Vec<(String, Value)> {
    client.late.log.note_fill(id);
    client.late.settle(&client.out, "acct", &client.pending);
    client.sent()
}

#[tokio::test(start_paused = true)]
async fn a_fill_is_a_decision_except_on_a_stop() {
    let mut client = Client::placing("paradex", vec![intent(0)]);
    client.hears(answer(1, &["a"]));
    let frames = filled(&mut client, "a");
    assert_eq!(outcome(&frames)["outcome"], "placed", "{frames:?}");

    let mut client = Client::placing("paradex", vec![intent(1)]);
    client.pending.lock().unwrap().get_mut(&1).unwrap().legs = legs(
        "paradex",
        &json!({"op": "placeOrders", "orders": [{"symbol": "BTC-USD-PERP", "type": "market",
            "side": "buy", "amount": 1, "stopLoss": 90}]}),
    );
    client.hears(answer(1, &["entry", "stop"]));
    client.hears(taken("entry"));
    assert!(filled(&mut client, "stop").is_empty());
    let frames = client.hears(taken("stop"));
    assert_eq!(outcome(&frames)["outcome"], "placed", "{frames:?}");
}

/// Two orders went out and the second was refused at once, so the answer is an error naming `a`.
fn failed_part_way() -> (Client, Value) {
    let place = methods::Reply::Action {
        kind: "place",
        seq: 1,
        unit: false,
        idless_protection: false,
    };
    let error = safe_cex_engine::VenueError::new("second refused")
        .outcome(safe_cex_engine::Outcome::Rejected)
        .partial_ids(&["a".to_owned()]);
    let notice =
        json!({"type": "done", "command": 1, "error": error.legacy_text(), "detail": error});
    (Client::placing("paradex", vec![place]), notice)
}

#[tokio::test(start_paused = true)]
async fn a_batch_that_failed_part_way_waits_for_the_orders_that_got_through() {
    let (mut client, notice) = failed_part_way();
    assert!(client.hears(notice.clone()).is_empty());
    let frames = client.hears(taken("a"));
    assert_eq!(
        outcome(&frames)["outcome"],
        "unknown",
        "a is open: {frames:?}"
    );

    let (mut client, notice) = failed_part_way();
    client.hears(notice.clone());
    let frames = client.hears(refused("a", "no margin"));
    assert_eq!(outcome(&frames)["outcome"], "refused", "{frames:?}");
    assert_eq!(
        outcome(&frames)["error"]["message"],
        "second refused. no margin"
    );
    assert!(errors(&frames).is_empty(), "told once: {frames:?}");

    let (mut client, notice) = failed_part_way();
    client.hears(notice);
    tokio::time::advance(WAIT).await;
    client.late.settle(&client.out, "acct", &client.pending);
    let frames = client.sent();
    assert_eq!(outcome(&frames)["outcome"], "unknown");
    let told = outcome(&frames)["error"]["message"].as_str().unwrap();
    assert!(told.contains("hasn’t confirmed ID a"), "{told}");
}

#[tokio::test(start_paused = true)]
async fn an_order_paradex_never_decides_is_unknown_after_the_wait() {
    let mut client = Client::placing("paradex", vec![intent(0)]);
    client.hears(answer(1, &["a"]));
    let due = client.late.deadline().unwrap();
    assert_eq!(
        due - tokio::time::Instant::now(),
        std::time::Duration::from_secs(5)
    );
    tokio::time::advance(std::time::Duration::from_millis(4_999)).await;
    client.late.settle(&client.out, "acct", &client.pending);
    assert!(client.sent().is_empty());
    tokio::time::advance(std::time::Duration::from_millis(1)).await;
    client.late.settle(&client.out, "acct", &client.pending);
    let frames = client.sent();
    assert_eq!(outcome(&frames)["outcome"], "unknown", "{frames:?}");
    assert_eq!(outcome(&frames)["error"]["outcome"], "unknown");
}

#[tokio::test(start_paused = true)]
async fn a_bracket_with_a_refused_stop_names_the_entry_and_is_not_placed() {
    let mut client = Client::placing("paradex", vec![intent(1)]);
    client.hears(answer(1, &["entry", "stop"]));
    client.hears(taken("entry"));
    let frames = client.hears(refused("stop", "Paradex stop loss rejected: X"));
    assert_eq!(outcome(&frames)["outcome"], "unknown");
    assert_eq!(
        outcome(&frames)["error"]["message"],
        "Paradex stop loss rejected: X. Placed: ID entry."
    );
}

#[tokio::test(start_paused = true)]
async fn batches_and_closes_wait_and_other_commands_do_not() {
    let action = |kind| methods::Reply::Action {
        kind,
        seq: 1,
        unit: false,
        idless_protection: false,
    };
    let mut client = Client::placing(
        "paradex",
        vec![action("place"), action("close"), action("amend")],
    );
    let frames = client.hears(answer(3, &["c"]));
    assert_eq!(outcome(&frames)["outcome"], "applied");
    assert!(client.hears(answer(1, &["a", "b"])).is_empty());
    assert!(client.hears(answer(2, &["d"])).is_empty());
    client.hears(taken("a"));
    let frames = client.hears(taken("b"));
    assert_eq!(outcome(&frames)["outcome"], "applied");
    let frames = client.hears(refused("d", "no"));
    assert_eq!(outcome(&frames)["outcome"], "refused");
}

#[tokio::test(start_paused = true)]
async fn other_venues_answer_at_once() {
    let mut client = Client::placing("bybit", vec![intent(0)]);
    let frames = client.hears(answer(1, &["a"]));
    assert_eq!(outcome(&frames)["outcome"], "placed");
}

/// A market order that filled in part and was then refused.
fn partly_filled(id: &str, message: &str) -> Value {
    let mut notice = refused(id, message);
    notice["fields"]["filled"] = json!(0.5);
    notice
}

/// The error texts the client is shown beside its receipts.
fn errors(frames: &[(String, Value)]) -> Vec<&Value> {
    frames
        .iter()
        .filter(|(op, _)| op == "error")
        .map(|(_, data)| &data[0])
        .collect()
}

#[tokio::test(start_paused = true)]
async fn a_refusal_after_a_partial_fill_is_still_told() {
    for refusal_first in [false, true] {
        let mut client = Client::placing("paradex", vec![intent(0)]);
        let mut notices = [
            answer(1, &["a"]),
            partly_filled("a", "the rest was refused"),
        ];
        if refusal_first {
            notices.reverse();
        }
        let frames: Vec<_> = notices
            .into_iter()
            .flat_map(|notice| client.hears(notice))
            .collect();
        assert_eq!(outcome(&frames)["outcome"], "placed", "{frames:?}");
        assert_eq!(errors(&frames), ["the rest was refused"], "{frames:?}");
    }
}

#[tokio::test(start_paused = true)]
async fn each_order_of_a_batch_keeps_its_own_refusal() {
    let place = methods::Reply::Action {
        kind: "place",
        seq: 1,
        unit: false,
        idless_protection: false,
    };
    let mut client = Client::placing("paradex", vec![place]);
    client.hears(answer(1, &["a", "b"]));
    client.hears(partly_filled("a", "the rest was refused"));
    let frames = client.hears(refused("b", "no margin"));
    let told = outcome(&frames)["error"]["message"].as_str().unwrap();
    assert!(told.contains("no margin"), "{told}");
    assert_eq!(errors(&frames), ["the rest was refused"], "{frames:?}");
}

#[tokio::test(start_paused = true)]
async fn the_audit_stamps_the_answer_and_the_decision_apart() {
    let mut client = Client::placing("paradex", vec![intent(0)]);
    client.pending.lock().unwrap().get_mut(&1).unwrap().audit = Some(Audit {
        who: crate::audit::Who {
            user: "u".into(),
            account: "acct".into(),
            venue: "paradex".into(),
        },
        origin: "test".into(),
        fields: serde_json::Map::new(),
        stages: Default::default(),
        sent: None,
    });
    client.hears(answer(1, &["a"]));
    let stages = client.pending.lock().unwrap()[&1]
        .audit
        .as_ref()
        .unwrap()
        .stages;
    assert!(stages.responded.is_some() && stages.decided.is_none());
    crate::audit::CAPTURED.with(|lines| *lines.borrow_mut() = Some(Vec::new()));
    client.hears(taken("a"));
    let lines = crate::audit::CAPTURED.with(|lines| lines.borrow_mut().take().unwrap());
    let line: Value = serde_json::from_str(&lines[0]).unwrap();
    // The answer is the first stamp here, so it is the origin of the others.
    assert_eq!(line["stages_us"]["responded"], 0, "{line}");
    assert!(line["stages_us"]["decided"].is_u64(), "{line}");
}
