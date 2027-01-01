//! A Spot amend cancels first, and Binance ends a whole order list when one member is
//! cancelled, so a listed order is never amended (TEAL-1285), in the page's engine too, and a
//! cancel never ends a partner the trader was not told of (TEAL-1561).
//! https://github.com/binance/binance-spot-api-docs/blob/master/rest-api.md#cancel-order-list-trade
use support::Options;
mod support;

use safe_cex_engine::model::OrderStatus;
use safe_cex_engine::{Command, Event, Method};
use safe_cex_venue_binance::Variant;
use support::Harness;

const ORDER: &str = "/api/v3/order";
const MESSAGE: &str = "This order was not changed. It is linked to another order on Binance, and moving it would cancel both. To move it, cancel both orders and place them again";
const LIST: &str = "/api/v3/orderList";
const REFERENCE: &str = "/api/v3/referencePrice";
const UNCHECKED: &str = "This order was not changed. Binance didn’t say whether it is linked to another order, and moving a linked order would cancel both. Try again shortly";
const EXCHANGE_INFO: &str = r#"{"symbols":[{"symbol":"BTCUSDT","status":"TRADING","baseAsset":"BTC","quoteAsset":"USDT","filters":[{"filterType":"PRICE_FILTER","tickSize":"0.1"},{"filterType":"LOT_SIZE","stepSize":"1","minQty":"1","maxQty":"100"}]}]}"#;

fn row(native: u64, client: &str, kind: &str, price: &str, stop: &str, list: &str) -> String {
    format!(
        r#"{{"symbol":"BTCUSDT","orderId":{native},"clientOrderId":"{client}","price":"{price}","stopPrice":"{stop}","origQty":"7","executedQty":"0","status":"NEW","type":"{kind}","side":"SELL","timeInForce":"GTC"{list}}}"#
    )
}

