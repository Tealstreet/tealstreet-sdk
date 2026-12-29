//! A split reduce-only market order whose later lots find nothing left to close (TEAL-1350).
use super::*;
use safe_cex_engine::{HttpRequest, Notice, VenueError};

/// Bybit's three texts for 110017. `COVERED` came back live (2026-12-29, IDs replaced here) for the
/// third and fourth lot of a close that two lots completed, and for a reduce-only limit refused
/// beside a position that stayed open. The other two are recorded for single orders only.
const COVERED: &str = "orderQty will be truncated to zero.";
const ZERO: &str = "current position is zero, cannot fix reduce-only order qty";
const SAME_SIDE: &str = "reduce-only order has same side with current position";
const READ: &str = "/v5/position/list?category=linear&symbol=BTCUSDT";

fn largest_ten(mut h: Harness) -> Harness {
    let mut markets = h.engine.store().markets().to_vec();
    let btc = markets.iter_mut().find(|m| m.symbol == "BTCUSDT").unwrap();
    btc.limits.amount.max = 10.0;
    btc.limits.amount.min = 1.0;
    btc.precision.amount = 1.0;
    h.engine.store_mut().set_markets(markets);
    h
}

fn close(kind: OrderType, side: OrderSide, amount: f64) -> PlaceOrderOpts {
    let mut order = limit("BTCUSDT", side, amount, 96_000.0);
    order.kind = kind;
    order.reduce_only = Some(true);
    if kind == OrderType::Market {
        order.price = None;
    }
    order
}

fn lots(request: &HttpRequest) -> usize {
    let body: serde_json::Value = serde_json::from_str(body(request)).unwrap();
    body["request"].as_array().unwrap().len()
}

/// One batch answer: each row an accepted order, or a refusal.
fn answer(rows: &[Result<&str, (i64, &str)>]) -> String {
    let ids: Vec<_> = rows
        .iter()
        .map(|row| serde_json::json!({"orderId": row.unwrap_or(""), "orderLinkId": ""}))
        .collect();
    let codes: Vec<_> = rows
        .iter()
        .map(|row| match row {
            Ok(_) => serde_json::json!({"code": 0, "msg": "OK"}),
            Err((code, text)) => serde_json::json!({"code": code, "msg": text}),
        })
        .collect();
    serde_json::json!({"retCode": 0, "retMsg": "OK", "result": {"list": ids},
        "retExtInfo": {"list": codes}})
    .to_string()
}

fn row(index: i64, side: &str, size: &str) -> serde_json::Value {
    serde_json::json!({"symbol": "BTCUSDT", "positionIdx": index, "side": side, "size": size})
}
fn listed(rows: &[serde_json::Value]) -> String {
    serde_json::json!({"retCode": 0, "result": {"list": rows, "nextPageCursor": ""}}).to_string()
}

fn error(h: &Harness, command: u32) -> VenueError {
    h.notices
        .iter()
        .find_map(|notice| match notice {
            Notice::CommandFailed {
                command: own,
                error,
            } if *own == command => Some(error.clone()),
            _ => None,
        })
        .unwrap_or_else(|| panic!("no failure: {:?}", h.done))
}

fn done(h: &Harness, command: u32) -> Vec<String> {
    let result = h.result(command).expect("settled").as_ref().expect("done");
    assert!(h.command_errors.is_empty(), "{:?}", h.command_errors);
    serde_json::from_str(result).unwrap()
}

/// Sends a close and answers its first batch.
fn answered(mut h: Harness, order: PlaceOrderOpts, rows: &[Result<&str, (i64, &str)>]) -> Harness {
    place(&mut h, 7, vec![order]);
    let batch = h.take("/v5/order/create-batch");
    assert_eq!(lots(&batch), rows.len());
    h.command_errors.clear();
    h.reply(batch.id, 200, &answer(rows));
    h
}

/// What any split order reports for this answer: a limit is never read as a close.
fn as_reported_today(
    rows: &[Result<&str, (i64, &str)>],
) -> (serde_json::Value, Vec<(u32, String)>) {
    let order = close(OrderType::Limit, OrderSide::Sell, rows.len() as f64 * 10.0);
    let h = answered(largest_ten(ready()), order, rows);
    assert!(!h.has_request(READ));
    (serde_json::to_value(error(&h, 7)).unwrap(), said(&h))
}

