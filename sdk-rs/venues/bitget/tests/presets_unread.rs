//! Bitget's open-orders list names an entry's attached stop loss and take profit. A private
//! message that leaves them out says nothing: a classic edit, or a cancel of only one of them,
//! first reads the entry from the list. Not known is never "none".
mod support;
use safe_cex_engine::model::*;
use safe_cex_engine::{Command, HttpRequest, Method, Outcome};
use serde_json::{Value, json};
use support::*;

const UNREAD: &str = "Bitget hasn’t confirmed this order’s stop loss and take profit yet, so it wasn’t changed. Try again in a moment.";
const LIST: &str = "/orders-pending?symbol=BTCUSDT";

fn row(presets: Value) -> Value {
    let mut row = json!({
        "orderId":"7","symbol":"BTCUSDT","size":"2","baseVolume":"0","price":"90",
        "side":"buy","orderType":"limit","status":"live"
    });
    for (key, value) in presets.as_object().unwrap() {
        row[key] = value.clone();
    }
    row
}

fn stream(h: &mut Harness, presets: Value) {
    h.private_message(&json!({"arg":{"channel":"orders"},"data":[row(presets)]}).to_string());
}

fn streamed(presets: Value) -> Harness {
    let mut h = Harness::classic();
    stream(&mut h, presets);
    h.requests.clear();
    h
}

fn amend(h: &mut Harness, command: u32, id: &str) {
    h.command(Command::AmendOrder {
        command,
        id: id.into(),
        price: Some(95.0),
        amount: None,
    });
}

fn listed(h: &mut Harness, read: &HttpRequest, rows: Vec<Value>) {
    let body = json!({"code":"00000","data":{"entrustedList":rows,"endId":""}});
    h.reply(read.id, 200, &body.to_string());
}

fn wrote_nothing(h: &Harness) {
    assert!(!h.requests.iter().any(|r| r.method == Method::Post));
}

fn refused(h: &Harness, command: u32) {
    wrote_nothing(h);
    let (_, result) = h.done.iter().find(|(id, _)| *id == command).expect("done");
    assert!(result.as_ref().unwrap_err().contains(UNREAD), "{result:?}");
    assert_eq!(h.failures.last().unwrap().outcome, Some(Outcome::NotSent));
    let order = h.engine.store().order("7").unwrap();
    assert_eq!((order.status, order.price), (OrderStatus::Open, 90.0));
}

#[test]
fn an_edit_reads_the_entry_first_and_then_keeps_its_stop() {
    let mut h = streamed(json!({}));
    amend(&mut h, 1, "7");
    wrote_nothing(&h);
    let read = h.take(LIST);
    assert!(read.url.contains("orderId=7"), "{}", read.url);
    assert_eq!((read.method, read.timeout_ms), (Method::Get, Some(2_000)));
    listed(
        &mut h,
        &read,
        vec![row(
            json!({"presetStopLossPrice":"80","presetStopSurplusPrice":"120"}),
        )],
    );
    let store = h.engine.store();
    assert_eq!(store.order("7").unwrap().stop_loss, Some(80.0));
    assert_eq!(store.order("7__stop_loss").unwrap().price, 80.0);
    assert_eq!(store.order("7__take_profit").unwrap().price, 120.0);

    // Known now: the edit goes out as one for an entry with both, and the next needs no read.
    let modify = h.take("/modify-order");
    h.reply(
        modify.id,
        200,
        r#"{"code":"40017","msg":"refused","data":null}"#,
    );
    h.requests.clear();
    amend(&mut h, 2, "7");
    h.take("/modify-order");
}

#[test]
fn an_entry_the_list_shows_without_any_is_edited() {
    let mut h = streamed(json!({}));
    amend(&mut h, 1, "7");
    let read = h.take(LIST);
    listed(&mut h, &read, vec![row(json!({}))]);
    h.take("/modify-order");
}

#[test]
fn a_message_that_names_both_needs_no_read() {
    for presets in [
        json!({"presetStopLossPrice":"","presetStopSurplusPrice":""}),
        json!({"presetStopLossPrice":"80","presetStopSurplusPrice":""}),
    ] {
        let mut h = streamed(presets);
        amend(&mut h, 1, "7");
        h.take("/modify-order");
    }
}

#[test]
fn one_side_left_out_is_not_known_either() {
    let mut h = streamed(json!({"presetStopLossPrice":"80"}));
    amend(&mut h, 1, "7");
    wrote_nothing(&h);
    h.take(LIST);
}

#[test]
fn a_later_message_that_leaves_out_a_known_stop_does_not_take_it_away() {
    let mut h = streamed(json!({"presetStopLossPrice":"80","presetStopSurplusPrice":""}));
    stream(&mut h, json!({}));
    h.requests.clear();
    amend(&mut h, 1, "7");
    wrote_nothing(&h);
    h.take(LIST);
}

