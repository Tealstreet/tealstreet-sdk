//! TEAL-226: Crypto.com documents an amend ack as "simply a confirmation of the
//! request", so the ack alone never moves the stored row: the order is read back by
//! id (`private/get-order-detail`, or `private/advanced/get-order-detail` for a
//! trigger order), and the row moves only if that read shows the requested price
//! and quantity.
mod support;
use safe_cex_engine::model::OrderStatus;
use safe_cex_engine::{Action, Command, Event, HttpRequest, Notice};
use support::*;

const ID: &str = "9007199254740993";

/// The limit order at venue time `updated`, as a frame or a read lists it.
fn order(price: &str, qty: &str, filled: &str, updated: u64) -> String {
    format!(
        r#"{{"order_id":"{ID}","client_oid":"caller","instrument_name":"BTCUSD-PERP","order_type":"LIMIT","side":"BUY","quantity":"{qty}","limit_price":"{price}","cumulative_quantity":"{filled}","status":"ACTIVE","time_in_force":"GOOD_TILL_CANCEL","update_time":{updated}}}"#
    )
}

fn stop(trigger: &str, updated: u64) -> String {
    format!(
        r#"{{"order_id":"77","instrument_name":"BTCUSD-PERP","order_type":"STOP_LOSS","side":"SELL","quantity":"1","ref_price":"{trigger}","cumulative_quantity":"0","status":"ACTIVE","exec_inst":["REDUCE_ONLY"],"update_time":{updated}}}"#
    )
}