/// The distinct lines logged: the engine repeats a refused call's own when it ends the command.
fn said(h: &Harness) -> Vec<(u32, String)> {
    let mut said = h.command_errors.clone();
    said.sort();
    said.dedup();
    said
}

const PARTLY: [Result<&str, (i64, &str)>; 4] = [
    Ok("a"),
    Ok("b"),
    Err((110017, COVERED)),
    Err((110017, COVERED)),
];

fn partly_closed(h: Harness) -> Harness {
    answered(h, close(OrderType::Market, OrderSide::Sell, 40.0), &PARTLY)
}

/// The list shows 0.01, the trader has just bought more, and closes with a far larger order. Every
/// lot goes out, so all of the position closes, and the read says so.
#[test]
fn a_close_larger_than_the_listed_position_is_done_once_a_read_shows_it_flat() {
    for options in [
        credentials(),
        Options {
            variant: safe_cex_venue_bybit::Variant::Demo,
            ..credentials()
        },
    ] {
        let mut h = partly_closed(largest_ten(ready_options(options)));
        assert_eq!(h.engine.store().positions()[0].contracts, 0.01);
        h.advance(900.0);
        assert!(!h.has_request(READ), "a read this soon can miss the fills");
        assert!(h.result(7).is_none());
        h.advance(200.0);
        h.respond(READ, 200, &listed(&[row(0, "", "0")]));
        h.advance(0.0);
        assert_eq!(done(&h, 7), ["a", "b"]);
        assert!(!h.has_request("/v5/order/create"), "nothing is resent");
        assert!(
            h.logs.iter().any(|log| log.contains(COVERED)),
            "Bybit's own words are logged"
        );
    }
}

#[test]
fn a_close_is_reported_as_today_unless_the_read_shows_the_side_flat() {
    let today = as_reported_today(&PARTLY);
    let answers = [
        (200, listed(&[row(0, "Buy", "3")])),
        (200, listed(&[])),
        (200, listed(&[row(0, "", "")])),
        (200, listed(&[row(0, "", "x")])),
        (200, listed(&[row(0, "", "-1")])),
        (200, listed(&[row(0, "", "3")])),
        (200, listed(&[row(1, "", "0")])),
        (200, listed(&[row(0, "", "0"), row(0, "", "0")])),
        (200, listed(&[row(0, "", "0"), row(1, "", "0")])),
        (200, listed(&[row(1, "", "0"), row(1, "", "0")])),
        (200, listed(&[row(1, "Buy", "3"), row(2, "", "0")])),
        (
            200,
            listed(&[row(0, "", "0")]).replace("BTCUSDT", "ETHUSDT"),
        ),
        (
            200,
            listed(&[row(0, "", "0")]).replace("\"positionIdx\":0,", ""),
        ),
        (
            200,
            r#"{"retCode":10006,"retMsg":"Too many visits!","result":{}}"#.into(),
        ),
        (200, "not json".into()),
        (500, listed(&[row(0, "", "0")])),
    ];
    for (status, body) in answers {
        let mut h = partly_closed(largest_ten(ready()));
        h.advance(1_100.0);
        h.respond(READ, status, &body);
        h.advance(0.0);
        assert_eq!(
            serde_json::to_value(error(&h, 7)).unwrap(),
            today.0,
            "{body}"
        );
        assert_eq!(said(&h), today.1, "{body}");
    }
    // The connection is lost, or nothing comes back in time.
    for lost in [true, false] {
        let mut h = partly_closed(largest_ten(ready()));
        h.advance(1_100.0);
        let read = h.take(READ).id;
        if lost {
            h.event(Event::HttpFailed {
                request: read,
                error: "connection lost",
            });
        }
        h.advance(if lost { 0.0 } else { 4_800.0 });
        assert_eq!(h.result(7).is_some(), lost);
        h.advance(200.0);
        assert_eq!(serde_json::to_value(error(&h, 7)).unwrap(), today.0);
        if !lost {
            h.reply(read, 200, &listed(&[row(0, "", "0")]));
            h.advance(10.0);
            assert_eq!(h.done.len(), 1, "a late read changes nothing");
        }
    }
}

