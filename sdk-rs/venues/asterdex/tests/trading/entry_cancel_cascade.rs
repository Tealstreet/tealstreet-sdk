//! Entry-cancel TP/SL cascade (TEAL-19 option c, TEAL-181). A single-lot bracket
//! shares one client ID stem; cancelling its unfilled entry also cancels its legs
//! in the same command. Reply shapes are Aster's live V3 Cancel Order and Query
//! Order rows (captured on the team key, 2026-12-02).
use super::*;

const STEM: &str = "tslk0123456789abcdef01234567";

fn entry_id(mark: char) -> String {
    format!("{STEM}e{mark}")
}
fn leg_client(mark: char) -> String {
    format!("{STEM}{mark}")
}
fn entry(id: &str, client: Option<String>, filled: f64) -> Order {
    Order {
        id: id.into(),
        parent_id: None,
        status: OrderStatus::Open,
        symbol: "BTCUSDT".into(),
        kind: OrderType::Limit,
        side: OrderSide::Buy,
        price: 9000.0,
        amount: 1.0,
        filled,
        remaining: 1.0 - filled,
        reduce_only: false,
        close: None,
        client_order_id: client,
        time_in_force: Some(TimeInForce::GoodTillCancel),
        last_update: 0.0,
        trigger_type: None,
        take_profit: None,
        stop_loss: None,
        extra: None,
    }
}
fn query(request: &HttpRequest, key: &str) -> Option<String> {
    let query = request.url.split_once('?')?.1;
    query
        .split('&')
        .find_map(|pair| pair.strip_prefix(&format!("{key}=")).map(str::to_owned))
}
/// Aster's Cancel Order and Query Order answer: the whole order row.
fn row(id: &str, client: &str, kind: &str, side: &str, status: &str, executed: &str) -> String {
    let reduce = kind != "LIMIT";
    json!({
        "orderId": id.parse::<u64>().unwrap(), "symbol": "BTCUSDT", "status": status,
        "clientOrderId": client, "price": "0", "avgPrice": "0.00000", "origQty": "1",
        "executedQty": executed, "cumQuote": "0", "timeInForce": "GTC", "type": kind,
        "reduceOnly": reduce, "closePosition": false, "side": side, "positionSide": "BOTH",
        "stopPrice": "0", "workingType": "MARK_PRICE", "priceProtect": false, "origType": kind,
        "updateTime": 1700000000000u64,
    })
    .to_string()
}
fn entry_row(status: &str, executed: &str) -> String {
    row("100", &entry_id('b'), "LIMIT", "BUY", status, executed)
}
fn leg_row(id: &str, mark: char, status: &str) -> String {
    let kind = if mark == 's' {
        "STOP_MARKET"
    } else {
        "TAKE_PROFIT_MARKET"
    };
    row(id, &leg_client(mark), kind, "SELL", status, "0")
}
const ORDER_GONE: &str = r#"{"code":-2013,"msg":"Order does not exist."}"#;
const UNKNOWN_ORDER: &str = r#"{"code":-2011,"msg":"Unknown order sent."}"#;

impl Harness {
    /// A linked unfilled bracket in the store: entry 100, stop-loss 101, take-profit 102.
    fn linked(mark: char, filled: f64) -> Self {
        let mut h = Harness::new();
        h.engine.store_mut().set_orders(vec![
            entry("100", Some(entry_id(mark)), filled),
            Order {
                client_order_id: Some(leg_client('s')),
                ..order("101", OrderType::StopLoss)
            },
            Order {
                client_order_id: Some(leg_client('t')),
                ..order("102", OrderType::TakeProfit)
            },
        ]);
        h
    }
    fn cancel(&mut self, ids: &[&str]) {
        self.command(Command::CancelOrders {
            command: 2,
            ids: ids.iter().map(|id| (*id).to_owned()).collect(),
        });
    }
    /// The next GET order read, if any.
    fn read(&mut self) -> Option<HttpRequest> {
        let index = self
            .requests
            .iter()
            .position(|r| r.method == Method::Get && r.url.contains("/order?"))?;
        Some(self.requests.remove(index))
    }
    fn expect_read(&mut self) -> HttpRequest {
        self.read()
            .unwrap_or_else(|| panic!("missing order read: {:?}", self.requests))
    }
    fn no_order_calls(&self) {
        assert!(
            !self.requests.iter().any(|r| r.url.contains("/order?")),
            "{:?}",
            self.requests
        );
    }
    /// The DELETE order for one native ID.
    fn take_cancel(&mut self, id: &str) -> HttpRequest {
        let index = self
            .requests
            .iter()
            .position(|r| {
                r.method == Method::Delete
                    && r.url.contains("/order?")
                    && query(r, "orderId").as_deref() == Some(id)
            })
            .unwrap_or_else(|| panic!("missing cancel of {id}: {:?}", self.requests));
        self.requests.remove(index)
    }
    fn failure(&self, id: u32) -> String {
        self.result(id).as_ref().unwrap_err().clone()
    }
    /// Answers one leg's read with a live row and its cancel, checking both.
    fn cancels_leg(&mut self, mark: char, native: &str) {
        let read = self.expect_read();
        assert_eq!(query(&read, "origClientOrderId"), Some(leg_client(mark)));
        assert_eq!(query(&read, "symbol").as_deref(), Some("BTCUSDT"));
        self.reply(read, &leg_row(native, mark, "NEW"));
        let cancel = self.take(Method::Delete);
        assert_eq!(query(&cancel, "orderId").as_deref(), Some(native));
        self.reply(cancel, &leg_row(native, mark, "CANCELED"));
    }
}