fn detail(row: &str) -> String {
    format!(r#"{{"code":0,"result":{row}}}"#)
}

fn ready() -> Harness {
    let mut h = Harness::new();
    h.load();
    h.ws("user.order", &order("90", "1", "0", 1_000));
    h
}

/// Sends amend `command`, answers its ack, and returns the actions it left.
fn amend(h: &mut Harness, command: u32, id: &str, price: f64, amount: Option<f64>, ack: &str) {
    h.event(Event::Command(Command::AmendOrder {
        command,
        id: id.into(),
        price: Some(price),
        amount,
    }));
    let path = if id == ID {
        "private/amend-order"
    } else {
        "private/advanced/amend-order"
    };
    let r = h.http(path);
    h.respond(
        &r,
        &format!(r#"{{"code":0,"result":{{"client_oid":"caller","order_id":"{ack}"}}}}"#),
    );
    pace(h);
}

/// Fires the 20 ms pacing timer that settles the job.
fn pace(h: &mut Harness) {
    let i = h
        .actions
        .iter()
        .position(|a| matches!(a, Action::SetTimer { at_ms, .. } if *at_ms == h.now + 20.0))
        .expect("the pacing timer");
    let Action::SetTimer { timer, at_ms } = h.actions.remove(i) else {
        unreachable!()
    };
    h.now = at_ms;
    h.event(Event::TimerFired { timer });
}

fn done(h: &Harness, command: u32) -> bool {
    h.actions.iter().any(
        |a| matches!(a, Action::Notice(Notice::CommandDone { command: c, .. }) if *c == command),
    )
}

fn read_request(h: &mut Harness) -> Option<HttpRequest> {
    let i = h
        .actions
        .iter()
        .position(|a| matches!(a, Action::Http(r) if r.url.contains("get-order-detail")))?;
    match h.actions.remove(i) {
        Action::Http(r) => Some(r),
        _ => unreachable!(),
    }
}

fn census_asked(h: &Harness) -> bool {
    h.actions
        .iter()
        .any(|a| matches!(a, Action::Http(r) if r.url.contains("private/get-positions")))
}

/// (price, amount, filled, remaining, status)
fn shape(h: &Harness, id: &str) -> (f64, f64, f64, f64, OrderStatus) {
    let o = h.engine.store().order(id).expect("stored row");
    (o.price, o.amount, o.filled, o.remaining, o.status)
}

const OPEN: OrderStatus = OrderStatus::Open;

#[test]
fn the_ack_alone_moves_nothing_and_a_confirming_read_back_moves_the_row() {
    let mut h = ready();
    amend(&mut h, 1, ID, 95.0, Some(2.0), ID);
    assert!(done(&h, 1), "{:?}", h.actions);
    assert_eq!(shape(&h, ID), (90.0, 1.0, 0.0, 1.0, OPEN));
    let read = read_request(&mut h).expect("a read-back");
    assert!(
        read.url.ends_with("private/get-order-detail"),
        "{}",
        read.url
    );
    assert!(
        read.body.as_deref().unwrap().contains(ID),
        "{:?}",
        read.body
    );
    h.respond(&read, &detail(&order("95", "2", "0", 2_000)));
    assert_eq!(shape(&h, ID), (95.0, 2.0, 0.0, 2.0, OPEN));
}

#[test]
fn a_read_back_still_showing_the_old_price_or_quantity_leaves_the_row() {
    for row in [order("90", "2", "0", 1_500), order("95", "1", "0", 1_500)] {
        let mut h = ready();
        amend(&mut h, 1, ID, 95.0, Some(2.0), ID);
        let read = read_request(&mut h).expect("a read-back");
        h.respond(&read, &detail(&row));
        assert_eq!(shape(&h, ID), (90.0, 1.0, 0.0, 1.0, OPEN), "{row}");
        assert!(census_asked(&h), "{row}");
    }
}

#[test]
fn a_failed_or_empty_read_back_leaves_the_row_untouched() {
    for body in [
        r#"{"code":10001,"message":"SYS_ERROR"}"#.to_owned(),
        r#"{"code":0,"result":{}}"#.to_owned(),
        "not json".to_owned(),
    ] {
        let mut h = ready();
        amend(&mut h, 1, ID, 95.0, None, ID);
        assert!(done(&h, 1), "the command answers at the ack: {body}");
        let before = h.engine.store().order(ID).unwrap().clone();
        let read = read_request(&mut h).expect("a read-back");
        h.respond(&read, &body);
        assert_eq!(h.engine.store().order(ID), Some(&before), "{body}");
        assert!(census_asked(&h), "{body}");
    }
}

#[test]
fn a_read_back_of_an_ended_order_moves_nothing() {
    let mut h = ready();
    amend(&mut h, 1, ID, 95.0, None, ID);
    let read = read_request(&mut h).expect("a read-back");
    let ended = order("95", "1", "0", 2_000).replace("ACTIVE", "CANCELED");
    h.respond(&read, &detail(&ended));
    assert_eq!(shape(&h, ID), (90.0, 1.0, 0.0, 1.0, OPEN));
}

/// The docs say amend-order "performs cancel and then create behind the scene":
/// an ack naming another order proves nothing about this one.
#[test]
fn an_ack_naming_another_order_sends_no_read_back_and_asks_for_a_census() {
    let mut h = ready();
    amend(&mut h, 1, ID, 95.0, None, "42");
    assert!(read_request(&mut h).is_none(), "{:?}", h.actions);
    assert!(census_asked(&h), "{:?}", h.actions);
    assert_eq!(shape(&h, ID), (90.0, 1.0, 0.0, 1.0, OPEN));
}

#[test]
fn a_frame_showing_another_edit_before_the_read_back_is_not_overwritten() {
    let mut h = ready();
    amend(&mut h, 1, ID, 95.0, None, ID);
    h.ws("user.order", &order("97", "1", "0", 3_000));
    let read = read_request(&mut h).expect("a read-back");
    h.respond(&read, &detail(&order("95", "1", "0", 2_000)));
    assert_eq!(shape(&h, ID).0, 97.0);
}

#[test]
fn a_newer_frame_back_at_the_planned_value_is_not_overwritten() {
    let mut h = ready();
    amend(&mut h, 1, ID, 95.0, None, ID);
    h.ws("user.order", &order("90", "1", "0", 3_000));
    let read = read_request(&mut h).expect("a read-back");
    h.respond(&read, &detail(&order("95", "1", "0", 2_000)));
    assert_eq!(shape(&h, ID).0, 90.0);
}

#[test]
fn a_frame_older_than_the_read_back_cannot_move_the_row_back_but_keeps_its_fill() {
    let mut h = ready();
    amend(&mut h, 1, ID, 95.0, Some(2.0), ID);
    let read = read_request(&mut h).expect("a read-back");
    h.respond(&read, &detail(&order("95", "2", "0", 2_000)));
    h.ws("user.order", &order("90", "1", "0.4", 1_500));
    assert_eq!(shape(&h, ID), (95.0, 2.0, 0.4, 1.6, OPEN));
    h.ws("user.order", &order("93", "2", "0.4", 2_500));
    assert_eq!(shape(&h, ID).0, 93.0);
}

#[test]
fn a_read_back_the_stream_already_showed_still_fences_older_frames() {
    let mut h = ready();
    amend(&mut h, 1, ID, 95.0, None, ID);
    h.ws("user.order", &order("95", "1", "0", 1_800));
    let read = read_request(&mut h).expect("a read-back");
    h.respond(&read, &detail(&order("95", "1", "0", 2_000)));
    h.ws("user.order", &order("90", "1", "0", 1_900));
    assert_eq!(shape(&h, ID).0, 95.0);
}

#[test]
fn a_read_back_keeps_a_larger_fill_the_store_already_holds() {
    let mut h = ready();
    amend(&mut h, 1, ID, 95.0, None, ID);
    h.ws("user.order", &order("90", "1", "0.4", 1_500));
    let read = read_request(&mut h).expect("a read-back");
    h.respond(&read, &detail(&order("95", "1", "0", 2_000)));
    assert_eq!(shape(&h, ID), (95.0, 1.0, 0.4, 0.6, OPEN));
}

#[test]
fn a_proven_trigger_amend_reads_back_its_advanced_order() {
    let mut h = ready();
    h.ws("user.advance.order", &stop("80", 1_000));
    amend(&mut h, 1, "77", 82.0, None, "77");
    assert_eq!(shape(&h, "77").0, 80.0);
    let read = read_request(&mut h).expect("a read-back");
    assert!(
        read.url.ends_with("private/advanced/get-order-detail"),
        "{}",
        read.url
    );
    h.respond(&read, &detail(&stop("82", 2_000)));
    assert_eq!(shape(&h, "77").0, 82.0);
}

/// CodeRabbit on #4026: a census here could answer from a replica still at the
/// first edit. A read newer than every write the order took is the newest state.
#[test]
fn a_read_newer_than_every_write_applies_though_its_row_moved_since_planning() {
    let mut h = ready();
    amend(&mut h, 1, ID, 95.0, None, ID);
    let first = read_request(&mut h).expect("first read-back");
    amend(&mut h, 2, ID, 96.0, None, ID);
    let second = read_request(&mut h).expect("second read-back");
    h.respond(&first, &detail(&order("95", "1", "0", 2_000)));
    assert_eq!(shape(&h, ID).0, 95.0);
    h.respond(&second, &detail(&order("96", "1", "0", 3_000)));
    assert_eq!(shape(&h, ID).0, 96.0);
}

#[test]
fn a_read_the_stream_already_showed_still_takes_its_larger_fill() {
    let mut h = ready();
    amend(&mut h, 1, ID, 95.0, None, ID);
    h.ws("user.order", &order("95", "1", "0", 1_800));
    let read = read_request(&mut h).expect("a read-back");
    h.respond(&read, &detail(&order("95", "1", "0.4", 2_000)));
    assert_eq!(shape(&h, ID), (95.0, 1.0, 0.4, 0.6, OPEN));
}

#[test]
fn a_conflicting_frame_at_the_reads_own_time_keeps_the_row_and_owes_a_census() {
    let mut h = ready();
    amend(&mut h, 1, ID, 95.0, None, ID);
    let read = read_request(&mut h).expect("a read-back");
    h.respond(&read, &detail(&order("95", "1", "0", 2_000)));
    h.ws("user.order", &order("90", "1", "0.4", 2_000));
    assert_eq!(shape(&h, ID), (95.0, 1.0, 0.4, 0.6, OPEN));
    assert!(census_asked(&h), "{:?}", h.actions);
}

/// Answers the census chain (positions, balance, both order lists) with `rows`.
fn answer_census(h: &mut Harness, rows: &str) -> bool {
    h.reply("get-positions", EMPTY);
    h.reply("user-balance", BALANCE);
    let asked = h
        .actions
        .iter()
        .any(|a| matches!(a, Action::Http(r) if r.url.contains("private/get-open-orders")));
    if asked {
        h.reply(
            "private/get-open-orders",
            &format!(r#"{{"code":0,"result":{{"data":[{rows}]}}}}"#),
        );
        h.reply("advanced/get-open-orders", EMPTY);
    }
    asked
}

#[test]
fn a_failed_read_owes_an_order_census_even_off_its_usual_cycle() {
    let mut h = ready();
    amend(&mut h, 1, ID, 95.0, None, ID);
    let read = read_request(&mut h).expect("a read-back");
    h.respond(&read, r#"{"code":10001,"message":"SYS_ERROR"}"#);
    assert!(answer_census(&mut h, &order("95", "1", "0", 2_000)));
    assert_eq!(shape(&h, ID).0, 95.0);
}

#[test]
fn a_census_owed_while_one_is_out_still_reads_the_orders() {
    let mut h = ready();
    amend(&mut h, 1, ID, 95.0, None, ID);
    let first = read_request(&mut h).expect("first read-back");
    amend(&mut h, 2, ID, 96.0, None, ID);
    let second = read_request(&mut h).expect("second read-back");
    // The first failure starts a census; the second lands while it is out.
    h.respond(&first, r#"{"code":10001,"message":"SYS_ERROR"}"#);
    h.respond(&second, r#"{"code":10001,"message":"SYS_ERROR"}"#);
    assert!(answer_census(&mut h, &order("96", "1", "0", 3_000)));
    assert_eq!(shape(&h, ID).0, 96.0);
}

#[test]
fn a_stale_census_row_keeps_the_proven_row_but_advances_its_fill() {
    let mut h = ready();
    amend(&mut h, 1, ID, 95.0, None, ID);
    let read = read_request(&mut h).expect("a read-back");
    h.respond(&read, &detail(&order("95", "1", "0", 2_000)));
    amend(&mut h, 2, ID, 96.0, None, ID);
    let failed = read_request(&mut h).expect("second read-back");
    h.respond(&failed, r#"{"code":10001,"message":"SYS_ERROR"}"#);
    assert!(answer_census(&mut h, &order("90", "1", "0.4", 1_500)));
    assert_eq!(shape(&h, ID), (95.0, 1.0, 0.4, 0.6, OPEN));
}

#[test]
fn a_census_row_at_the_proofs_own_time_settles_the_row_without_another_read() {
    let mut h = ready();
    amend(&mut h, 1, ID, 95.0, None, ID);
    let read = read_request(&mut h).expect("a read-back");
    h.respond(&read, &detail(&order("95", "1", "0", 2_000)));
    amend(&mut h, 2, ID, 96.0, None, ID);
    let failed = read_request(&mut h).expect("second read-back");
    h.respond(&failed, r#"{"code":10001,"message":"SYS_ERROR"}"#);
    // Issued after the proof, the census is the later state at that millisecond.
    assert!(answer_census(&mut h, &order("90", "1", "0", 2_000)));
    assert_eq!(shape(&h, ID).0, 90.0);
    assert!(!census_asked(&h), "{:?}", h.actions);
}

#[test]
fn a_venue_time_far_ahead_of_the_clock_never_freezes_the_row() {
    let mut h = ready();
    let ahead = h.now as u64 + 86_400_000;
    h.ws("user.order", &order("90", "1", "0", ahead));
    h.ws("user.order", &order("93", "1", "0", 2_000));
    assert_eq!(shape(&h, ID).0, 93.0);
}

#[test]
fn a_read_back_older_than_the_stored_row_still_takes_its_fill() {
    let mut h = ready();
    amend(&mut h, 1, ID, 95.0, None, ID);
    h.ws("user.order", &order("95", "1", "0", 3_000));
    let read = read_request(&mut h).expect("a read-back");
    h.respond(&read, &detail(&order("95", "1", "0.4", 2_000)));
    assert_eq!(shape(&h, ID), (95.0, 1.0, 0.4, 0.6, OPEN));
}

#[test]
fn a_census_settles_an_update_in_the_same_venue_millisecond() {
    let mut h = ready();
    // A later venue update in the same millisecond cannot be ordered: a census.
    h.ws("user.order", &order("91", "1", "0", 1_000));
    assert_eq!(shape(&h, ID).0, 90.0);
    assert!(answer_census(&mut h, &order("91", "1", "0", 1_000)));
    assert_eq!(shape(&h, ID).0, 91.0);
    assert!(!census_asked(&h), "{:?}", h.actions);
}