/// A take profit and stop loss in list 5, an order outside any list, and one without the field.
fn orders() -> String {
    format!(
        "[{},{},{},{}]",
        row(
            12,
            "target",
            "LIMIT_MAKER",
            "11000",
            "0",
            r#","orderListId":5"#
        ),
        row(13, "stop", "STOP_LOSS", "0", "9000", r#","orderListId":5"#),
        row(14, "alone", "LIMIT", "12000", "0", r#","orderListId":-1"#),
        row(15, "unsaid", "LIMIT", "12500", "0", ""),
    )
}

fn spot(orders: &str) -> Harness {
    let mut h = Harness::started(Options {
        variant: Variant::Spot,
        key: Some("api-key".into()),
        secret: Some("secret".into()),
        ..Options::default()
    });
    h.respond("/api/v3/exchangeInfo", 200, EXCHANGE_INFO);
    h.respond("/api/v3/ticker/24hr", 200, r#"[{"symbol":"BTCUSDT","lastPrice":"10000","bidPrice":"9999","askPrice":"10001","priceChangePercent":"0","volume":"1","quoteVolume":"10000"}]"#);
    h.respond("/api/v3/account", 200, r#"{"balances":[]}"#);
    h.respond("/api/v3/openOrders", 200, orders);
    let socket = h.socket("ws-api/v3").unwrap();
    h.event(Event::WsOpened { socket });
    h.answer_open_reads();
    h.message(
        "ws-api/v3",
        r#"{"id":"tealstreet-user-data-10","status":200,"result":{"subscriptionId":0}}"#,
    );
    h.respond("/api/v3/account", 200, r#"{"balances":[]}"#);
    h.respond("/api/v3/openOrders", 200, orders);
    h.message(
        "ws-api/v3",
        r#"{"id":"tealstreet-user-data-heartbeat-11","status":200,"result":[{"subscriptionId":0}]}"#,
    );
    h
}

fn amend(h: &mut Harness, command: u32, id: &str, price: Option<f64>, amount: Option<f64>) {
    h.event(Event::Command(Command::AmendOrder {
        command,
        id: id.into(),
        price,
        amount,
    }));
}

fn refused(h: &Harness, command: u32, id: &str, price: f64) {
    assert!(h.requests.is_empty(), "sent: {:?}", h.requests);
    let error = h.result(command).expect("refused at once").clone();
    assert_eq!(error.expect_err("refused"), MESSAGE);
    let order = h.engine.store().order(id).unwrap();
    assert_eq!((order.status, order.price), (OrderStatus::Open, price));
}

fn cancels_first(h: &mut Harness, native: u64) {
    let cancel = h.take(ORDER);
    assert_eq!(cancel.method, Method::Delete, "{}", cancel.url);
    assert!(
        cancel.url.contains(&native.to_string()) || cancel.url.contains("origClientOrderId"),
        "{}",
        cancel.url
    );
}

fn event(native: u64, client: &str, list: &str) -> String {
    format!(
        r#"{{"subscriptionId":0,"event":{{"e":"executionReport","i":{native},"s":"BTCUSDT","c":"{client}","S":"SELL","o":"LIMIT_MAKER","X":"NEW","x":"NEW","p":"11500","P":"0","q":"7","z":"0","l":"0","f":"GTC"{list}}}}}"#
    )
}

#[test]
fn either_side_of_a_linked_pair_is_refused_before_anything_is_sent() {
    let mut h = spot(&orders());
    amend(&mut h, 91, "target", Some(11100.0), None);
    refused(&h, 91, "target", 11000.0);
    amend(&mut h, 92, "stop", Some(9100.0), None);
    refused(&h, 92, "stop", 9000.0);
    amend(&mut h, 93, "stop", None, Some(5.0));
    refused(&h, 93, "stop", 9000.0);
}

#[test]
fn a_linked_stop_limit_names_the_pair_rather_than_telling_the_user_to_cancel_one() {
    let pair = format!(
        "[{}]",
        row(
            13,
            "stop",
            "STOP_LOSS_LIMIT",
            "8900",
            "9000",
            r#","orderListId":5"#
        )
    );
    let mut h = spot(&pair);
    amend(&mut h, 91, "stop", Some(9100.0), None);
    refused(&h, 91, "stop", 8900.0);
}

#[test]
fn orders_outside_a_list_still_move() {
    for (id, native) in [("alone", 14), ("unsaid", 15)] {
        let mut h = spot(&orders());
        amend(&mut h, 91, id, Some(12100.0), None);
        cancels_first(&mut h, native);
    }
}

#[test]
fn a_pair_seen_first_on_the_stream_is_refused_too() {
    let mut h = spot("[]");
    h.message("ws-api/v3", &event(21, "streamed", r#","g":7"#));
    h.message("ws-api/v3", &event(22, "single", r#","g":-1"#));
    amend(&mut h, 91, "streamed", Some(11600.0), None);
    refused(&h, 91, "streamed", 11500.0);
    amend(&mut h, 92, "single", Some(11600.0), None);
    cancels_first(&mut h, 22);
}

#[test]
fn a_reused_client_id_takes_its_new_orders_membership() {
    let mut h = spot("[]");
    h.message("ws-api/v3", &event(21, "reused", r#","g":7"#));
    h.message("ws-api/v3", &event(22, "reused", r#","g":-1"#));
    amend(&mut h, 91, "reused", Some(11600.0), None);
    cancels_first(&mut h, 22);
}

/// The page's engine, fed `orders` by a source that owns the stream. An `older` source's state
/// does not say which orders are linked.
fn page(orders: &str, older: bool) -> Harness {
    page_with(EXCHANGE_INFO, orders, older)
}

fn page_with(info: &str, orders: &str, older: bool) -> Harness {
    let mut source = spot(orders);
    let mut engine = support::engine(Options {
        variant: Variant::Spot,
        key: Some("api-key".into()),
        secret: Some("secret".into()),
        ..Options::default()
    });
    engine.set_frame_fed().unwrap();
    let mut fed = Harness::from_engine(engine);
    fed.respond("/api/v3/exchangeInfo", 200, info);
    fed.now = source.now;
    let mut frame = source.engine.snapshot_frame(source.now).to_vec();
    if older {
        for client in ["target", "stop", "alone", "unsaid", "entry"] {
            if orders.contains(&format!(r#""clientOrderId":"{client}""#)) {
                unsay(&mut frame, client);
            }
        }
    }
    fed.engine.apply_frame(fed.now, &frame, true).unwrap();
    fed.collect();
    assert!(fed.requests.is_empty(), "{:?}", fed.paths());
    fed
}

/// Write the state's list byte of `client` as sources did before it carried one.
fn unsay(frame: &mut [u8], client: &str) {
    let mut row = Vec::new();
    for text in [client, "BTCUSDT"] {
        row.extend_from_slice(&(text.len() as u32).to_le_bytes());
        row.extend_from_slice(text.as_bytes());
    }
    let found: Vec<usize> = (0..frame.len() - row.len())
        .filter(|at| frame[*at..].starts_with(&row) && frame[at + row.len()] != 0)
        .collect();
    let [at] = found[..] else {
        panic!("{client}: {found:?}");
    };
    frame[at + row.len()] = 0;
}

fn cancel(h: &mut Harness, command: u32, ids: &[&str]) {
    h.event(Event::Command(Command::CancelOrders {
        command,
        ids: ids.iter().map(|id| (*id).into()).collect(),
    }));
}

fn ack(native: u64, client: &str, list: i64) -> String {
    format!(
        r#"{{"symbol":"BTCUSDT","orderId":{native},"orderListId":{list},"origClientOrderId":"{client}","clientOrderId":"cancel{native}","origQty":"7","executedQty":"0","status":"CANCELED"}}"#
    )
}

fn both_ended() -> String {
    ended_as("CANCELED")
}

/// The list's answer to a cancel of the target, with this status for the stop.
fn ended_as(partner: &str) -> String {
    format!(
        r#"{{"orderListId":5,"symbol":"BTCUSDT","listStatusType":"ALL_DONE","listOrderStatus":"ALL_DONE","orders":[{{"symbol":"BTCUSDT","orderId":12,"clientOrderId":"target"}},{{"symbol":"BTCUSDT","orderId":13,"clientOrderId":"stop"}}],"orderReports":[{},{}]}}"#,
        ack(12, "target", 5),
        ack(13, "stop", 5).replace("CANCELED", partner)
    )
}

/// What the trader was shown beside a command's own answer.
fn warnings(h: &Harness) -> Vec<&str> {
    (h.events.iter())
        .filter(|event| event.code == "order.partially_filled")
        .map(|event| event.message.as_str())
        .collect()
}

#[test]
fn the_page_refuses_to_move_a_linked_order_and_moves_others_without_another_read() {
    let mut h = page(&orders(), false);
    amend(&mut h, 91, "target", Some(11100.0), None);
    refused(&h, 91, "target", 11000.0);
    amend(&mut h, 92, "stop", None, Some(5.0));
    refused(&h, 92, "stop", 9000.0);
    for (id, native) in [("alone", 14), ("unsaid", 15)] {
        let mut h = page(&orders(), false);
        amend(&mut h, 93, id, Some(12100.0), None);
        cancels_first(&mut h, native);
    }
}

#[test]
fn an_edit_reads_the_order_first_when_the_source_does_not_say() {
    for (list, answer) in [
        (r#","orderListId":5"#, Some(MESSAGE)),
        (r#","orderListId":-1"#, None),
        ("", Some(UNCHECKED)),
    ] {
        let mut h = page(&orders(), true);
        amend(&mut h, 91, "target", Some(11100.0), None);
        let read = h.take(ORDER);
        assert_eq!(read.method, Method::Get, "{}", read.url);
        assert!(read.url.contains("origClientOrderId=target"));
        assert_eq!(read.timeout_ms, Some(2_000));
        assert!(h.requests.is_empty(), "{:?}", h.paths());
        let row = row(12, "target", "LIMIT_MAKER", "11000", "0", list);
        h.reply(read.id, 200, "", &row);
        match answer {
            Some(message) => refused_with(&h, 91, message),
            None => cancels_first(&mut h, 12),
        }
    }
}

fn refused_with(h: &Harness, command: u32, message: &str) {
    assert!(h.requests.is_empty(), "sent: {:?}", h.paths());
    let error = h.result(command).expect("refused").clone();
    assert_eq!(error.expect_err("refused"), message);
}

#[test]
fn an_edit_whose_check_fails_changes_nothing_and_a_known_order_is_not_read_again() {
    let mut h = page(&orders(), true);
    amend(&mut h, 91, "target", Some(11100.0), None);
    let read = h.take(ORDER);
    h.reply(read.id, 503, "", "");
    refused_with(&h, 91, UNCHECKED);
    amend(&mut h, 92, "target", Some(11100.0), None);
    let read = h.take(ORDER);
    let listed = row(
        12,
        "target",
        "LIMIT_MAKER",
        "11000",
        "0",
        r#","orderListId":5"#,
    );
    h.reply(read.id, 200, "", &listed);
    refused_with(&h, 92, MESSAGE);
    amend(&mut h, 93, "target", Some(11100.0), None);
    refused(&h, 93, "target", 11000.0);
}

#[test]
fn the_check_goes_out_beside_the_price_band_read_and_either_can_refuse() {
    let banded = EXCHANGE_INFO.replace(
        r#""filters":["#,
        r#""filters":[{"filterType":"PERCENT_PRICE_BY_SIDE","bidMultiplierUp":"1.2","bidMultiplierDown":"0.5","askMultiplierUp":"2","askMultiplierDown":"0.8","avgPriceMins":5},"#,
    );
    let reference = |price: &str| {
        format!(r#"{{"symbol":"BTCUSDT","referencePrice":"{price}","timestamp":1796130597568}}"#)
    };
    for (list, price, sends) in [
        (-1, "10000", true),
        (5, "10000", false),
        (-1, "1000", false),
    ] {
        for band_first in [true, false] {
            let mut h = page_with(&banded, &orders(), true);
            amend(&mut h, 91, "alone", Some(12100.0), None);
            let band = h.take(REFERENCE);
            let check = h.take(ORDER);
            assert_eq!(check.method, Method::Get);
            let listed = format!(r#","orderListId":{list}"#);
            let listed = row(14, "alone", "LIMIT", "12000", "0", &listed);
            let mut answers = [(band.id, reference(price)), (check.id, listed)];
            if !band_first {
                answers.reverse();
            }
            for (id, body) in answers {
                assert!(h.requests.is_empty(), "{:?}", h.paths());
                h.reply(id, 200, "", &body);
            }
            if sends {
                cancels_first(&mut h, 14);
            } else {
                assert!(h.requests.is_empty(), "{:?}", h.paths());
                assert!(h.result(91).unwrap().is_err());
            }
        }
    }
}

#[test]
fn a_later_state_that_numbers_its_lists_anew_keeps_each_pair_together() {
    let mut source = spot(&orders());
    let mut h = page(&orders(), false);
    for (native, client) in [(31, "first"), (32, "second")] {
        source.message("ws-api/v3", &event(native, client, r#","g":3"#));
    }
    let frame = source.engine.snapshot_frame(source.now).to_vec();
    h.engine.apply_frame(h.now, &frame, true).unwrap();
    h.collect();
    for (command, id, partner) in [
        (91, "target", "stop loss at 9000"),
        (92, "first", "limit order at 11500"),
    ] {
        cancel(&mut h, command, &[id]);
        let error = h.result(command).unwrap().clone().unwrap_err();
        let text = format!("linked it to your {partner}, and cancelling one cancels both");
        assert!(error.contains(&text), "{error}");
    }
}

#[test]
fn our_own_orders_need_no_check() {
    let own = format!(
        "[{}]",
        row(
            16,
            "x-s3vFFRQpown",
            "LIMIT",
            "12000",
            "0",
            r#","orderListId":-1"#
        )
    );
    let mut source = spot(&own);
    let mut frame = source.engine.snapshot_frame(source.now).to_vec();
    unsay(&mut frame, "x-s3vFFRQpown");
    let mut h = page("[]", false);
    h.engine.apply_frame(h.now, &frame, true).unwrap();
    h.collect();
    amend(&mut h, 91, "x-s3vFFRQpown", Some(12100.0), None);
    cancels_first(&mut h, 16);
}

#[test]
fn a_cancel_of_one_linked_order_says_so_and_sends_nothing() {
    for mut h in [spot(&orders()), page(&orders(), false)] {
        cancel(&mut h, 91, &["target"]);
        assert!(h.requests.is_empty(), "{:?}", h.paths());
        let error = h.result(91).unwrap().clone().unwrap_err();
        assert_eq!(
            error,
            "This order was not cancelled. Binance linked it to your stop loss at 9000, and cancelling one cancels both. To cancel both, cancel them together or use Cancel all, which cancels every order on this coin"
        );
        cancel(&mut h, 92, &["stop", "alone"]);
        let sent = h.take(ORDER);
        assert!(sent.url.contains("origClientOrderId=alone"), "{}", sent.url);
        assert!(h.requests.is_empty(), "{:?}", h.paths());
        h.reply(sent.id, 200, "", &ack(14, "alone", -1));
        let error = h.result(92).unwrap().clone().unwrap_err();
        assert!(
            error.contains("linked it to your limit order at 11000"),
            "{error}"
        );
        for id in ["target", "stop"] {
            assert_eq!(
                h.engine.store().order(id).unwrap().status,
                OrderStatus::Open
            );
        }
        assert!(warnings(&h).is_empty());
    }
}

#[test]
fn cancel_anyway_sends_it_and_names_the_partner_that_ended() {
    for mut h in [spot(&orders()), page(&orders(), false)] {
        cancel(&mut h, 91, &["target"]);
        let error = h.result(91).unwrap().clone().unwrap_err();
        assert!(
            error.contains(safe_cex_engine::error::CANCEL_LINKED),
            "{error}"
        );
        h.event(Event::Command(Command::CancelOrdersWithoutStop {
            command: 92,
            ids: vec!["target".into()],
        }));
        let sent = h.take(ORDER);
        assert_eq!(sent.method, Method::Delete);
        assert!(
            sent.url.contains("origClientOrderId=target"),
            "{}",
            sent.url
        );
        h.reply(sent.id, 200, "", &ack(12, "target", 5));
        let read = h.take(LIST);
        h.reply(read.id, 200, "", &both_ended());
        assert!(h.result(92).unwrap().is_ok());
        assert_eq!(warnings(&h), [GONE_TOO]);
    }
}

#[test]
fn a_cancel_of_both_ends_both_and_warns_of_nothing() {
    for mut h in [spot(&orders()), page(&orders(), false)] {
        cancel(&mut h, 91, &["target", "stop"]);
        let first = h.take(ORDER);
        assert_eq!(first.method, Method::Delete);
        h.reply(first.id, 200, "", &ack(12, "target", 5));
        let second = h.take(ORDER);
        assert_eq!(second.method, Method::Delete, "{}", second.url);
        assert!(second.url.contains("origClientOrderId=stop"));
        h.reply(
            second.id,
            400,
            "",
            r#"{"code":-2011,"msg":"Unknown order sent."}"#,
        );
        if h.has_request(ORDER) {
            let proof = h.take(ORDER);
            assert_eq!(proof.method, Method::Get);
            h.reply(
                proof.id,
                200,
                "",
                &row(13, "stop", "STOP_LOSS", "0", "9000", r#","orderListId":5"#)
                    .replace("NEW", "CANCELED"),
            );
        }
        assert!(h.result(91).unwrap().is_ok(), "{:?}", h.result(91));
        assert!(warnings(&h).is_empty(), "{:?}", warnings(&h));
    }
}

const GONE_TOO: &str = "Binance also cancelled your BTCUSDT stop loss at 9000: it was linked to the order you cancelled";

#[test]
fn a_cancel_that_ends_an_unknown_partner_names_it() {
    // Binance answers with the order alone: its list is read once the cancel is settled.
    let mut h = page(&orders(), true);
    cancel(&mut h, 91, &["target"]);
    let sent = h.take(ORDER);
    assert_eq!(sent.method, Method::Delete, "at once: {}", sent.url);
    h.reply(sent.id, 200, "", &ack(12, "target", 5));
    let read = h.take(LIST);
    assert!(read.url.contains("orderListId=5"), "{}", read.url);
    assert_eq!((read.method, read.timeout_ms), (Method::Get, Some(2_000)));
    h.reply(read.id, 200, "", &both_ended());
    assert!(h.result(91).unwrap().is_ok());
    assert_eq!(warnings(&h), [GONE_TOO]);

    // Binance answers with the list: nothing more is read. A partner it calls expired ended too.
    for partner in ["CANCELED", "EXPIRED"] {
        let mut h = page(&orders(), true);
        cancel(&mut h, 91, &["target"]);
        let sent = h.take(ORDER);
        h.reply(sent.id, 200, "", &ended_as(partner));
        assert!(h.requests.is_empty(), "{:?}", h.paths());
        assert!(h.result(91).unwrap().is_ok());
        assert_eq!(warnings(&h), [GONE_TOO]);
        for id in ["target", "stop"] {
            let status = h.engine.store().order(id).map(|order| order.status);
            assert!(
                status.is_none_or(|status| status == OrderStatus::Canceled),
                "{id}"
            );
        }
    }
}

#[test]
fn a_list_that_cannot_be_read_leaves_the_cancel_done_and_still_warns() {
    let mut h = page(&orders(), true);
    cancel(&mut h, 91, &["target"]);
    let sent = h.take(ORDER);
    h.reply(sent.id, 200, "", &ack(12, "target", 5));
    let read = h.take(LIST);
    h.reply(read.id, 503, "", "");
    assert!(h.result(91).unwrap().is_ok());
    assert_eq!(
        warnings(&h),
        [
            "The order you cancelled was linked to another order on Binance, and that one may have been cancelled too. Check your open orders"
        ]
    );
}

#[test]
fn a_cancel_outside_any_list_reads_nothing_more() {
    for older in [false, true] {
        let mut h = page(&orders(), older);
        cancel(&mut h, 91, &["alone"]);
        let sent = h.take(ORDER);
        h.reply(sent.id, 200, "", &ack(14, "alone", -1));
        assert!(h.requests.is_empty(), "{:?}", h.paths());
        assert!(h.result(91).unwrap().is_ok());
        assert!(warnings(&h).is_empty());
    }
}

#[test]
fn cancel_all_still_ends_linked_orders() {
    for mut h in [spot(&orders()), page(&orders(), false)] {
        h.event(Event::Command(Command::CancelSymbolOrders {
            command: 91,
            symbol: "BTCUSDT".into(),
        }));
        assert_eq!(h.take("/api/v3/openOrders").method, Method::Delete);
    }
}

/// Two stops of one list and an ID nobody knows: a list has no entry its stops wait for.
#[test]
fn a_cancel_of_both_stops_goes_out_beside_an_unknown_order() {
    let pair = format!(
        "[{},{}]",
        row(
            12,
            "target",
            "TAKE_PROFIT_LIMIT",
            "11000",
            "10900",
            r#","orderListId":5"#
        ),
        row(
            13,
            "stop",
            "STOP_LOSS_LIMIT",
            "8900",
            "9000",
            r#","orderListId":5"#
        ),
    );
    const GONE: &str = r#"{"code":-2011,"msg":"Unknown order sent."}"#;
    for mut h in [spot(&pair), page(&pair, false)] {
        cancel(&mut h, 91, &["target", "stop", "nobody"]);
        let mut cancelled = Vec::new();
        for _ in 0..12 {
            if h.requests.is_empty() {
                break;
            }
            let sent = h.requests.remove(0);
            let named = ["target", "stop", "nobody"]
                .into_iter()
                .find(|id| sent.url.contains(&format!("origClientOrderId={id}")));
            match (sent.method, named) {
                (Method::Delete, Some("target")) => {
                    cancelled.push("target");
                    h.reply(sent.id, 200, "", &ack(12, "target", 5));
                }
                (Method::Delete, Some("stop")) => {
                    cancelled.push("stop");
                    h.reply(sent.id, 200, "", &ack(13, "stop", 5));
                }
                _ => h.reply(sent.id, 400, "", GONE),
            }
        }
        cancelled.sort_unstable();
        assert_eq!(cancelled, ["stop", "target"]);
        for id in ["target", "stop"] {
            let status = h.engine.store().order(id).map(|order| order.status);
            assert!(
                status.is_none_or(|status| status == OrderStatus::Canceled),
                "{id} {status:?}"
            );
        }
    }
}

/// A buy in list 7 that has partly filled, and the stop loss that waits for all of it.
fn waiting(filled: &str) -> String {
    let entry = row(20, "entry", "LIMIT", "9500", "0", r#","orderListId":7"#)
        .replace(r#""side":"SELL""#, r#""side":"BUY""#)
        .replace(
            r#""executedQty":"0""#,
            &format!(r#""executedQty":"{filled}""#),
        );
    let stop = row(21, "stop", "STOP_LOSS", "0", "9000", r#","orderListId":7"#);
    format!("[{entry},{stop}]")
}

#[test]
fn a_part_that_had_filled_without_its_stop_is_said_before_and_after() {
    for (filled, before, after) in [
        (
            "3",
            " 3 BTC has filled and would have no stop loss.",
            ". 3 BTC had filled and has no stop loss now",
        ),
        ("0", "", ""),
    ] {
        for mut h in [spot(&waiting(filled)), page(&waiting(filled), false)] {
            cancel(&mut h, 91, &["entry"]);
            assert!(h.requests.is_empty(), "{:?}", h.paths());
            assert_eq!(
                h.result(91).unwrap().clone().unwrap_err(),
                format!(
                    "This order was not cancelled. Binance linked it to your stop loss at 9000, and cancelling one cancels both.{before} To cancel both, cancel them together or use Cancel all, which cancels every order on this coin"
                )
            );
        }
        for whole in [false, true] {
            let mut h = page(&waiting(filled), true);
            cancel(&mut h, 91, &["entry"]);
            let sent = h.take(ORDER);
            let report = |native, client| {
                ack(native, client, 7)
                    .replace(r#""side":"SELL""#, r#""side":"BUY""#)
                    .replace(
                        r#""executedQty":"0""#,
                        &format!(r#""executedQty":"{filled}""#),
                    )
            };
            let list = format!(
                r#"{{"orderListId":7,"symbol":"BTCUSDT","listStatusType":"ALL_DONE","listOrderStatus":"ALL_DONE","orders":[{{"symbol":"BTCUSDT","orderId":20,"clientOrderId":"entry"}},{{"symbol":"BTCUSDT","orderId":21,"clientOrderId":"stop"}}],"orderReports":[{},{}]}}"#,
                report(20, "entry"),
                ack(21, "stop", 7)
            );
            if whole {
                h.reply(sent.id, 200, "", &list);
            } else {
                h.reply(sent.id, 200, "", &report(20, "entry"));
                let read = h.take(LIST);
                h.reply(read.id, 200, "", &list);
            }
            assert_eq!(warnings(&h), [format!("{GONE_TOO}{after}")]);
        }
    }
}

#[test]
fn every_linked_order_of_two_lists_is_named() {
    let list = |native, name: &str, kind: &str, price: &str, stop: &str, list: u8| {
        row(
            native,
            name,
            kind,
            price,
            stop,
            &format!(r#","orderListId":{list}"#),
        )
    };
    let two = format!(
        "[{},{},{},{}]",
        list(12, "target", "LIMIT_MAKER", "11000", "0", 5),
        list(13, "stop", "STOP_LOSS", "0", "9000", 5),
        list(22, "target2", "LIMIT_MAKER", "12000", "0", 6),
        list(23, "stop2", "STOP_LOSS", "0", "8000", 6),
    );
    for mut h in [spot(&two), page(&two, false)] {
        cancel(&mut h, 91, &["target", "target2"]);
        assert!(h.requests.is_empty(), "{:?}", h.paths());
        let error = h.result(91).unwrap().clone().unwrap_err();
        for stop in ["stop loss at 9000", "stop loss at 8000"] {
            assert!(error.contains(stop), "{error}");
        }
    }
}

/// "Cancel anyway" on an order that filled meanwhile: its own status is read, as for any cancel.
#[test]
fn a_cancel_anyway_of_an_order_that_had_filled_is_not_a_success() {
    for (status, filled, cancelled) in [("FILLED", "7", false), ("CANCELED", "0", true)] {
        for mut h in [spot(&orders()), page(&orders(), false)] {
            h.event(Event::Command(Command::CancelOrdersWithoutStop {
                command: 92,
                ids: vec!["target".into()],
            }));
            let sent = h.take(ORDER);
            assert_eq!(sent.method, Method::Delete);
            h.reply(
                sent.id,
                400,
                "",
                r#"{"code":-2011,"msg":"Unknown order sent."}"#,
            );
            assert!(h.result(92).is_none(), "{:?}", h.result(92));
            let read = h.take(ORDER);
            assert_eq!(read.method, Method::Get);
            let now = row(
                12,
                "target",
                "LIMIT_MAKER",
                "11000",
                "0",
                r#","orderListId":5"#,
            )
            .replace("NEW", status)
            .replace(
                r#""executedQty":"0""#,
                &format!(r#""executedQty":"{filled}""#),
            );
            h.reply(read.id, 200, "", &now);
            match h.result(92).unwrap() {
                Ok(_) => assert!(cancelled),
                Err(error) => assert!(!cancelled && error.contains("already filled"), "{error}"),
            }
        }
    }
}