#[test]
fn a_read_that_proves_nothing_changes_nothing() {
    let other = {
        let mut row = row(json!({}));
        row["orderId"] = json!("8");
        row
    };
    for (status, body) in [
        (503, String::new()),
        (200, "{}".into()),
        (
            200,
            r#"{"code":"40010","msg":"timeout","data":null}"#.into(),
        ),
        (
            200,
            r#"{"code":"00000","data":{"entrustedList":[]}}"#.into(),
        ),
        (
            200,
            json!({"code":"00000","data":{"entrustedList":[other]}}).to_string(),
        ),
    ] {
        let mut h = streamed(json!({}));
        amend(&mut h, 1, "7");
        let read = h.take(LIST);
        h.reply(read.id, status, &body);
        refused(&h, 1);
        h.requests.clear();
        amend(&mut h, 2, "7");
        h.take(LIST);
    }
}

#[test]
fn a_cancel_of_one_side_reads_the_other_before_it_names_it() {
    let mut h = streamed(json!({"presetStopLossPrice":"80","presetStopSurplusPrice":"120"}));
    // The stream's next message leaves both out; the legs are still listed.
    stream(&mut h, json!({}));
    h.requests.clear();
    h.command(Command::CancelOrders {
        command: 1,
        ids: vec!["7__stop_loss".into()],
    });
    wrote_nothing(&h);
    let read = h.take(LIST);
    listed(
        &mut h,
        &read,
        vec![row(
            json!({"presetStopLossPrice":"80","presetStopSurplusPrice":"120"}),
        )],
    );
    let modify = h.take("/modify-order");
    let body: Value = serde_json::from_str(modify.body.as_deref().unwrap()).unwrap();
    assert_eq!(body["newPresetStopLossPrice"], "0");
    assert_eq!(body["newPresetStopSurplusPrice"], "120");
}

#[test]
fn a_cancel_of_the_entry_needs_no_read() {
    let mut h = streamed(json!({}));
    h.command(Command::CancelOrders {
        command: 1,
        ids: vec!["7".into()],
    });
    h.take("/batch-cancel-orders");
}

#[test]
fn a_page_learns_from_its_source_which_entries_to_read() {
    for (presets, reads) in [
        (json!({}), true),
        (
            json!({"presetStopLossPrice":"","presetStopSurplusPrice":""}),
            false,
        ),
    ] {
        let mut source = streamed(presets);
        let mut page = Harness::started_configure(
            FixtureOptions {
                key: Some("key".into()),
                secret: Some("secret".into()),
                passphrase: Some("pass".into()),
                ..FixtureOptions::default()
            },
            false,
            |engine| engine.set_frame_fed().unwrap(),
        );
        page.respond("/contracts", 200, CONTRACTS);
        let frame = source.engine.snapshot_frame(source.now).to_vec();
        page.engine.apply_frame(page.now, &frame, true).unwrap();
        page.collect();
        amend(&mut page, 1, "7");
        if reads {
            wrote_nothing(&page);
            page.take(LIST);
        } else {
            page.take("/modify-order");
        }
    }
}