#[test]
fn a_single_lot_bracket_shares_one_link_stem() {
    let mut h = Harness::new();
    let mut opts = limit();
    opts["stopLoss"] = json!(9000.09);
    opts["takeProfit"] = json!(9500.09);
    h.place(opts);
    let entry = h.take(Method::Post);
    let client = query(&entry, "newClientOrderId").expect("the entry carries the link");
    assert_eq!(client.len(), 30, "{client}");
    assert!(
        client.starts_with("tslk") && client.ends_with("eb"),
        "{client}"
    );
    assert!(
        client[4..28]
            .bytes()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
    );
    let stem = &client[..28];
    h.reply(entry, r#"{"orderId":1}"#);
    let sl = h.take(Method::Post);
    assert_eq!(query(&sl, "newClientOrderId"), Some(format!("{stem}s")));
    h.reply(sl, r#"{"orderId":2}"#);
    let tp = h.take(Method::Post);
    assert_eq!(query(&tp, "newClientOrderId"), Some(format!("{stem}t")));
    h.reply(tp, r#"{"orderId":3}"#);
    assert_eq!(h.result(1).as_ref().unwrap(), r#"["1","2","3"]"#);

    // A stop-loss-only bracket names only its stop-loss leg.
    let mut h = Harness::new();
    let mut opts = limit();
    opts["stopLoss"] = json!(9000.09);
    h.place(opts);
    let entry = h.take(Method::Post);
    let client = query(&entry, "newClientOrderId").unwrap();
    assert!(client.ends_with("es"), "{client}");
}

#[test]
fn plain_and_split_orders_stay_unlinked() {
    let mut h = Harness::new();
    h.place(limit());
    let plain = h.take(Method::Post);
    assert_eq!(query(&plain, "newClientOrderId"), None);

    // Split entries are out of scope: none of their rows carries a link.
    let mut h = Harness::new();
    let mut opts = limit();
    opts["amount"] = json!(5.001);
    opts["stopLoss"] = json!(9000.09);
    h.place(opts);
    for index in 0..4 {
        let request = h.take(Method::Post);
        assert_eq!(query(&request, "newClientOrderId"), None, "{}", request.url);
        h.reply(request, &format!(r#"{{"orderId":{}}}"#, index + 1));
    }
}

#[test]
fn cancelling_an_unfilled_linked_entry_cancels_both_legs_in_the_same_command() {
    let mut h = Harness::linked('b', 0.0);
    h.cancel(&["100"]);
    let cancel = h.take(Method::Delete);
    assert_eq!(query(&cancel, "orderId").as_deref(), Some("100"));
    h.reply(cancel, &entry_row("CANCELED", "0"));
    h.cancels_leg('s', "101");
    h.cancels_leg('t', "102");
    h.no_order_calls();
    assert!(h.result(2).is_ok(), "{:?}", h.result(2));
}

#[test]
fn legs_are_read_from_aster_even_when_the_store_has_not_seen_them() {
    let mut h = Harness::new();
    h.engine
        .store_mut()
        .set_orders(vec![entry("100", Some(entry_id('s')), 0.0)]);
    h.cancel(&["100"]);
    let cancel = h.take(Method::Delete);
    h.reply(
        cancel,
        &row("100", &entry_id('s'), "LIMIT", "BUY", "CANCELED", "0"),
    );
    h.cancels_leg('s', "101");
    h.no_order_calls();
    assert!(h.result(2).is_ok(), "{:?}", h.result(2));
}

#[test]
fn an_entry_known_only_from_its_acknowledgement_cascades() {
    let mut h = Harness::new();
    let mut opts = limit();
    opts["takeProfit"] = json!(9500.09);
    h.place(opts);
    let placed = h.take(Method::Post);
    let client = query(&placed, "newClientOrderId").unwrap();
    let stem = client[..28].to_owned();
    h.reply(placed, r#"{"orderId":100}"#);
    let tp = h.take(Method::Post);
    h.reply(tp, r#"{"orderId":102}"#);
    assert!(h.engine.store().order("100").is_none());
    h.cancel(&["100"]);
    let cancel = h.take(Method::Delete);
    h.reply(
        cancel,
        &row("100", &client, "LIMIT", "BUY", "CANCELED", "0"),
    );
    let read = h.expect_read();
    assert_eq!(query(&read, "origClientOrderId"), Some(format!("{stem}t")));
    h.reply(
        read,
        &row(
            "102",
            &format!("{stem}t"),
            "TAKE_PROFIT_MARKET",
            "SELL",
            "NEW",
            "0",
        ),
    );
    let leg = h.take(Method::Delete);
    assert_eq!(query(&leg, "orderId").as_deref(), Some("102"));
    h.reply(
        leg,
        &row(
            "102",
            &format!("{stem}t"),
            "TAKE_PROFIT_MARKET",
            "SELL",
            "CANCELED",
            "0",
        ),
    );
    assert!(h.result(2).is_ok(), "{:?}", h.result(2));
}

#[test]
fn a_fill_in_the_store_keeps_the_legs() {
    let mut h = Harness::linked('b', 0.4);
    h.cancel(&["100"]);
    let cancel = h.take(Method::Delete);
    h.reply(cancel, &entry_row("CANCELED", "0.4"));
    h.no_order_calls();
    assert!(h.result(2).is_ok(), "{:?}", h.result(2));
}

#[test]
fn a_fill_seen_only_in_the_cancel_reply_keeps_the_legs() {
    let mut h = Harness::linked('b', 0.0);
    h.cancel(&["100"]);
    let cancel = h.take(Method::Delete);
    h.reply(cancel, &entry_row("CANCELED", "0.25"));
    h.no_order_calls();
    assert!(h.result(2).is_ok(), "{:?}", h.result(2));
}

#[test]
fn an_already_gone_entry_is_read_back_and_decided_the_same_way() {
    // Cancelled elsewhere with no fill: its legs follow.
    let mut h = Harness::linked('t', 0.0);
    h.cancel(&["100"]);
    let cancel = h.take(Method::Delete);
    h.reply(cancel, UNKNOWN_ORDER);
    let back = h.expect_read();
    assert_eq!(query(&back, "orderId").as_deref(), Some("100"));
    h.reply(
        back,
        &row("100", &entry_id('t'), "LIMIT", "BUY", "CANCELED", "0"),
    );
    h.cancels_leg('t', "102");
    h.no_order_calls();
    assert!(h.result(2).is_ok(), "{:?}", h.result(2));

    // Filled meanwhile: the legs stay.
    let mut h = Harness::linked('b', 0.0);
    h.cancel(&["100"]);
    let cancel = h.take(Method::Delete);
    h.reply(cancel, UNKNOWN_ORDER);
    let back = h.expect_read();
    h.reply(back, &entry_row("FILLED", "1"));
    h.no_order_calls();
    assert!(h.result(2).is_ok(), "{:?}", h.result(2));
}

#[test]
fn an_entry_not_proven_cancelled_unfilled_names_its_legs() {
    let mut h = Harness::linked('b', 0.0);
    h.cancel(&["100"]);
    let cancel = h.take(Method::Delete);
    h.reply(cancel, UNKNOWN_ORDER);
    let back = h.expect_read();
    h.reply(back, ORDER_GONE);
    h.no_order_calls();
    let message = h.failure(2);
    assert!(message.contains("entry 100"), "{message}");
    assert!(message.contains("may still be open"), "{message}");
}

#[test]
fn a_refused_leg_cancel_names_the_leg() {
    let mut h = Harness::linked('b', 0.0);
    h.cancel(&["100"]);
    let cancel = h.take(Method::Delete);
    h.reply(cancel, &entry_row("CANCELED", "0"));
    let read = h.expect_read();
    h.reply(read, &leg_row("101", 's', "NEW"));
    let leg = h.take(Method::Delete);
    h.reply(
        leg,
        r#"{"code":-1102,"msg":"Mandatory parameter 'orderId' was not sent."}"#,
    );
    h.cancels_leg('t', "102");
    let message = h.failure(2);
    assert!(
        message.contains("stop-loss 101 of cancelled entry 100 may still be open"),
        "{message}"
    );
    assert!(!message.contains("take-profit 102"), "{message}");
}

#[test]
fn a_lost_leg_read_names_the_leg() {
    let mut h = Harness::linked('s', 0.0);
    h.cancel(&["100"]);
    let cancel = h.take(Method::Delete);
    h.reply(
        cancel,
        &row("100", &entry_id('s'), "LIMIT", "BUY", "CANCELED", "0"),
    );
    let read = h.expect_read();
    h.reply_status(read, 502, "Bad Gateway");
    h.no_order_calls();
    let message = h.failure(2);
    assert!(
        message.contains("stop-loss of cancelled entry 100 may still be open"),
        "{message}"
    );
}

#[test]
fn a_leg_aster_has_no_record_of_is_named() {
    let mut h = Harness::linked('t', 0.0);
    h.cancel(&["100"]);
    let cancel = h.take(Method::Delete);
    h.reply(
        cancel,
        &row("100", &entry_id('t'), "LIMIT", "BUY", "CANCELED", "0"),
    );
    let read = h.expect_read();
    h.reply(read, ORDER_GONE);
    h.no_order_calls();
    let message = h.failure(2);
    assert!(
        message.contains("take-profit of cancelled entry 100"),
        "{message}"
    );
    assert!(message.contains("may still be open"), "{message}");
}

#[test]
fn a_leg_row_that_fails_an_identity_check_is_never_cancelled() {
    let cases = [
        // Same side as the entry: it would open, not close.
        row("101", &leg_client('s'), "STOP_MARKET", "BUY", "NEW", "0"),
        // Another client ID.
        row("101", "otherclient", "STOP_MARKET", "SELL", "NEW", "0"),
        // Not the stop-loss order type.
        row(
            "101",
            &leg_client('s'),
            "TAKE_PROFIT_MARKET",
            "SELL",
            "NEW",
            "0",
        ),
        // Not reduce-only in one-way mode.
        leg_row("101", 's', "NEW").replace(r#""reduceOnly":true"#, r#""reduceOnly":false"#),
        // Another symbol.
        leg_row("101", 's', "NEW").replace(r#""symbol":"BTCUSDT""#, r#""symbol":"ETHUSDT""#),
    ];
    for body in cases {
        let mut h = Harness::linked('s', 0.0);
        h.cancel(&["100"]);
        let cancel = h.take(Method::Delete);
        h.reply(
            cancel,
            &row("100", &entry_id('s'), "LIMIT", "BUY", "CANCELED", "0"),
        );
        let read = h.expect_read();
        h.reply(read, &body);
        h.no_order_calls();
        let message = h.failure(2);
        assert!(message.contains("may still be open"), "{body}: {message}");
    }
}

#[test]
fn a_hedge_mode_leg_closes_through_the_entrys_position_side() {
    let mut h = Harness::linked('s', 0.0);
    h.engine.store_mut().set_hedged(true);
    h.cancel(&["100"]);
    let cancel = h.take(Method::Delete);
    h.reply(
        cancel,
        &row("100", &entry_id('s'), "LIMIT", "BUY", "CANCELED", "0"),
    );
    let read = h.expect_read();
    let hedged = leg_row("101", 's', "NEW")
        .replace(r#""reduceOnly":true"#, r#""reduceOnly":false"#)
        .replace(r#""positionSide":"BOTH""#, r#""positionSide":"LONG""#);
    h.reply(read, &hedged);
    let leg = h.take(Method::Delete);
    assert_eq!(query(&leg, "orderId").as_deref(), Some("101"));
    h.reply(leg, &leg_row("101", 's', "CANCELED"));
    assert!(h.result(2).is_ok(), "{:?}", h.result(2));
}

#[test]
fn a_leg_that_is_no_longer_open_is_left_alone() {
    for status in ["FILLED", "EXPIRED"] {
        let mut h = Harness::linked('s', 0.0);
        h.cancel(&["100"]);
        let cancel = h.take(Method::Delete);
        h.reply(
            cancel,
            &row("100", &entry_id('s'), "LIMIT", "BUY", "CANCELED", "0"),
        );
        let read = h.expect_read();
        h.reply(read, &leg_row("101", 's', status));
        h.no_order_calls();
        assert!(h.result(2).is_ok(), "{status}: {:?}", h.result(2));
    }
}

#[test]
fn a_leg_found_cancelled_on_its_first_read_may_be_mid_edit() {
    // An edit cancels first and places its replacement under the same link after,
    // so a cancelled leg is named unless this command's own cancel proved it ended.
    for own in [None, Some("{}".to_owned()), Some(UNKNOWN_ORDER.to_owned())] {
        let mut h = Harness::linked('s', 0.0);
        h.cancel(if own.is_some() {
            &["100", "101"]
        } else {
            &["100"]
        });
        let cancel = h.take_cancel("100");
        h.reply(
            cancel,
            &row("100", &entry_id('s'), "LIMIT", "BUY", "CANCELED", "0"),
        );
        if let Some(body) = &own {
            let own = h.take_cancel("101");
            h.reply(own, body);
        }
        let read = h.expect_read();
        h.reply(read, &leg_row("101", 's', "CANCELED"));
        h.no_order_calls();
        let message = h.failure(2);
        assert!(
            message.contains("stop-loss of cancelled entry 100 may still be open"),
            "{own:?}: {message}"
        );
    }
}

#[test]
fn an_edit_in_flight_on_this_engine_never_leaves_its_replacement_silently() {
    // The user drags stop 101 (command 1), then cancels entry 100 (command 2). The
    // edit's cancel lands first, and its replacement is still in flight when the
    // cascade reads the leg: only the cancelled original is there to see.
    let mut h = Harness::new();
    h.load(r#"{"symbols":[{"symbol":"BTCUSDT","status":"TRADING","baseAsset":"BTC","quoteAsset":"USDT","pricePrecision":1,"quantityPrecision":3,"filters":[{"filterType":"PRICE_FILTER","tickSize":"0.1"},{"filterType":"LOT_SIZE","stepSize":"0.001","minQty":"0.001","maxQty":"2"}]}]}"#);
    let i = h
        .requests
        .iter()
        .position(|r| r.url.contains("/openOrders"))
        .unwrap();
    let read = h.requests.remove(i);
    h.reply(read, &format!(r#"[{{"orderId":100,"symbol":"BTCUSDT","type":"LIMIT","side":"BUY","price":"9000","origQty":"1","executedQty":"0","reduceOnly":false,"closePosition":false,"status":"NEW","timeInForce":"GTC","clientOrderId":"{}"}},{{"orderId":101,"symbol":"BTCUSDT","type":"STOP_MARKET","side":"SELL","price":"0","stopPrice":"9300","origQty":"1","executedQty":"0","reduceOnly":true,"closePosition":false,"workingType":"CONTRACT_PRICE","priceProtect":false,"status":"NEW","timeInForce":"GTC","clientOrderId":"{}"}}]"#, entry_id('s'), leg_client('s')));
    h.engine.store_mut().set_tickers(vec![Ticker {
        symbol: "BTCUSDT".into(),
        last: 10000.0,
        mark: 10000.0,
        ..Ticker::default()
    }]);
    h.command(Command::AmendOrder {
        command: 1,
        id: "101".into(),
        price: Some(9200.04),
        amount: None,
    });
    h.cancel(&["100"]);
    let edit = h.take_cancel("101");
    h.reply(edit, &leg_row("101", 's', "CANCELED"));
    let replacement = h.take(Method::Post);
    assert_eq!(
        query(&replacement, "newClientOrderId"),
        Some(leg_client('s'))
    );
    let cancel = h.take_cancel("100");
    h.reply(
        cancel,
        &row("100", &entry_id('s'), "LIMIT", "BUY", "CANCELED", "0"),
    );
    let leg = h.expect_read();
    assert_eq!(query(&leg, "origClientOrderId"), Some(leg_client('s')));
    h.reply(leg, &leg_row("101", 's', "CANCELED"));
    h.reply(replacement, r#"{"orderId":103}"#);
    h.no_order_calls();
    assert!(h.result(1).is_ok(), "{:?}", h.result(1));
    let message = h.failure(2);
    assert!(
        message.contains("stop-loss of cancelled entry 100 may still be open"),
        "{message}"
    );
}

#[test]
fn a_leg_the_caller_cancelled_unproven_and_the_cascade_finds_live_is_restored() {
    use safe_cex_engine::write_plan::ElementResult;
    let mut h = Harness::linked('s', 0.0);
    h.cancel(&["100", "101"]);
    let cancel = h.take_cancel("100");
    h.reply(
        cancel,
        &row("100", &entry_id('s'), "LIMIT", "BUY", "CANCELED", "0"),
    );
    // The caller's own cancel answers without a row: an ordinary cancel, as on master.
    let own = h.take_cancel("101");
    h.reply(own, "{}");
    assert_eq!(
        h.engine.store().order("101").map(|o| o.status),
        Some(OrderStatus::Canceled)
    );
    let read = h.expect_read();
    h.reply(read, &leg_row("101", 's', "NEW"));
    // Aster reports the leg live: the store shows it again.
    assert_eq!(
        h.engine.store().order("101").map(|o| o.status),
        Some(OrderStatus::Open)
    );
    let leg = h.take_cancel("101");
    h.reply(leg, "{}");
    h.no_order_calls();
    let (_, error) = h.failures.last().expect("the command fails visibly");
    assert_eq!(error.outcome, Some(safe_cex_engine::Outcome::Unknown));
    assert!(
        error
            .message
            .contains("stop-loss 101 of cancelled entry 100 may still be open"),
        "{}",
        error.message
    );
    assert_eq!(
        h.engine.store().order("101").map(|o| o.status),
        Some(OrderStatus::Open)
    );
    // The caller's own cancel of 101 is no longer reported applied.
    let rows = error.elements.as_ref().expect("each cancel's result");
    assert!(
        matches!(rows[0].result, ElementResult::Applied { .. }),
        "{:?}",
        rows[0].result
    );
    assert!(
        matches!(rows[1].result, ElementResult::Unknown { .. }),
        "{:?}",
        rows[1].result
    );

    // The cascade's own cancel then proves it ended: the command succeeds.
    let mut h = Harness::linked('s', 0.0);
    h.cancel(&["100", "101"]);
    let cancel = h.take_cancel("100");
    h.reply(
        cancel,
        &row("100", &entry_id('s'), "LIMIT", "BUY", "CANCELED", "0"),
    );
    let own = h.take_cancel("101");
    h.reply(own, "{}");
    h.cancels_leg('s', "101");
    h.no_order_calls();
    assert!(h.result(2).is_ok(), "{:?}", h.result(2));
    assert_eq!(
        h.engine.store().order("101").map(|o| o.status),
        Some(OrderStatus::Canceled)
    );
}

#[test]
fn a_leg_the_caller_cancelled_unproven_and_the_cascade_cannot_read_stays_unknown() {
    use safe_cex_engine::write_plan::ElementResult;
    for reply in ["Bad Gateway", ORDER_GONE] {
        let mut h = Harness::linked('s', 0.0);
        h.cancel(&["100", "101"]);
        let cancel = h.take_cancel("100");
        h.reply(
            cancel,
            &row("100", &entry_id('s'), "LIMIT", "BUY", "CANCELED", "0"),
        );
        let own = h.take_cancel("101");
        h.reply(own, "{}");
        let read = h.expect_read();
        if reply == ORDER_GONE {
            h.reply_status(read, 400, reply);
        } else {
            h.reply_status(read, 502, reply);
        }
        h.no_order_calls();
        let (_, error) = h.failures.last().expect("the command fails visibly");
        assert!(
            error.message.contains("may still be open"),
            "{}",
            error.message
        );
        // The leg wasn't proven ended: it shows open, and the caller's cancel is Unknown.
        assert_eq!(
            h.engine.store().order("101").map(|o| o.status),
            Some(OrderStatus::Open)
        );
        let rows = error.elements.as_ref().expect("each cancel's result");
        assert!(
            matches!(rows[1].result, ElementResult::Unknown { .. }),
            "{:?}",
            rows[1].result
        );
    }

    // A read proving that order ended leaves it settled and the cancel applied.
    let mut h = Harness::linked('s', 0.0);
    h.cancel(&["100", "101"]);
    let cancel = h.take_cancel("100");
    h.reply(
        cancel,
        &row("100", &entry_id('s'), "LIMIT", "BUY", "CANCELED", "0"),
    );
    let own = h.take_cancel("101");
    h.reply(own, "{}");
    let read = h.expect_read();
    h.reply(read, &leg_row("101", 's', "CANCELED"));
    h.no_order_calls();
    let (_, error) = h
        .failures
        .last()
        .expect("an edit may still be replacing it");
    assert_eq!(
        h.engine.store().order("101").map(|o| o.status),
        Some(OrderStatus::Canceled)
    );
    let rows = error.elements.as_ref().expect("each cancel's result");
    assert!(
        matches!(rows[1].result, ElementResult::Applied { .. }),
        "{:?}",
        rows[1].result
    );
}

#[test]
fn a_leg_this_command_already_cancels_is_not_cancelled_twice() {
    let mut h = Harness::linked('b', 0.0);
    h.cancel(&["100", "101"]);
    let cancel = h.take(Method::Delete);
    assert_eq!(query(&cancel, "orderId").as_deref(), Some("100"));
    h.reply(cancel, &entry_row("CANCELED", "0"));
    // The caller's own cancels go before the cascade's reads.
    assert!(h.read().is_none(), "{:?}", h.requests);
    let own = h.take(Method::Delete);
    assert_eq!(query(&own, "orderId").as_deref(), Some("101"));
    h.reply(own, &leg_row("101", 's', "CANCELED"));
    let read = h.expect_read();
    assert_eq!(query(&read, "origClientOrderId"), Some(leg_client('s')));
    h.reply(read, &leg_row("101", 's', "CANCELED"));
    h.cancels_leg('t', "102");
    h.no_order_calls();
    assert!(h.result(2).is_ok(), "{:?}", h.result(2));
}

#[test]
fn an_unlinked_entry_keeps_todays_behaviour() {
    let mut h = Harness::new();
    h.engine.store_mut().set_orders(vec![entry(
        "100",
        Some("nY8xKfiVBYYj8btuDRYRQj".into()),
        0.0,
    )]);
    h.cancel(&["100"]);
    let cancel = h.take(Method::Delete);
    h.reply(
        cancel,
        &row(
            "100",
            "nY8xKfiVBYYj8btuDRYRQj",
            "LIMIT",
            "BUY",
            "CANCELED",
            "0",
        ),
    );
    h.no_order_calls();
    assert!(h.result(2).is_ok(), "{:?}", h.result(2));
}

#[test]
fn a_reply_revealing_a_link_the_store_never_knew_names_the_legs() {
    let mut h = Harness::new();
    h.engine
        .store_mut()
        .set_orders(vec![entry("100", None, 0.0)]);
    h.cancel(&["100"]);
    let cancel = h.take(Method::Delete);
    h.reply(cancel, &entry_row("CANCELED", "0"));
    let message = h.failure(2);
    assert!(message.contains("Entry 100 was cancelled"), "{message}");
    assert!(message.contains("may still be open"), "{message}");
    assert_eq!(
        safe_cex_engine::test_support::cancelled_ids(&h.failures[0].1),
        ["100"]
    );
}

#[test]
fn an_edited_leg_keeps_its_link() {
    let mut h = Harness::new();
    h.load(r#"{"symbols":[{"symbol":"BTCUSDT","status":"TRADING","baseAsset":"BTC","quoteAsset":"USDT","pricePrecision":1,"quantityPrecision":3,"filters":[{"filterType":"PRICE_FILTER","tickSize":"0.1"},{"filterType":"LOT_SIZE","stepSize":"0.001","minQty":"0.001","maxQty":"2"}]}]}"#);
    let i = h
        .requests
        .iter()
        .position(|r| r.url.contains("/openOrders"))
        .unwrap();
    let read = h.requests.remove(i);
    h.reply(read, &format!(r#"[{{"orderId":101,"symbol":"BTCUSDT","type":"STOP_MARKET","side":"SELL","price":"0","stopPrice":"9300","origQty":"1","executedQty":"0","reduceOnly":true,"closePosition":false,"workingType":"CONTRACT_PRICE","priceProtect":false,"status":"NEW","timeInForce":"GTC","clientOrderId":"{}"}}]"#, leg_client('s')));
    h.engine.store_mut().set_tickers(vec![Ticker {
        symbol: "BTCUSDT".into(),
        last: 10000.0,
        mark: 10000.0,
        ..Ticker::default()
    }]);
    h.command(Command::AmendOrder {
        command: 1,
        id: "101".into(),
        price: Some(9200.04),
        amount: None,
    });
    let cancel = h.take(Method::Delete);
    h.reply(cancel, &leg_row("101", 's', "CANCELED"));
    let place = h.take(Method::Post);
    assert_eq!(query(&place, "newClientOrderId"), Some(leg_client('s')));
    h.reply(place, r#"{"orderId":103}"#);
    assert!(h.result(1).is_ok(), "{:?}", h.result(1));
}

#[test]
fn a_put_back_leg_keeps_its_link() {
    use safe_cex_engine::write_plan::ElementResult;
    let mut h = Harness::new();
    h.load(r#"{"symbols":[{"symbol":"BTCUSDT","status":"TRADING","baseAsset":"BTC","quoteAsset":"USDT","pricePrecision":1,"quantityPrecision":3,"filters":[{"filterType":"PRICE_FILTER","tickSize":"0.1"},{"filterType":"LOT_SIZE","stepSize":"0.001","minQty":"0.001","maxQty":"2"}]}]}"#);
    let i = h
        .requests
        .iter()
        .position(|r| r.url.contains("/openOrders"))
        .unwrap();
    let read = h.requests.remove(i);
    h.reply(read, &format!(r#"[{{"orderId":100,"symbol":"BTCUSDT","type":"LIMIT","side":"BUY","price":"9000","origQty":"1","executedQty":"0","reduceOnly":false,"closePosition":false,"status":"NEW","timeInForce":"GTC","clientOrderId":"{}"}},{{"orderId":101,"symbol":"BTCUSDT","type":"STOP_MARKET","side":"SELL","price":"0","stopPrice":"9300","origQty":"1","executedQty":"0","reduceOnly":true,"closePosition":false,"workingType":"CONTRACT_PRICE","priceProtect":false,"status":"NEW","timeInForce":"GTC","clientOrderId":"{}"}}]"#, entry_id('s'), leg_client('s')));
    h.engine.store_mut().set_tickers(vec![Ticker {
        symbol: "BTCUSDT".into(),
        last: 10000.0,
        mark: 10000.0,
        ..Ticker::default()
    }]);
    h.command(Command::AmendOrder {
        command: 1,
        id: "101".into(),
        price: Some(9200.04),
        amount: None,
    });
    let cancel = h.take(Method::Delete);
    h.reply(cancel, &leg_row("101", 's', "CANCELED"));
    let place = h.take(Method::Post);
    h.reply(
        place,
        r#"{"code":-2021,"msg":"Order would immediately trigger."}"#,
    );
    let restore = h.take(Method::Post);
    assert_eq!(query(&restore, "newClientOrderId"), Some(leg_client('s')));
    h.reply(restore, r#"{"orderId":104}"#);
    assert!(h.result(1).is_err());
    // The put-back is cancelled with its entry before the store sees it, and its
    // cancel and the cascade's read both prove nothing.
    assert!(h.engine.store().order("104").is_none());
    h.cancel(&["100", "104"]);
    let cancel = h.take_cancel("100");
    h.reply(
        cancel,
        &row("100", &entry_id('s'), "LIMIT", "BUY", "CANCELED", "0"),
    );
    let own = h.take_cancel("104");
    h.reply(own, "{}");
    let read = h.expect_read();
    assert_eq!(query(&read, "origClientOrderId"), Some(leg_client('s')));
    h.reply_status(read, 400, ORDER_GONE);
    h.no_order_calls();
    let (_, error) = h.failures.last().expect("the command fails visibly");
    assert!(
        error.message.contains("may still be open"),
        "{}",
        error.message
    );
    let rows = error.elements.as_ref().expect("each cancel's result");
    assert!(
        matches!(rows[1].result, ElementResult::Unknown { .. }),
        "{:?}",
        rows[1].result
    );
}

#[test]
fn a_leg_known_only_from_its_acknowledgement_stays_cancellable_while_it_may_be_open() {
    let mut h = Harness::new();
    let mut opts = limit();
    opts["takeProfit"] = json!(9500.09);
    h.place(opts);
    let placed = h.take(Method::Post);
    let client = query(&placed, "newClientOrderId").unwrap();
    let leg = format!("{}t", &client[..28]);
    h.reply(placed, r#"{"orderId":100}"#);
    let tp = h.take(Method::Post);
    h.reply(tp, r#"{"orderId":102}"#);
    assert!(h.engine.store().order("102").is_none());
    h.cancel(&["100", "102"]);
    let cancel = h.take_cancel("100");
    h.reply(
        cancel,
        &row("100", &client, "LIMIT", "BUY", "CANCELED", "0"),
    );
    // The caller's own cancel answers without a row; the cascade then reads the leg
    // live, and its own cancel of it proves nothing.
    let own = h.take_cancel("102");
    h.reply(own, "{}");
    let read = h.expect_read();
    h.reply(
        read,
        &row("102", &leg, "TAKE_PROFIT_MARKET", "SELL", "NEW", "0"),
    );
    let again = h.take_cancel("102");
    h.reply_status(again, 502, "Bad Gateway");
    h.no_order_calls();
    let message = h.failure(2);
    assert!(message.contains("may still be open"), "{message}");
    // A retry by its ID alone still reaches Aster.
    h.command(Command::CancelOrders {
        command: 3,
        ids: vec!["102".into()],
    });
    let retry = h.take_cancel("102");
    assert_eq!(query(&retry, "symbol").as_deref(), Some("BTCUSDT"));
}

#[test]
fn a_reopened_leg_this_client_never_routed_takes_no_placement_capacity() {
    let mut h = Harness::new();
    // Another client's brackets: each entry is known, its leg is not, and the
    // caller cancels both by symbol. The leg reads live and its cancel proves nothing.
    for i in 0..3u32 {
        let stem = format!("tslk{:024x}", i + 1);
        let (entry_native, leg_native) = ((1000 + i).to_string(), (2000 + i).to_string());
        let client = format!("{stem}es");
        (h.engine.store_mut()).set_orders(vec![entry(&entry_native, Some(client.clone()), 0.0)]);
        h.command(Command::CancelOrdersWithSymbols {
            command: 10 + i,
            orders: [&entry_native, &leg_native]
                .map(|id| CancelOrderRef {
                    id: id.clone(),
                    symbol: "BTCUSDT".into(),
                })
                .into(),
            own_orders: false,
        });
        let cancel = h.take_cancel(&entry_native);
        h.reply(
            cancel,
            &row(&entry_native, &client, "LIMIT", "BUY", "CANCELED", "0"),
        );
        let own = h.take_cancel(&leg_native);
        h.reply(own, "{}");
        let read = h.expect_read();
        let leg = format!("{stem}s");
        h.reply(
            read,
            &row(&leg_native, &leg, "STOP_MARKET", "SELL", "NEW", "0"),
        );
        let again = h.take_cancel(&leg_native);
        h.reply_status(again, 502, "Bad Gateway");
        assert!(h.failure(10 + i).contains("may still be open"));
    }
    // None of those legs holds a placement route: the whole bound is still free.
    let value: PlaceOrderOpts = serde_json::from_value(limit()).unwrap();
    h.command(Command::PlaceOrders {
        command: 20,
        orders: vec![value; 10_000],
    });
    assert!(
        !h.done.iter().any(|(id, _)| *id == 20),
        "{:?}",
        h.result(20)
    );
    h.take(Method::Post);
}

#[test]
fn an_engine_sealed_cascade_cancel_releases_its_placement_capacity() {
    let mut h = Harness::new();
    let mut opts = limit();
    opts["takeProfit"] = json!(9500.09);
    h.place(opts);
    let placed = h.take(Method::Post);
    let client = query(&placed, "newClientOrderId").unwrap();
    let leg = format!("{}t", &client[..28]);
    h.reply(placed, r#"{"orderId":100}"#);
    let tp = h.take(Method::Post);
    h.reply(tp, r#"{"orderId":102}"#);
    h.cancel(&["100", "102"]);
    let cancel = h.take_cancel("100");
    h.reply(
        cancel,
        &row("100", &client, "LIMIT", "BUY", "CANCELED", "0"),
    );
    let own = h.take_cancel("102");
    h.reply(own, "{}");
    let read = h.expect_read();
    h.reply(
        read,
        &row("102", &leg, "TAKE_PROFIT_MARKET", "SELL", "NEW", "0"),
    );
    // The engine seals this 502 itself, so the command's own terminal never runs.
    let again = h.take_cancel("102");
    h.reply_status(again, 502, "Bad Gateway");
    assert!(h.failure(2).contains("may still be open"));
    // Only 102's route is live: the cancelled entry holds no slot afterwards.
    let value: PlaceOrderOpts = serde_json::from_value(limit()).unwrap();
    h.command(Command::PlaceOrders {
        command: 20,
        orders: vec![value; 9_999],
    });
    assert!(
        !h.done.iter().any(|(id, _)| *id == 20),
        "{:?}",
        h.result(20)
    );
    h.take(Method::Post);
    h.command(Command::CancelOrders {
        command: 3,
        ids: vec!["102".into()],
    });
    let retry = h.take_cancel("102");
    assert_eq!(query(&retry, "symbol").as_deref(), Some("BTCUSDT"));
}

#[test]
fn a_v3_cascade_reads_and_cancels_on_the_v3_routes() {
    let mut h = Harness::options(v3_options());
    h.engine.store_mut().set_orders(vec![
        entry("100", Some(entry_id('s')), 0.0),
        Order {
            client_order_id: Some(leg_client('s')),
            ..order("101", OrderType::StopLoss)
        },
    ]);
    h.cancel(&["100"]);
    let cancel = h.take(Method::Delete);
    assert!(cancel.url.contains("/fapi/v3/order?"), "{}", cancel.url);
    h.reply(
        cancel,
        &row("100", &entry_id('s'), "LIMIT", "BUY", "CANCELED", "0"),
    );
    let read = h.expect_read();
    assert!(read.url.contains("/fapi/v3/order?"), "{}", read.url);
    assert_eq!(query(&read, "origClientOrderId"), Some(leg_client('s')));
    h.reply(read, &leg_row("101", 's', "NEW"));
    let leg = h.take(Method::Delete);
    assert!(leg.url.contains("/fapi/v3/order?"), "{}", leg.url);
    h.reply(leg, &leg_row("101", 's', "CANCELED"));
    assert!(h.result(2).is_ok(), "{:?}", h.result(2));
}

#[test]
fn a_separate_read_agent_reads_the_legs() {
    let mut h = Harness::options(Options::v1_with_read_agent());
    h.engine.store_mut().set_orders(vec![
        entry("100", Some(entry_id('t')), 0.0),
        Order {
            client_order_id: Some(leg_client('t')),
            ..order("102", OrderType::TakeProfit)
        },
    ]);
    h.cancel(&["100"]);
    let cancel = h.take(Method::Delete);
    h.reply(
        cancel,
        &row("100", &entry_id('t'), "LIMIT", "BUY", "CANCELED", "0"),
    );
    h.cancels_leg('t', "102");
    h.no_order_calls();
    assert!(h.result(2).is_ok(), "{:?}", h.result(2));
}

#[test]
fn an_unproven_leg_cancel_stays_unknown_and_names_the_leg() {
    let mut h = Harness::linked('s', 0.0);
    h.cancel(&["100"]);
    let cancel = h.take(Method::Delete);
    h.reply(
        cancel,
        &row("100", &entry_id('s'), "LIMIT", "BUY", "CANCELED", "0"),
    );
    let read = h.expect_read();
    h.reply(read, &leg_row("101", 's', "NEW"));
    let leg = h.take(Method::Delete);
    h.reply_status(leg, 503, "Service Unavailable");
    let (_, error) = h.failures.last().expect("the command fails visibly");
    assert_eq!(error.outcome, Some(safe_cex_engine::Outcome::Unknown));
    assert!(
        error
            .message
            .contains("stop-loss 101 of cancelled entry 100 may still be open"),
        "{}",
        error.message
    );
}

#[test]
fn an_unproven_entry_cancel_names_its_legs() {
    let mut h = Harness::linked('b', 0.0);
    h.cancel(&["100"]);
    let cancel = h.take(Method::Delete);
    h.reply_status(cancel, 503, "Service Unavailable");
    h.no_order_calls();
    let (_, error) = h.failures.last().expect("the command fails visibly");
    assert_eq!(error.outcome, Some(safe_cex_engine::Outcome::Unknown));
    assert!(error.message.contains("entry 100"), "{}", error.message);
    assert!(
        error.message.contains("may still be open"),
        "{}",
        error.message
    );
}

#[test]
fn a_leg_cancel_reply_that_does_not_prove_the_leg_ended_names_it() {
    let unproven = [
        "{}".to_owned(),
        // Another order's row.
        leg_row("999", 's', "CANCELED"),
        // The leg still live.
        leg_row("101", 's', "NEW"),
    ];
    for body in unproven {
        let mut h = Harness::linked('s', 0.0);
        h.cancel(&["100"]);
        let cancel = h.take(Method::Delete);
        h.reply(
            cancel,
            &row("100", &entry_id('s'), "LIMIT", "BUY", "CANCELED", "0"),
        );
        let read = h.expect_read();
        h.reply(read, &leg_row("101", 's', "NEW"));
        let leg = h.take(Method::Delete);
        h.reply(leg, &body);
        let message = h.failure(2);
        assert!(
            message.contains("stop-loss 101 of cancelled entry 100 may still be open"),
            "{body}: {message}"
        );
    }
}

#[test]
fn an_entry_with_no_known_client_id_needs_its_reply_to_rule_a_link_out() {
    for body in [
        "{}".to_owned(),
        entry_row("CANCELED", "0").replace(&format!(r#""clientOrderId":"{}","#, entry_id('b')), ""),
    ] {
        let mut h = Harness::new();
        h.engine
            .store_mut()
            .set_orders(vec![entry("100", None, 0.0)]);
        h.cancel(&["100"]);
        let cancel = h.take(Method::Delete);
        h.reply(cancel, &body);
        let message = h.failure(2);
        assert!(
            message.contains("Entry 100 was cancelled"),
            "{body}: {message}"
        );
        assert!(message.contains("may still be open"), "{body}: {message}");
        assert_eq!(
            safe_cex_engine::test_support::cancelled_ids(&h.failures[0].1),
            ["100"]
        );
    }

    // A plain client ID, a fill, or an already-gone reply (ruling 5) succeeds as before.
    for body in [
        row(
            "100",
            "nY8xKfiVBYYj8btuDRYRQj",
            "LIMIT",
            "BUY",
            "CANCELED",
            "0",
        ),
        row("100", "", "LIMIT", "BUY", "CANCELED", "0.5"),
        UNKNOWN_ORDER.to_owned(),
    ] {
        let mut h = Harness::new();
        h.engine
            .store_mut()
            .set_orders(vec![entry("100", None, 0.0)]);
        h.cancel(&["100"]);
        let cancel = h.take(Method::Delete);
        h.reply(cancel, &body);
        assert!(h.result(2).is_ok(), "{body}: {:?}", h.result(2));
    }
}

#[test]
fn an_entry_absent_from_the_store_needs_its_reply_to_rule_a_link_out() {
    for body in [
        "{}".to_owned(),
        r#"{"orderId":100,"status":"CANCELED","executedQty":"0"}"#.to_owned(),
    ] {
        let mut h = Harness::new();
        h.command(Command::CancelOrdersWithSymbols {
            command: 2,
            orders: vec![CancelOrderRef {
                id: "100".into(),
                symbol: "BTCUSDT".into(),
            }],
            own_orders: false,
        });
        let cancel = h.take(Method::Delete);
        h.reply(cancel, &body);
        let message = h.failure(2);
        assert!(
            message.contains("Entry 100 was cancelled"),
            "{body}: {message}"
        );
        assert!(message.contains("may still be open"), "{body}: {message}");
        assert_eq!(
            safe_cex_engine::test_support::cancelled_ids(&h.failures[0].1),
            ["100"]
        );
    }
    // A plain order this client placed is known plain before the store sees it.
    let mut h = Harness::new();
    h.place(limit());
    let placed = h.take(Method::Post);
    h.reply(placed, r#"{"orderId":100}"#);
    h.cancel(&["100"]);
    let cancel = h.take(Method::Delete);
    h.reply(cancel, "{}");
    assert!(h.result(2).is_ok(), "{:?}", h.result(2));
}

#[test]
fn a_leg_the_caller_also_cancels_is_read_after_that_cancel() {
    // The caller's cancel of 101 is an ordinary cancel; the leg read after it decides.
    for (own_reply, read_reply, cascade_reply) in [
        ("{}".to_owned(), leg_row("101", 's', "NEW"), Some("{}")),
        (
            leg_row("101", 's', "NEW"),
            leg_row("101", 's', "NEW"),
            Some("{}"),
        ),
        ("{}".to_owned(), ORDER_GONE.to_owned(), None),
    ] {
        let mut h = Harness::linked('s', 0.0);
        h.cancel(&["100", "101"]);
        let cancel = h.take(Method::Delete);
        h.reply(
            cancel,
            &row("100", &entry_id('s'), "LIMIT", "BUY", "CANCELED", "0"),
        );
        let own = h.take(Method::Delete);
        assert_eq!(query(&own, "orderId").as_deref(), Some("101"));
        h.reply(own, &own_reply);
        let read = h.expect_read();
        h.reply(read, &read_reply);
        if let Some(body) = cascade_reply {
            let leg = h.take(Method::Delete);
            assert_eq!(query(&leg, "orderId").as_deref(), Some("101"));
            h.reply(leg, body);
        }
        h.no_order_calls();
        let message = h.failure(2);
        assert!(
            message.contains("stop-loss 101 of cancelled entry 100 may still be open")
                || message.contains("stop-loss of cancelled entry 100 may still be open"),
            "{own_reply} {read_reply}: {message}"
        );
    }

    // Cancelled by the caller before the leg read: the cascade cancels what is still live.
    let mut h = Harness::linked('s', 0.0);
    h.cancel(&["101", "100"]);
    let own = h.take(Method::Delete);
    assert_eq!(query(&own, "orderId").as_deref(), Some("101"));
    h.reply(own, "{}");
    let cancel = h.take(Method::Delete);
    h.reply(
        cancel,
        &row("100", &entry_id('s'), "LIMIT", "BUY", "CANCELED", "0"),
    );
    h.cancels_leg('s', "101");
    h.no_order_calls();
    assert!(h.result(2).is_ok(), "{:?}", h.result(2));
}

#[test]
fn cancel_all_by_symbol_needs_no_cascade_and_raises_no_false_warning() {
    let mut h = Harness::linked('b', 0.0);
    h.command(Command::CancelSymbolOrders {
        command: 2,
        symbol: "BTCUSDT".into(),
    });
    for (id, body) in [
        ("100", entry_row("CANCELED", "0")),
        ("101", leg_row("101", 's', "CANCELED")),
        ("102", leg_row("102", 't', "CANCELED")),
    ] {
        let cancel = h.take(Method::Delete);
        assert_eq!(query(&cancel, "orderId").as_deref(), Some(id));
        h.reply(cancel, &body);
    }
    h.sweep("BTCUSDT");
    h.no_order_calls();
    assert!(h.result(2).is_ok(), "{:?}", h.result(2));
}

#[test]
fn a_leg_replaced_by_another_clients_edit_is_cancelled_too() {
    let mut h = Harness::linked('s', 0.0);
    h.cancel(&["100"]);
    let cancel = h.take(Method::Delete);
    h.reply(
        cancel,
        &row("100", &entry_id('s'), "LIMIT", "BUY", "CANCELED", "0"),
    );
    let read = h.expect_read();
    h.reply(read, &leg_row("101", 's', "NEW"));
    // Another client's edit cancelled 101 and placed 103 under the same link.
    let leg = h.take(Method::Delete);
    h.reply(leg, UNKNOWN_ORDER);
    h.cancels_leg('s', "103");
    h.no_order_calls();
    assert!(h.result(2).is_ok(), "{:?}", h.result(2));

    // Replaced again before its cancel: never reported as cancelled.
    let mut h = Harness::linked('s', 0.0);
    h.cancel(&["100"]);
    let cancel = h.take(Method::Delete);
    h.reply(
        cancel,
        &row("100", &entry_id('s'), "LIMIT", "BUY", "CANCELED", "0"),
    );
    let read = h.expect_read();
    h.reply(read, &leg_row("101", 's', "NEW"));
    let leg = h.take(Method::Delete);
    h.reply(leg, UNKNOWN_ORDER);
    let reread = h.expect_read();
    h.reply(reread, &leg_row("103", 's', "NEW"));
    let leg = h.take(Method::Delete);
    assert_eq!(query(&leg, "orderId").as_deref(), Some("103"));
    h.reply(leg, UNKNOWN_ORDER);
    h.no_order_calls();
    let message = h.failure(2);
    assert!(
        message.contains("stop-loss 103 of cancelled entry 100 may still be open"),
        "{message}"
    );
}

#[test]
fn a_native_unknown_entry_cancel_names_its_legs() {
    let mut h = Harness::linked('b', 0.0);
    h.cancel(&["100"]);
    let cancel = h.take(Method::Delete);
    h.reply_status(
        cancel,
        400,
        r#"{"code":-1007,"msg":"Timeout waiting for response from backend server. Send status unknown; execution status unknown."}"#,
    );
    h.no_order_calls();
    let (_, error) = h.failures.last().expect("the command fails visibly");
    assert_eq!(error.outcome, Some(safe_cex_engine::Outcome::Unknown));
    assert!(
        error.message.contains("entry 100") && error.message.contains("may still be open"),
        "{}",
        error.message
    );
}

#[test]
fn a_leg_row_without_a_status_is_never_cancelled() {
    let mut h = Harness::linked('s', 0.0);
    h.cancel(&["100"]);
    let cancel = h.take(Method::Delete);
    h.reply(
        cancel,
        &row("100", &entry_id('s'), "LIMIT", "BUY", "CANCELED", "0"),
    );
    let read = h.expect_read();
    h.reply(
        read,
        &leg_row("101", 's', "NEW").replace(r#""status":"NEW","#, ""),
    );
    h.no_order_calls();
    let message = h.failure(2);
    assert!(message.contains("may still be open"), "{message}");
}

#[test]
fn a_leg_row_of_an_unrecognised_side_is_never_cancelled() {
    let mut h = Harness::linked('s', 0.0);
    h.cancel(&["100"]);
    let cancel = h.take(Method::Delete);
    h.reply(
        cancel,
        &row("100", &entry_id('s'), "LIMIT", "BUY", "CANCELED", "0"),
    );
    let read = h.expect_read();
    h.reply(
        read,
        &row(
            "101",
            &leg_client('s'),
            "STOP_MARKET",
            "UNKNOWN",
            "NEW",
            "0",
        ),
    );
    h.no_order_calls();
    let message = h.failure(2);
    assert!(message.contains("may still be open"), "{message}");
}

#[test]
fn a_split_bracket_draws_no_link_stem() {
    let mut h = Harness::new();
    h.engine
        .set_entropy(Box::new(|_| Err("no identity entropy".into())))
        .unwrap();
    let mut opts = limit();
    opts["amount"] = json!(5.001);
    opts["stopLoss"] = json!(9000.09);
    h.place(opts);
    for index in 0..4 {
        let request = h.take(Method::Post);
        assert_eq!(query(&request, "newClientOrderId"), None, "{}", request.url);
        h.reply(request, &format!(r#"{{"orderId":{}}}"#, index + 1));
    }
    assert!(h.result(1).is_ok(), "{:?}", h.result(1));
}

#[test]
fn a_compacted_detail_still_names_entries_only_the_reply_linked() {
    let ids: Vec<String> = (0..30).map(|n| format!("{}", 1000 + n)).collect();
    let mut h = Harness::new();
    let mut orders = vec![entry("100", Some(entry_id('s')), 0.0)];
    orders.extend(ids.iter().map(|id| entry(id, None, 0.0)));
    h.engine.store_mut().set_orders(orders);
    let mut cancels = vec!["100"];
    cancels.extend(ids.iter().map(String::as_str));
    h.cancel(&cancels);
    let cancel = h.take(Method::Delete);
    assert_eq!(query(&cancel, "orderId").as_deref(), Some("100"));
    h.reply(
        cancel,
        &row("100", &entry_id('s'), "LIMIT", "BUY", "CANCELED", "0"),
    );
    for id in &ids {
        let cancel = h.take(Method::Delete);
        assert_eq!(query(&cancel, "orderId").as_deref(), Some(id.as_str()));
        let client = format!("tslk{:024x}eb", id.parse::<u64>().unwrap());
        h.reply(cancel, &row(id, &client, "LIMIT", "BUY", "CANCELED", "0"));
    }
    // Entry 100's leg read follows the caller's own cancels.
    let read = h.expect_read();
    h.reply(read, ORDER_GONE);
    // The message itself, not the legacy text's partial order IDs.
    let (_, error) = h.failures.last().expect("the command fails visibly");
    let message = &error.message;
    assert!(message.contains("may still be open"), "{message}");
    assert!(
        message.contains("1000") && message.contains("1029"),
        "{message}"
    );
}

/// A V3 account whose read slot names another wallet: its signed reads fail locally,
/// before dispatch, while its cancels still go out.
fn unsigned_reads() -> Options {
    let key = format!("0x{}", "36".repeat(32));
    let signer = safe_cex_crypto::ethereum::private_key_address(&key).unwrap();
    Options {
        key: Some(signer.clone()),
        application_id: Some("0x63DD5aCC6b1aa0f563956C0e534DD30B6dcF7C4e".into()),
        auth_private_key: Some(key),
        read_key: Some("0x2222222222222222222222222222222222222222".into()),
        read_secret: Some("ignored-when-aliased".into()),
        ..Options::default()
    }
}

#[test]
fn an_unproven_leg_cancel_leaves_the_leg_open_in_the_store() {
    for ids in [&["100"][..]] {
        for body in ["{}".to_owned(), leg_row("101", 's', "NEW")] {
            let mut h = Harness::linked('s', 0.0);
            h.cancel(ids);
            let cancel = h.take(Method::Delete);
            h.reply(
                cancel,
                &row("100", &entry_id('s'), "LIMIT", "BUY", "CANCELED", "0"),
            );
            let read = h.expect_read();
            h.reply(read, &leg_row("101", 's', "NEW"));
            let leg = h.take(Method::Delete);
            assert_eq!(query(&leg, "orderId").as_deref(), Some("101"));
            h.reply(leg, &body);
            h.no_order_calls();
            let (_, error) = h.failures.last().expect("the command fails visibly");
            assert_eq!(
                error.outcome,
                Some(safe_cex_engine::Outcome::Unknown),
                "{ids:?} {body}"
            );
            assert!(
                error
                    .message
                    .contains("stop-loss 101 of cancelled entry 100 may still be open"),
                "{ids:?} {body}: {}",
                error.message
            );
            assert_eq!(
                h.engine.store().order("101").map(|o| o.status),
                Some(OrderStatus::Open),
                "{ids:?} {body}"
            );
        }
    }
}

#[test]
fn a_leg_found_cancelled_after_it_went_missing_may_have_been_replaced() {
    // Another client's edit cancelled 101 and has yet to place its replacement under
    // the same link: the re-read lands in that gap and sees only the cancelled original.
    let mut h = Harness::linked('s', 0.0);
    h.cancel(&["100"]);
    let cancel = h.take(Method::Delete);
    h.reply(
        cancel,
        &row("100", &entry_id('s'), "LIMIT", "BUY", "CANCELED", "0"),
    );
    let read = h.expect_read();
    h.reply(read, &leg_row("101", 's', "NEW"));
    let leg = h.take(Method::Delete);
    h.reply(leg, UNKNOWN_ORDER);
    let reread = h.expect_read();
    assert_eq!(query(&reread, "origClientOrderId"), Some(leg_client('s')));
    h.reply(reread, &leg_row("101", 's', "CANCELED"));
    h.no_order_calls();
    let message = h.failure(2);
    assert!(
        message.contains("stop-loss 101 of cancelled entry 100 may still be open"),
        "{message}"
    );

    // A stop that fired is never replaced by an edit.
    let mut h = Harness::linked('s', 0.0);
    h.cancel(&["100"]);
    let cancel = h.take(Method::Delete);
    h.reply(
        cancel,
        &row("100", &entry_id('s'), "LIMIT", "BUY", "CANCELED", "0"),
    );
    let read = h.expect_read();
    h.reply(read, &leg_row("101", 's', "NEW"));
    let leg = h.take(Method::Delete);
    h.reply(leg, UNKNOWN_ORDER);
    let reread = h.expect_read();
    h.reply(reread, &leg_row("101", 's', "FILLED"));
    h.no_order_calls();
    assert!(h.result(2).is_ok(), "{:?}", h.result(2));
}

#[test]
fn a_live_entry_read_back_is_not_a_confirmed_cancellation() {
    let mut h = Harness::linked('b', 0.0);
    h.cancel(&["100"]);
    let cancel = h.take(Method::Delete);
    h.reply(cancel, UNKNOWN_ORDER);
    let back = h.expect_read();
    h.reply(back, &entry_row("PARTIALLY_FILLED", "0.25"));
    h.no_order_calls();
    let message = h.failure(2);
    assert!(message.contains("entry 100"), "{message}");
    assert!(message.contains("may still be open"), "{message}");

    // Cancelled elsewhere after a partial fill: the legs stay and the cancel stands.
    let mut h = Harness::linked('b', 0.0);
    h.cancel(&["100"]);
    let cancel = h.take(Method::Delete);
    h.reply(cancel, UNKNOWN_ORDER);
    let back = h.expect_read();
    h.reply(back, &entry_row("CANCELED", "0.25"));
    h.no_order_calls();
    assert!(h.result(2).is_ok(), "{:?}", h.result(2));
}

#[test]
fn an_unsent_cascade_read_still_sends_the_callers_other_cancels() {
    let mut h = Harness::options(unsigned_reads());
    h.engine.store_mut().set_orders(vec![
        entry("100", Some(entry_id('s')), 0.0),
        Order {
            client_order_id: Some(leg_client('s')),
            ..order("101", OrderType::StopLoss)
        },
        order("200", OrderType::Limit),
    ]);
    h.cancel(&["100", "200"]);
    let cancel = h.take(Method::Delete);
    assert_eq!(query(&cancel, "orderId").as_deref(), Some("100"));
    h.reply(
        cancel,
        &row("100", &entry_id('s'), "LIMIT", "BUY", "CANCELED", "0"),
    );
    assert!(h.read().is_none(), "{:?}", h.requests);
    let other = h.take(Method::Delete);
    assert_eq!(query(&other, "orderId").as_deref(), Some("200"));
    h.reply(
        other,
        &row("200", "plain200", "LIMIT", "SELL", "CANCELED", "0"),
    );
    h.no_order_calls();
    let message = h.failure(2);
    assert!(
        message.contains("stop-loss of cancelled entry 100 may still be open"),
        "{message}"
    );
    assert!(
        h.engine
            .store()
            .order("200")
            .is_none_or(|o| o.status != OrderStatus::Open)
    );
}

#[test]
fn an_unsent_entry_cancel_is_not_reported_as_unconfirmed() {
    // The primary slot names another wallet: every write fails locally, before dispatch.
    let key = format!("0x{}", "37".repeat(32));
    let mut h = Harness::options(Options {
        key: Some("0x2222222222222222222222222222222222222222".into()),
        application_id: Some("0x63DD5aCC6b1aa0f563956C0e534DD30B6dcF7C4e".into()),
        auth_private_key: Some(key),
        ..Options::default()
    });
    h.engine.store_mut().set_orders(vec![
        entry("100", Some(entry_id('s')), 0.0),
        Order {
            client_order_id: Some(leg_client('s')),
            ..order("101", OrderType::StopLoss)
        },
    ]);
    h.cancel(&["100"]);
    h.no_order_calls();
    let (_, error) = h.failures.last().expect("the command fails visibly");
    assert_eq!(error.outcome, Some(safe_cex_engine::Outcome::NotSent));
    assert!(
        !error.message.contains("couldn’t confirm entry 100"),
        "{}",
        error.message
    );
}

#[test]
fn a_leg_known_only_from_its_acknowledgement_ties_the_callers_cancel_to_its_link() {
    use safe_cex_engine::write_plan::ElementResult;
    let mut h = Harness::new();
    let mut opts = limit();
    opts["stopLoss"] = json!(9000.09);
    h.place(opts);
    let placed = h.take(Method::Post);
    let client = query(&placed, "newClientOrderId").unwrap();
    let stem = client[..28].to_owned();
    h.reply(placed, r#"{"orderId":100}"#);
    let sl = h.take(Method::Post);
    h.reply(sl, r#"{"orderId":101}"#);
    assert!(h.engine.store().order("101").is_none());
    h.cancel(&["100", "101"]);
    let cancel = h.take_cancel("100");
    h.reply(
        cancel,
        &row("100", &client, "LIMIT", "BUY", "CANCELED", "0"),
    );
    // The caller's own cancel of the leg answers without its row.
    let own = h.take_cancel("101");
    h.reply(own, "{}");
    let read = h.expect_read();
    assert_eq!(query(&read, "origClientOrderId"), Some(format!("{stem}s")));
    h.reply_status(read, 400, ORDER_GONE);
    h.no_order_calls();
    let (_, error) = h.failures.last().expect("the command fails visibly");
    assert!(
        error.message.contains("may still be open"),
        "{}",
        error.message
    );
    // The leg wasn't proven ended, so the caller's cancel of it is no longer applied.
    let rows = error.elements.as_ref().expect("each cancel's result");
    assert!(
        matches!(rows[1].result, ElementResult::Unknown { .. }),
        "{:?}",
        rows[1].result
    );
}

#[test]
fn a_proven_plain_cancel_frees_its_placement_route_at_once() {
    let mut h = Harness::new();
    h.engine
        .store_mut()
        .set_orders(vec![order("200", OrderType::StopLoss)]);
    h.place(limit());
    let placed = h.take(Method::Post);
    h.reply(placed, r#"{"orderId":100}"#);
    assert!(h.engine.store().order("100").is_none());
    h.cancel(&["100", "200"]);
    let cancel = h.take_cancel("100");
    h.reply(
        cancel,
        &row(
            "100",
            "web_aB3dE5gH7jK9mN1pQ3",
            "LIMIT",
            "BUY",
            "CANCELED",
            "0",
        ),
    );
    // 200's cancel is still in flight; nothing can reopen 100, so its route is free.
    let value: PlaceOrderOpts = serde_json::from_value(limit()).unwrap();
    h.command(Command::PlaceOrders {
        command: 20,
        orders: vec![value; 10_000],
    });
    assert!(
        !h.done.iter().any(|(id, _)| *id == 20),
        "{:?}",
        h.result(20)
    );
}

#[test]
fn a_restored_leg_route_keeps_its_link() {
    use safe_cex_engine::write_plan::ElementResult;
    let mut h = Harness::new();
    let mut opts = limit();
    opts["stopLoss"] = json!(9000.09);
    h.place(opts);
    let placed = h.take(Method::Post);
    let client = query(&placed, "newClientOrderId").unwrap();
    let leg = format!("{}s", &client[..28]);
    h.reply(placed, r#"{"orderId":100}"#);
    let sl = h.take(Method::Post);
    h.reply(sl, r#"{"orderId":101}"#);
    // The store sees the entry, not yet its leg.
    (h.engine.store_mut()).set_orders(vec![entry("100", Some(client.clone()), 0.0)]);
    h.cancel(&["100", "101"]);
    let cancel = h.take_cancel("100");
    h.reply(
        cancel,
        &row("100", &client, "LIMIT", "BUY", "CANCELED", "0"),
    );
    let own = h.take_cancel("101");
    h.reply(own, "{}");
    let read = h.expect_read();
    // An unrelated command is admitted while the leg read is in flight.
    h.command(Command::CancelOrdersWithSymbols {
        command: 9,
        orders: vec![CancelOrderRef {
            id: "555".into(),
            symbol: "BTCUSDT".into(),
        }],
        own_orders: false,
    });
    h.reply(read, &row("101", &leg, "STOP_MARKET", "SELL", "NEW", "0"));
    let again = h.take_cancel("101");
    h.reply_status(again, 502, "Bad Gateway");
    assert!(h.failure(2).contains("may still be open"));
    // Cancelling both again: the leg read fails, so the caller's cancel of the
    // leg it still ties to the link is not reported applied.
    h.cancel(&["100", "101"]);
    let cancel = h.take_cancel("100");
    h.reply_status(cancel, 400, UNKNOWN_ORDER);
    let own = h.take_cancel("101");
    h.reply(own, "{}");
    let read = h.expect_read();
    assert_eq!(query(&read, "orderId").as_deref(), Some("100"));
    h.reply(read, &row("100", &client, "LIMIT", "BUY", "CANCELED", "0"));
    let read = h.expect_read();
    assert_eq!(query(&read, "origClientOrderId"), Some(leg));
    h.reply_status(read, 502, "Bad Gateway");
    let (_, error) = h.failures.last().expect("the command fails visibly");
    assert!(
        error.message.contains("may still be open"),
        "{}",
        error.message
    );
    let rows = error.elements.as_ref().expect("each cancel's result");
    assert!(
        matches!(rows[1].result, ElementResult::Unknown { .. }),
        "{:?}",
        rows[1].result
    );
}

#[test]
fn a_leg_cancel_reply_naming_another_order_leaves_the_leg_open() {
    let mut h = Harness::linked('s', 0.0);
    h.cancel(&["100"]);
    let cancel = h.take(Method::Delete);
    h.reply(
        cancel,
        &row("100", &entry_id('s'), "LIMIT", "BUY", "CANCELED", "0"),
    );
    let read = h.expect_read();
    h.reply(read, &leg_row("101", 's', "NEW"));
    let leg = h.take(Method::Delete);
    h.reply(
        leg,
        &row(
            "999",
            &leg_client('s'),
            "STOP_MARKET",
            "SELL",
            "FILLED",
            "1",
        ),
    );
    let message = h.failure(2);
    assert!(
        message.contains("stop-loss 101 of cancelled entry 100 may still be open"),
        "{message}"
    );
    let order = h.engine.store().order("101").expect("the leg stays");
    assert_eq!((order.status, order.filled), (OrderStatus::Open, 0.0));

    // Its own row still applies.
    let mut h = Harness::linked('s', 0.0);
    h.cancel(&["100"]);
    let cancel = h.take(Method::Delete);
    h.reply(
        cancel,
        &row("100", &entry_id('s'), "LIMIT", "BUY", "CANCELED", "0"),
    );
    let read = h.expect_read();
    h.reply(read, &leg_row("101", 's', "NEW"));
    let leg = h.take(Method::Delete);
    h.reply(
        leg,
        &row(
            "101",
            &leg_client('s'),
            "STOP_MARKET",
            "SELL",
            "FILLED",
            "1",
        ),
    );
    let order = h.engine.store().order("101").expect("the leg's row");
    assert_eq!((order.status, order.filled), (OrderStatus::Closed, 1.0));
}

#[test]
fn independent_cleanup_survives_a_503_leg_cancel() {
    let mut h = Harness::linked('b', 0.0);
    h.cancel(&["100"]);
    let cancel = h.take(Method::Delete);
    h.reply(
        cancel,
        &row("100", &entry_id('b'), "LIMIT", "BUY", "CANCELED", "0"),
    );
    let read = h.expect_read();
    h.reply(read, &leg_row("101", 's', "NEW"));
    let leg = h.take(Method::Delete);
    h.reply_status(leg, 503, "Service Unavailable");
    assert!(h.failures.is_empty(), "{:?}", h.failures);
    h.cancels_leg('t', "102");
    let (_, error) = h.failures.last().expect("original Unknown remains");
    assert_eq!(error.outcome, Some(safe_cex_engine::Outcome::Unknown));
    assert!(error.message.contains("stop-loss"), "{}", error.message);
    assert!(!error.message.contains("take-profit"), "{}", error.message);
}
