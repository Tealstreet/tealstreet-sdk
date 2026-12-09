//! TEAL-226: Crypto.com documents an amend ack as "simply a confirmation of the
//! request", so the ack answers the command and moves no row: the burst it ends gets
//! a census 250 ms after its last ack, and one confirming census 2 s after it, past
//! a replica that lagged the first.
mod support;
use safe_cex_engine::model::OrderStatus;
use safe_cex_engine::{Action, Command, Event, Notice, TimerId};
use support::*;

const ID: &str = "9007199254740993";

/// The limit order at venue time `updated`, as a frame or a census lists it.
fn order(price: &str, updated: u64) -> String {
    format!(
        r#"{{"order_id":"{ID}","client_oid":"caller","instrument_name":"BTCUSD-PERP","order_type":"LIMIT","side":"BUY","quantity":"1","limit_price":"{price}","cumulative_quantity":"0","status":"ACTIVE","time_in_force":"GOOD_TILL_CANCEL","update_time":{updated}}}"#
    )
}

fn ready() -> Harness {
    let mut h = Harness::new();
    h.load();
    h.ws("user.order", &order("90", 1_000));
    h
}

/// Sends amend `command` to `price`, answers its ack, and returns the ack time.
fn amend(h: &mut Harness, command: u32, price: f64) -> f64 {
    h.event(Event::Command(Command::AmendOrder {
        command,
        id: ID.into(),
        price: Some(price),
        amount: None,
    }));
    let r = h.http("private/amend-order");
    h.respond(
        &r,
        &format!(r#"{{"code":0,"result":{{"client_oid":"caller","order_id":"{ID}"}}}}"#),
    );
    let acked = h.now;
    pace(h);
    acked
}

/// Fires the 20 ms pacing timer that settles the job.
fn pace(h: &mut Harness) {
    let timer = timer_at(h, h.now + 20.0);
    fire(h, timer);
}

/// The timer still armed for `at_ms`.
fn timer_at(h: &Harness, at_ms: f64) -> TimerId {
    h.actions
        .iter()
        .find_map(|a| match a {
            Action::SetTimer { timer, at_ms: at } if *at == at_ms => Some(*timer),
            _ => None,
        })
        .unwrap_or_else(|| panic!("a timer at {at_ms}: {:?}", h.actions))
}

fn fire(h: &mut Harness, timer: TimerId) {
    let i = h
        .actions
        .iter()
        .position(|a| matches!(a, Action::SetTimer { timer: t, .. } if *t == timer))
        .expect("an armed timer");
    let Action::SetTimer { at_ms, .. } = h.actions.remove(i) else {
        unreachable!()
    };
    h.now = h.now.max(at_ms);
    h.event(Event::TimerFired { timer });
}

fn fire_at(h: &mut Harness, at_ms: f64) {
    let timer = timer_at(h, at_ms);
    fire(h, timer);
}

fn census_out(h: &Harness) -> bool {
    h.actions
        .iter()
        .any(|a| matches!(a, Action::Http(r) if r.url.contains("private/get-positions")))
}

/// Answers a census whose open-order list shows `orders`.
fn census(h: &mut Harness, orders: &str) {
    h.reply("get-positions", EMPTY);
    h.reply("user-balance", BALANCE);
    h.reply(
        "private/get-open-orders",
        &format!(r#"{{"code":0,"result":{{"data":[{orders}]}}}}"#),
    );
    h.reply("advanced/get-open-orders", EMPTY);
}

fn done(h: &Harness, command: u32) -> bool {
    h.actions.iter().any(
        |a| matches!(a, Action::Notice(Notice::CommandDone { command: c, .. }) if *c == command),
    )
}

fn price(h: &Harness) -> f64 {
    h.engine.store().order(ID).expect("stored row").price
}

#[test]
fn an_amend_ack_answers_the_command_but_never_moves_the_row() {
    let mut h = ready();
    amend(&mut h, 1, 95.0);
    assert!(done(&h, 1), "{:?}", h.actions);
    assert!(!census_out(&h), "no read at the ack: {:?}", h.actions);
    let o = h.engine.store().order(ID).unwrap();
    assert_eq!((o.price, o.status), (90.0, OrderStatus::Open));
}

#[test]
fn the_census_an_amend_asks_for_lands_the_row() {
    let mut h = ready();
    let acked = amend(&mut h, 1, 95.0);
    fire_at(&mut h, acked + 250.0);
    assert!(census_out(&h), "a census at 250 ms: {:?}", h.actions);
    census(&mut h, &order("95", 2_000));
    assert_eq!(price(&h), 95.0);
}

#[test]
fn the_confirming_census_lands_an_edit_a_lagging_one_still_missed() {
    let mut h = ready();
    let acked = amend(&mut h, 1, 95.0);
    let confirm = timer_at(&h, acked + 2_000.0);
    fire_at(&mut h, acked + 250.0);
    census(&mut h, &order("90", 1_000));
    assert_eq!(price(&h), 90.0, "the lagging census");
    fire(&mut h, confirm);
    assert!(census_out(&h), "a confirming census at 2 s");
    census(&mut h, &order("95", 2_000));
    assert_eq!(price(&h), 95.0);
}

#[test]
fn an_amend_burst_costs_at_most_two_censuses() {
    let mut h = ready();
    let first = amend(&mut h, 1, 95.0);
    let stale = [first + 250.0, first + 2_000.0];
    h.now += 50.0;
    let last = amend(&mut h, 2, 96.0);
    assert!(done(&h, 2));
    for at in stale {
        assert!(
            !h.actions
                .iter()
                .any(|a| matches!(a, Action::SetTimer { at_ms, .. } if *at_ms == at)),
            "the first ack's census at {at} is cleared"
        );
    }
    let mut reads = 0;
    for at in [last + 250.0, last + 2_000.0] {
        fire_at(&mut h, at);
        reads += usize::from(census_out(&h));
        census(&mut h, &order("96", 2_000));
    }
    assert_eq!(reads, 2);
    assert_eq!(price(&h), 96.0);
}

#[test]
fn a_census_running_at_the_timer_owes_one_after_it() {
    let mut h = ready();
    let acked = amend(&mut h, 1, 95.0);
    let confirm = timer_at(&h, acked + 2_000.0);
    fire_at(&mut h, acked + 250.0);
    h.reply("get-positions", EMPTY);
    h.reply("user-balance", BALANCE);
    // The open-order leg is out when the confirming census falls due.
    fire(&mut h, confirm);
    h.reply(
        "private/get-open-orders",
        &format!(
            r#"{{"code":0,"result":{{"data":[{}]}}}}"#,
            order("90", 1_000)
        ),
    );
    h.reply("advanced/get-open-orders", EMPTY);
    assert!(census_out(&h), "a census follows the running one");
    census(&mut h, &order("95", 2_000));
    assert_eq!(price(&h), 95.0);
}