#[test]
fn our_own_entry_with_neither_is_known_whichever_comes_first() {
    for row_first in [false, true] {
        let mut h = Harness::classic();
        h.requests.clear();
        let order: PlaceOrderOpts = serde_json::from_str(
            r#"{"symbol":"BTCUSDT","type":"limit","side":"buy","amount":2,"price":90,"clientOrderId":"mine"}"#,
        )
        .unwrap();
        h.command(Command::PlaceOrders {
            command: 1,
            orders: vec![order],
        });
        let sent = h.take("/batch-place-order");
        if row_first {
            stream(&mut h, json!({"clientOid":"mine"}));
        }
        h.reply(
            sent.id,
            200,
            r#"{"code":"00000","data":{"successList":[{"orderId":"7","clientOid":"mine"}],"failureList":[]}}"#,
        );
        if !row_first {
            stream(&mut h, json!({"clientOid":"mine"}));
        }
        amend(&mut h, 2, "7");
        let modify = h.take("/modify-order");
        // So is the order its edit leaves.
        h.reply(modify.id, 200, r#"{"code":"00000","data":{"orderId":"8"}}"#);
        h.private_message(
            r#"{"arg":{"channel":"orders"},"data":[{"orderId":"8","symbol":"BTCUSDT","size":"2","baseVolume":"0","price":"95","side":"buy","orderType":"limit","status":"live"}]}"#,
        );
        amend(&mut h, 3, "8");
        let modify = h.take("/modify-order");
        h.reply(
            modify.id,
            200,
            r#"{"code":"40017","msg":"refused","data":null}"#,
        );
        // Only its first message is ours: the next one is about a change.
        h.private_message(
            r#"{"arg":{"channel":"orders"},"data":[{"orderId":"8","symbol":"BTCUSDT","size":"2","baseVolume":"0","price":"95","side":"buy","orderType":"limit","status":"live"}]}"#,
        );
        h.requests.clear();
        amend(&mut h, 4, "8");
        wrote_nothing(&h);
        h.take(LIST);
    }
}

/// The message may be about a stop just added on Bitget's own app.
#[test]
fn known_to_have_none_is_not_known_after_a_message_that_leaves_them_out() {
    let none = json!({"presetStopLossPrice":"","presetStopSurplusPrice":""});
    for listed_first in [false, true] {
        let mut h = Harness::classic();
        if listed_first {
            // OPEN_ORDER "1" came from the list, which shows neither.
            h.requests.clear();
            h.private_message(
                &json!({"arg":{"channel":"orders"},"data":[{
                    "orderId":"1","symbol":"BTCUSDT","size":"2","baseVolume":"0","price":"90",
                    "side":"buy","orderType":"limit","status":"live","clientOid":"caller"
                }]})
                .to_string(),
            );
            amend(&mut h, 1, "1");
            wrote_nothing(&h);
            h.take(LIST);
            continue;
        }
        stream(&mut h, none.clone());
        stream(&mut h, json!({}));
        h.requests.clear();
        amend(&mut h, 1, "7");
        wrote_nothing(&h);
        let read = h.take(LIST);
        listed(
            &mut h,
            &read,
            vec![row(
                json!({"presetStopLossPrice":"80","presetStopSurplusPrice":""}),
            )],
        );
        assert_eq!(h.engine.store().order("7").unwrap().stop_loss, Some(80.0));
        h.take("/modify-order");
    }
}

/// A fill is reason enough for a message, so it says nothing new of an entry without any.
#[test]
fn a_fill_of_an_entry_known_to_have_none_needs_no_read() {
    let none = json!({"presetStopLossPrice":"","presetStopSurplusPrice":""});
    for (known, reads) in [
        (none, false),
        (
            json!({"presetStopLossPrice":"80","presetStopSurplusPrice":""}),
            true,
        ),
    ] {
        let mut h = streamed(known);
        stream(
            &mut h,
            json!({"baseVolume":"1","status":"partially_filled"}),
        );
        h.requests.clear();
        amend(&mut h, 1, "7");
        assert_eq!(h.requests.iter().any(|r| r.url.contains(LIST)), reads);
    }
}

/// The fill and the change can come in one message: one side shown, the other left out.
#[test]
fn a_fill_or_a_first_message_that_shows_one_side_is_read_too() {
    for side in ["presetStopLossPrice", "presetStopSurplusPrice"] {
        let mut h = streamed(json!({"presetStopLossPrice":"","presetStopSurplusPrice":""}));
        let price = if side == "presetStopLossPrice" {
            "80"
        } else {
            "120"
        };
        let mut message = json!({"baseVolume":"1","status":"partially_filled"});
        message[side] = json!(price);
        stream(&mut h, message);
        h.requests.clear();
        amend(&mut h, 1, "7");
        wrote_nothing(&h);
        h.take(LIST);

        let mut h = Harness::classic();
        h.requests.clear();
        let order: PlaceOrderOpts = serde_json::from_str(
            r#"{"symbol":"BTCUSDT","type":"limit","side":"buy","amount":2,"price":90,"clientOrderId":"mine"}"#,
        )
        .unwrap();
        h.command(Command::PlaceOrders {
            command: 1,
            orders: vec![order],
        });
        let sent = h.take("/batch-place-order");
        h.reply(
            sent.id,
            200,
            r#"{"code":"00000","data":{"successList":[{"orderId":"7","clientOid":"mine"}],"failureList":[]}}"#,
        );
        let mut message = json!({"clientOid":"mine"});
        message[side] = json!(price);
        stream(&mut h, message);
        h.requests.clear();
        amend(&mut h, 2, "7");
        wrote_nothing(&h);
        h.take(LIST);
    }
}

/// A read without an answer holds back only the leg that needs it, and is not repeated.
#[test]
fn a_failed_read_leaves_the_other_cancels_alone() {
    let mut h = streamed(json!({"presetStopLossPrice":"80","presetStopSurplusPrice":"120"}));
    stream(&mut h, json!({}));
    h.requests.clear();
    h.command(Command::CancelOrders {
        command: 1,
        ids: vec!["7__stop_loss".into(), "1".into()],
    });
    for _ in 0..4 {
        if let Some(at) = h.requests.iter().position(|r| r.url.contains(LIST)) {
            let read = h.requests.remove(at);
            h.event(safe_cex_engine::Event::HttpFailed {
                request: read.id,
                error: "timeout",
            });
            assert!(!h.requests.iter().any(|r| r.url.contains(LIST)));
        } else if h.requests.iter().any(|r| r.url.contains("/batch-cancel")) {
            let cancel = h.take("/batch-cancel-orders");
            assert!(cancel.body.as_deref().unwrap().contains(r#""orderId":"1""#));
            h.reply(
                cancel.id,
                200,
                r#"{"code":"00000","data":{"successList":[{"orderId":"1"}],"failureList":[]}}"#,
            );
        }
    }
    let status = |id: &str| h.engine.store().order(id).map(|order| order.status);
    assert_eq!(status("7__stop_loss"), Some(OrderStatus::Open));
    assert!(status("1").is_none_or(|status| status == OrderStatus::Canceled));
    let (_, result) = h.done.iter().find(|(id, _)| *id == 1).expect("done");
    let error = result.as_ref().unwrap_err();
    assert!(
        error.contains("The stop-loss on order 7 wasn’t cancelled"),
        "{error}"
    );
}