/// The stream shows the position open again, or still, right before the read.
#[test]
fn a_newer_stream_frame_showing_the_position_open_outranks_a_flat_read() {
    for (size, closes) in [("3", false), ("0", true)] {
        let mut h = partly_closed(largest_ten(ready()));
        h.advance(500.0);
        h.message("/v5/private", &position_frame(size));
        h.advance(600.0);
        h.respond(READ, 200, &listed(&[row(0, "", "0")]));
        h.advance(0.0);
        assert_eq!(matches!(h.result(7), Some(Ok(_))), closes, "{size}");
    }
}

/// The account's own position read lands in between. It must not forget that the stream showed the
/// side open again after the close's read went out.
#[test]
fn an_account_read_does_not_hide_a_frame_newer_than_the_closes_read() {
    let mut h = largest_ten(ready());
    h.advance(2_000.0);
    let mut h = partly_closed(h);
    h.advance(1_100.0);
    let read = h.take(READ).id;
    h.message("/v5/private", &position_frame("3"));
    h.advance(2_000.0);
    let open = POSITIONS.replace(r#""size":"0.010""#, r#""size":"3""#);
    for (coin, page) in [("USDT", open.as_str()), ("USDC", EMPTY_LIST)] {
        let path = format!("/v5/position/list?category=linear&settleCoin={coin}");
        h.respond(&path, 200, page);
    }
    assert!(h.result(7).is_none());
    h.reply(read, 200, &listed(&[row(0, "", "0")]));
    h.advance(0.0);
    assert!(matches!(h.result(7), Some(Err(_))), "{:?}", h.done);
}

#[test]
fn the_read_counts_only_the_side_the_order_closes() {
    let long = |size| row(1, "Buy", size);
    let short = |size| row(2, "Sell", size);
    for (side, rows, closes) in [
        (OrderSide::Sell, vec![long("0"), short("5")], true),
        (OrderSide::Sell, vec![short("5"), long("0")], true),
        (OrderSide::Sell, vec![long("5"), short("0")], false),
        (OrderSide::Buy, vec![long("5"), short("0")], true),
        (OrderSide::Buy, vec![long("0"), short("5")], false),
        // One-way, turned to the other side by another fill.
        (OrderSide::Sell, vec![row(0, "Sell", "5")], true),
        (OrderSide::Buy, vec![row(0, "Sell", "5")], false),
    ] {
        let hedged = rows.len() == 2;
        let h = largest_ten(if hedged { coherent_hedge() } else { ready() });
        let mut h = answered(h, close(OrderType::Market, side, 40.0), &PARTLY);
        h.advance(1_100.0);
        h.respond(READ, 200, &listed(&rows));
        h.advance(0.0);
        assert_eq!(
            matches!(h.result(7), Some(Ok(_))),
            closes,
            "{side:?} {rows:?}"
        );
    }
}

/// Bybit says that the side is flat, so no read is needed and no further batch is sent.
#[test]
fn a_flat_answer_after_an_accepted_lot_ends_the_close_at_once() {
    for text in [ZERO, SAME_SIDE] {
        for amount in [100.0, 250.0] {
            let mut rows = vec![Err((110017, text)); 10];
            rows[0] = Ok("a");
            rows[1] = Err((110017, COVERED));
            let order = close(OrderType::Market, OrderSide::Sell, amount);
            let mut h = answered(largest_ten(ready()), order, &rows);
            assert_eq!(done(&h, 7), ["a"], "{text} {amount}");
            h.advance(10_000.0);
            assert!(!h.has_request("/v5/order/create"), "{text} {amount}");
            assert!(!h.has_request(READ));
            assert_eq!(h.done.len(), 1);
        }
    }
}

/// A hedged market holds both sides at once, and other words are not Bybit's recorded text: only a
/// read proves either of them.
#[test]
fn a_text_that_does_not_prove_the_side_flat_is_read() {
    for (h, text) in [
        (coherent_hedge(), SAME_SIDE),
        (ready(), "position is zero"),
        (ready(), "the hedge position is zero"),
    ] {
        let rows = [Ok("a"), Err((110017, text))];
        let order = close(OrderType::Market, OrderSide::Sell, 20.0);
        let mut h = answered(largest_ten(h), order, &rows);
        assert!(h.result(7).is_none(), "{text}");
        h.advance(1_100.0);
        assert!(h.has_request(READ), "{text}");
    }
    let rows = [Ok("a"), Err((110017, ZERO))];
    let order = close(OrderType::Market, OrderSide::Sell, 20.0);
    let h = answered(largest_ten(coherent_hedge()), order, &rows);
    assert_eq!(done(&h, 7), ["a"]);
}

/// A batch whose every lot found nothing left adds no order to the report of a later unclear one.
#[test]
fn a_batch_that_placed_nothing_adds_no_order_to_the_report() {
    let mut rows = vec![Err((110017, COVERED)); 10];
    rows[0] = Ok("a");
    let order = close(OrderType::Market, OrderSide::Sell, 250.0);
    let mut h = answered(largest_ten(ready()), order, &rows);
    let batch = h.take("/v5/order/create-batch");
    h.reply(batch.id, 200, &answer(&[Err((110017, COVERED)); 10]));
    let batch = h.take("/v5/order/create-batch");
    h.event(Event::HttpFailed {
        request: batch.id,
        error: "connection lost",
    });
    assert_eq!(error(&h, 7).partial.unwrap().order_ids, ["a"]);
}

/// The third text can come while the position is open, so the rest of the order still goes out.
#[test]
fn a_covered_answer_keeps_sending_and_reads_only_after_the_last_batch() {
    for (last, closes) in [
        (vec![Ok("b"), Err((110017, COVERED))], true),
        (vec![Err((110017, COVERED)); 2], true),
        (vec![Err((110017, ZERO)); 2], true),
        (vec![Ok("b"), Err((110007, "ab not enough"))], false),
    ] {
        let mut rows = vec![Err((110017, COVERED)); 10];
        rows[0] = Ok("a");
        let order = close(OrderType::Market, OrderSide::Sell, 120.0);
        let mut h = answered(largest_ten(ready()), order, &rows);
        assert!(h.result(7).is_none());
        let batch = h.take("/v5/order/create-batch");
        assert_eq!(lots(&batch), 2);
        h.reply(batch.id, 200, &answer(&last));
        let read = last.contains(&Err((110017, COVERED)));
        assert_eq!(h.result(7).is_none(), read, "{last:?}");
        h.advance(1_100.0);
        assert_eq!(h.has_request(READ), read, "{last:?}");
        if read {
            h.respond(READ, 200, &listed(&[row(0, "", "0")]));
            h.advance(0.0);
        }
        assert_eq!(matches!(h.result(7), Some(Ok(_))), closes, "{last:?}");
        if closes {
            let placed = if last[0].is_ok() {
                vec!["a", "b"]
            } else {
                vec!["a"]
            };
            assert_eq!(done(&h, 7), placed);
        } else {
            for refused in ["Order 2: ab not enough", "Order 10: the reduce-only"] {
                assert!(
                    h.command_errors
                        .iter()
                        .any(|(_, text)| text.starts_with(refused))
                );
            }
        }
    }
}

/// Any other refusal, or nothing accepted before the first refusal, is no finished close.
#[test]
fn other_refusals_are_reported_as_today_without_a_read() {
    for rows in [
        vec![Ok("a"), Err((110017, ZERO)), Err((110007, "ab not enough"))],
        vec![
            Ok("a"),
            Err((110007, "ab not enough")),
            Err((110017, COVERED)),
        ],
        vec![Err((110017, ZERO)), Err((110017, ZERO))],
        vec![Err((110017, COVERED)), Err((110017, COVERED))],
        vec![Err((110017, ZERO)), Ok("a")],
        vec![Ok("a"), Err((110094, "below the minimum"))],
    ] {
        let today = as_reported_today(&rows);
        let order = close(OrderType::Market, OrderSide::Sell, rows.len() as f64 * 10.0);
        let mut h = answered(largest_ten(ready()), order, &rows);
        assert_eq!(
            serde_json::to_value(error(&h, 7)).unwrap(),
            today.0,
            "{rows:?}"
        );
        assert_eq!(said(&h), today.1, "{rows:?}");
        h.advance(2_000.0);
        assert!(!h.has_request(READ), "{rows:?}");
    }
}

/// Two batches, and the read shows the side open: both answers are reported as today.
#[test]
fn a_close_in_two_batches_that_is_not_done_is_reported_as_today() {
    for last in [
        vec![Ok("b"), Err((110017, COVERED))],
        vec![Err((110017, COVERED)); 2],
    ] {
        let mut rows = vec![Err((110017, COVERED)); 10];
        rows[0] = Ok("a");
        let mut reported = Vec::new();
        for kind in [OrderType::Limit, OrderType::Market] {
            let order = close(kind, OrderSide::Sell, 120.0);
            let mut h = answered(largest_ten(ready()), order, &rows);
            let batch = h.take("/v5/order/create-batch");
            h.reply(batch.id, 200, &answer(&last));
            if h.result(7).is_none() {
                h.advance(1_100.0);
                h.respond(READ, 200, &listed(&[row(0, "Buy", "3")]));
                h.advance(0.0);
            }
            reported.push((serde_json::to_value(error(&h, 7)).unwrap(), said(&h)));
        }
        assert_eq!(reported[1], reported[0], "{last:?}");
    }
}

/// With a reduce-only limit resting for the whole position, the live reply (2026-12-29) also listed
/// that order, which the lots resized: three accepted rows and two refused for four lots.
#[test]
fn a_resized_resting_order_in_the_reply_is_not_one_of_the_lots() {
    let mut h = largest_ten(ready());
    h.message(
        "/v5/private",
        &serde_json::json!({"topic": "order", "data": [{
            "category": "linear", "symbol": "BTCUSDT", "orderId": "resting", "orderLinkId": "",
            "side": "Sell", "orderType": "Limit", "orderStatus": "New", "price": "99000",
            "qty": "20", "leavesQty": "20", "cumExecQty": "0", "reduceOnly": true,
            "positionIdx": 0, "createdTime": "1000", "updatedTime": "1000"
        }]})
        .to_string(),
    );
    place(
        &mut h,
        7,
        vec![close(OrderType::Market, OrderSide::Sell, 40.0)],
    );
    let batch = h.take("/v5/order/create-batch");
    let mut rows = PARTLY.to_vec();
    rows.insert(0, Ok("resting"));
    h.reply(batch.id, 200, &answer(&rows));
    h.advance(1_100.0);
    h.respond(READ, 200, &listed(&[row(0, "", "0")]));
    h.advance(0.0);
    assert_eq!(done(&h, 7), ["a", "b"]);
}

/// A later batch is refused for another reason. Every lot is reported as today; the headline names
/// that reason, where any other split order names its first refusal.
#[test]
fn a_later_batch_refused_for_another_reason_is_named_and_keeps_every_lot() {
    for last in [
        vec![Ok("b"), Err((110007, "ab not enough"))],
        vec![Err((110007, "ab not enough")); 2],
    ] {
        let mut rows = vec![Err((110017, COVERED)); 10];
        rows[0] = Ok("a");
        let reported = [OrderType::Limit, OrderType::Market].map(|kind| {
            let order = close(kind, OrderSide::Sell, 120.0);
            let mut h = answered(largest_ten(ready()), order, &rows);
            let batch = h.take("/v5/order/create-batch");
            h.reply(batch.id, 200, &answer(&last));
            assert!(!h.unknown.contains(&7));
            h.advance(2_000.0);
            assert!(!h.has_request(READ));
            (error(&h, 7), said(&h))
        });
        let [(limit, limit_said), (market, market_said)] = reported;
        assert!(market.elements.is_some());
        assert_eq!(market.elements, limit.elements, "{last:?}");
        assert_eq!(market.outcome, limit.outcome, "{last:?}");
        assert_eq!(market_said, limit_said, "{last:?}");
        assert_eq!(market.venue_code.as_deref(), Some("110007"), "{last:?}");
        let ids = |error: &VenueError| {
            let mut ids = error.partial.as_ref().unwrap().order_ids.clone();
            ids.sort();
            ids
        };
        assert_eq!(ids(&market), ids(&limit), "{last:?}");
    }
}

/// The same rows with a failed HTTP status prove nothing.
#[test]
fn a_failed_http_answer_never_reads_as_a_finished_close() {
    for text in [ZERO, COVERED] {
        let mut h = largest_ten(ready());
        place(
            &mut h,
            7,
            vec![close(OrderType::Market, OrderSide::Sell, 20.0)],
        );
        let batch = h.take("/v5/order/create-batch");
        h.reply(batch.id, 500, &answer(&[Ok("a"), Err((110017, text))]));
        h.advance(2_000.0);
        assert!(h.unknown.contains(&7), "{text}: {:?}", h.done);
        assert!(!h.has_request(READ));
    }
}

/// An answer that proves nothing stays unknown, whatever an earlier batch said.
#[test]
fn an_unclear_later_batch_leaves_the_close_unknown() {
    let mut rows = vec![Err((110017, COVERED)); 10];
    rows[0] = Ok("a");
    let order = close(OrderType::Market, OrderSide::Sell, 120.0);
    let mut h = answered(largest_ten(ready()), order, &rows);
    let batch = h.take("/v5/order/create-batch");
    h.event(Event::HttpFailed {
        request: batch.id,
        error: "connection lost",
    });
    h.advance(2_000.0);
    assert!(h.unknown.contains(&7));
    assert!(!h.has_request(READ));
}

/// With a slippage limit each lot is its own order, and a refusal is the whole answer.
#[test]
fn lots_sent_one_by_one_are_read_the_same_way() {
    for (text, sent) in [(ZERO, 2), (COVERED, 3)] {
        let mut h = largest_ten(ready());
        let mut order = close(OrderType::Market, OrderSide::Sell, 30.0);
        order.max_slippage_pct = Some(1.0);
        place(&mut h, 7, vec![order]);
        for lot in 0..sent {
            let request = h.take("/v5/order/create");
            let reply = if lot == 0 {
                r#"{"retCode":0,"retMsg":"OK","result":{"orderId":"a","orderLinkId":""},"retExtInfo":{}}"#.to_owned()
            } else {
                serde_json::json!({"retCode": 110017, "retMsg": text, "result": {}, "retExtInfo": {}})
                    .to_string()
            };
            h.reply(request.id, 200, &reply);
        }
        if text == COVERED {
            assert!(h.result(7).is_none());
            h.advance(1_100.0);
            h.respond(READ, 200, &listed(&[row(0, "", "0")]));
            h.advance(0.0);
        }
        assert_eq!(done(&h, 7), ["a"]);
        h.advance(10_000.0);
        assert!(!h.has_request("/v5/order/create"), "{text}");
    }
}

/// `152.7 % 50.9` leaves a step in floating point; the order is exactly three of the largest.
#[test]
fn an_exact_multiple_of_a_fractional_largest_order_leaves_no_extra_lot() {
    let mut h = ready();
    let mut markets = h.engine.store().markets().to_vec();
    let btc = markets.iter_mut().find(|m| m.symbol == "BTCUSDT").unwrap();
    btc.limits.amount.max = 50.9;
    btc.precision.amount = 0.001;
    h.engine.store_mut().set_markets(markets);
    place(
        &mut h,
        7,
        vec![close(OrderType::Market, OrderSide::Sell, 152.7)],
    );
    let batch = h.take("/v5/order/create-batch");
    let body: serde_json::Value = serde_json::from_str(body(&batch)).unwrap();
    let sizes: Vec<&str> = body["request"]
        .as_array()
        .unwrap()
        .iter()
        .map(|lot| lot["qty"].as_str().unwrap())
        .collect();
    assert_eq!(sizes, ["50.9"; 3]);
}
