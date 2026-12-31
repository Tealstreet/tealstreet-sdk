//! TEAL-1287: Paradex answers a placement first and takes or refuses the order afterwards.
use super::*;

/// `take <id>` accepts an order; `part <id>` fills a tenth of it, which Paradex reports with no
/// acceptance; `refuse <id> <reason>` closes it unfilled, as Paradex's stream does.
pub(super) fn message(cx: &mut Cx<'_, ()>, text: &str) -> bool {
    if let Some(id) = text.strip_prefix("take ") {
        cx.order_accepted(id);
        return true;
    }
    if let Some(id) = text.strip_prefix("part ") {
        let mut order = cx
            .store
            .orders()
            .iter()
            .find(|o| o.id == id)
            .unwrap()
            .clone();
        let amount = order.amount / 10.0;
        cx.fill(Fill {
            id: None,
            order_id: order.id.clone(),
            symbol: order.symbol.clone(),
            side: order.side,
            price: order.price,
            amount,
        });
        order.filled = amount;
        order.remaining = order.amount - amount;
        cx.store.upsert_order(order);
        return true;
    }
    let Some((id, reason)) = text
        .strip_prefix("refuse ")
        .and_then(|rest| rest.split_once(' '))
    else {
        return false;
    };
    let mut order = cx.store.orders()[0].clone();
    order.id = id.into();
    order.status = OrderStatus::Canceled;
    let message = format!("Paradex order rejected: {reason}");
    let error = if reason == "POST_ONLY_WOULD_CROSS" {
        VenueError::post_only_refused(message, reason)
    } else {
        VenueError::new(message)
    };
    cx.exchange_cancelled_row(Some(&order), &error);
    cx.store.upsert_order(order);
    true
}

struct Page {
    engine: WasmEngine,
    commands: Rc<RefCell<Vec<Command>>>,
}

impl Page {
    fn start(op: &str, data: &str) -> Self {
        let (mut engine, commands, _) = engine_on("paradex");
        engine.algo_start("acct", 0.0, WALL).unwrap();
        engine.algo_op(op, data, 0.0, WALL).unwrap();
        assert_eq!(placements(&commands).len(), 1, "the first order at once");
        Self { engine, commands }
    }

    fn twap() -> Self {
        let options = serde_json::json!({
            "accountName": "acct", "activeMarket": { "symbol": "BTCUSDT" }, "size": 1, "duration": 1,
            "ordersCount": 2, "side": "buy", "chaserDelay": 1000, "reduceOnly": false,
            "randomnessPercentage": 0, "useLimitOrders": false, "useChaserOrders": false,
        });
        Self::start("twap:start", &options.to_string())
    }

    /// One stream message, then the algos run at `at`.
    fn hear(&mut self, text: &str, at: f64) {
        self.engine.ws_message(1.0, text, at).unwrap();
        self.advance(at);
    }

    fn advance(&mut self, at: f64) {
        self.engine.algo_advance(at, WALL + at);
    }

    fn placed(&self) -> usize {
        placements(&self.commands).len()
    }
}

fn row<'a>(emits: &'a [Value], section: &str) -> &'a Value {
    &emits
        .iter()
        .rev()
        .find(|emit| emit["op"] == "frame")
        .unwrap()["data"][section][0]
}

fn told(emits: &[Value], text: &str) -> bool {
    emits
        .iter()
        .any(|emit| emit["op"] != "log" && emit["data"].to_string().contains(text))
}

#[test]
fn a_slice_refused_after_its_answer_is_not_counted_as_traded() {
    let mut page = Page::twap();
    page.hear("refuse o1 NOT_ENOUGH_MARGIN", 200.0);
    let emits = emits(&mut page.engine);
    let twap = row(&emits, "activeTWAPs");
    assert_eq!(twap["ordersExecuted"], 0.0, "{twap}");
    assert!(told(&emits, "NOT_ENOUGH_MARGIN"), "{emits:?}");

    page.advance(31_000.0);
    assert_eq!(page.placed(), 2, "the schedule goes on");
    page.hear("take o2", 31_200.0);
    let emits = self::emits(&mut page.engine);
    assert!(told(&emits, "ended with 1 of 2 slices placed"), "{emits:?}");
}

#[test]
fn a_slice_first_seen_partly_filled_is_placed_and_the_schedule_goes_on() {
    let mut page = Page::twap();
    page.engine.ws_message(1.0, "part o1", 200.0).unwrap();
    // Fills reach the algos with the frame that carries them.
    page.engine
        .take_frame_with(200.0, false, <[u8]>::to_vec)
        .unwrap();
    page.advance(200.0);
    page.advance(6_000.0);
    let emits = emits(&mut page.engine);
    assert_eq!(row(&emits, "activeTWAPs")["ordersExecuted"], 1.0);
    page.advance(31_000.0);
    assert_eq!(page.placed(), 2, "the TWAP was not stopped as unknown");
}

#[test]
fn a_slice_that_is_never_decided_is_unknown_and_never_sent_again() {
    let mut page = Page::twap();
    page.advance(4_900.0);
    let emits = emits(&mut page.engine);
    assert_eq!(row(&emits, "activeTWAPs")["ordersExecuted"], 0.0);
    page.advance(5_100.0);
    let emits = self::emits(&mut page.engine);
    let outcome = emits
        .iter()
        .find(|emit| emit["op"] == "twap:outcome")
        .unwrap_or_else(|| panic!("{emits:?}"));
    assert_eq!(outcome["data"]["error"]["outcome"], "unknown", "{outcome}");
    assert!(outcome.to_string().contains("o1"), "{outcome}");
    assert!(
        !emits
            .iter()
            .any(|emit| emit.to_string().contains(r#""ordersExecuted":1"#)),
        "never told as traded: {emits:?}"
    );
    page.advance(60_000.0);
    assert_eq!(page.placed(), 1);
}

#[test]
fn a_chase_refused_after_its_answer_stops_with_the_venues_reason() {
    let mut page = Page::start("chaser:start", BUY_ONE);
    page.hear("refuse o1 NOT_ENOUGH_MARGIN", 200.0);
    page.advance(2_000.0);
    let emits = emits(&mut page.engine);
    let complete = emits
        .iter()
        .find(|emit| emit["op"] == "chaser:complete")
        .unwrap_or_else(|| panic!("{emits:?}"));
    assert!(
        complete["data"].to_string().contains("NOT_ENOUGH_MARGIN"),
        "{complete}"
    );
    assert!(told(&emits, "NOT_ENOUGH_MARGIN"), "{emits:?}");
    assert!(!told(&emits, "outside the chase"), "{emits:?}");
    assert_eq!(page.placed(), 1);
}

#[test]
fn a_chase_requotes_after_a_late_post_only_refusal() {
    let mut page = Page::start("chaser:start", BUY_ONE);
    page.hear("refuse o1 POST_ONLY_WOULD_CROSS", 200.0);
    page.advance(400.0);
    assert_eq!(page.placed(), 2);
    page.hear("take o2", 600.0);
    page.advance(3_000.0);
    assert_eq!(page.placed(), 2);
}
