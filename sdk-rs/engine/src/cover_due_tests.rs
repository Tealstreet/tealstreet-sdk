use super::*;
use crate::model::OrderExtra;

fn order(id: &str, kind: OrderType, side: OrderSide, price: f64, amount: f64) -> Order {
    Order {
        id: id.into(),
        parent_id: None,
        status: OrderStatus::Open,
        symbol: "AUSDT".into(),
        kind,
        side,
        price,
        amount,
        filled: 0.0,
        remaining: amount,
        reduce_only: kind != OrderType::Limit,
        close: None,
        client_order_id: None,
        time_in_force: None,
        last_update: 0.0,
        trigger_type: None,
        take_profit: None,
        stop_loss: None,
        extra: None::<OrderExtra>,
    }
}
fn entry(filled: f64) -> Order {
    let mut entry = order("1", OrderType::Limit, OrderSide::Buy, 100.0, 10.0);
    (entry.filled, entry.remaining) = (filled, 10.0 - filled);
    entry
}
fn leg() -> Order {
    let mut leg = order("2", OrderType::StopLoss, OrderSide::Sell, 90.0, 10.0);
    leg.parent_id = Some("1".into());
    leg
}
fn whole(price: f64) -> Order {
    order("3", OrderType::StopLoss, OrderSide::Sell, price, 0.0)
}
fn ours() -> Order {
    let mut ours = order("4", OrderType::StopLoss, OrderSide::Sell, 90.0, 4.0);
    ours.client_order_id = Some(format!("0xabcdef01{}", crate::cover::mark("1")));
    ours
}
fn book(orders: Vec<Order>) -> Store {
    let mut store = Store::default();
    store.set_orders(orders);
    store
}
#[derive(serde::Deserialize)]
struct Answer {
    due: Vec<Asked>,
    next: Option<f64>,
}
#[derive(serde::Deserialize)]
struct Asked {
    id: String,
    again: bool,
}
/// The IDs due, whether each is a retry, and when to ask again.
fn ask(due: &mut CoverDue, store: &Store, now: f64) -> (Vec<(String, bool)>, Option<f64>) {
    let answer: Answer = serde_json::from_str(&due.answer(store, now)).unwrap();
    let parts = answer.due.into_iter().map(|part| (part.id, part.again));
    (parts.collect(), answer.next)
}
fn one(again: bool) -> Vec<(String, bool)> {
    vec![("1".to_owned(), again)]
}
fn failed(outcome: Outcome) -> VenueError {
    VenueError::new("no").outcome(outcome)
}

#[test]
fn a_stop_of_ours_is_watched_until_it_is_gone_however_long_its_entry_has_ended() {
    let (mut due, mut store) = (CoverDue::default(), book(vec![entry(4.0), leg()]));
    assert!(!due.watches(&store, 0.0), "control: nobody asked yet");
    ask(&mut due, &store, 0.0);
    assert!(due.watches(&store, 0.0));
    store.set_orders(vec![ours()]);
    ask(&mut due, &store, 1_000.0);
    assert!(due.watches(&store, 100.0 * LATE_MS), "only the stop rests");
    store.set_orders(vec![]);
    assert!(
        due.watches(&store, LATE_MS),
        "one may still turn up, or is being put back"
    );
    assert!(!due.watches(&store, 2_000.0 + LATE_MS));
}

#[test]
fn a_filled_part_is_due_a_second_after_its_fill_and_once_per_fill() {
    let (mut due, mut store) = (CoverDue::default(), book(vec![entry(0.0), leg()]));
    assert_eq!(ask(&mut due, &store, 0.0), (vec![], None));
    store.set_orders(vec![entry(4.0), leg()]);
    assert_eq!(ask(&mut due, &store, 100.0), (vec![], Some(1_100.0)));
    // A further fill does not put it off.
    store.set_orders(vec![entry(5.0), leg()]);
    assert_eq!(ask(&mut due, &store, 900.0), (vec![], Some(1_100.0)));
    assert_eq!(ask(&mut due, &store, 1_100.0), (one(false), None));
    due.asked(7, "1");
    assert_eq!(ask(&mut due, &store, 1_200.0), (vec![], None));
    due.finished(7, None, 1_300.0);
    assert_eq!(ask(&mut due, &store, 60_000.0), (vec![], None));
    store.set_orders(vec![entry(6.0), leg()]);
    assert_eq!(ask(&mut due, &store, 70_000.0), (vec![], Some(71_000.0)));
}

#[test]
fn a_whole_stop_as_near_covers_it_until_it_goes() {
    let mut due = CoverDue::default();
    let mut store = book(vec![entry(4.0), leg(), whole(90.0)]);
    assert_eq!(ask(&mut due, &store, 0.0), (vec![], None));
    store.set_orders(vec![entry(4.0), leg()]);
    assert_eq!(ask(&mut due, &store, 5_000.0), (vec![], Some(6_000.0)));
    // Placed within the wait: nothing is asked for.
    store.set_orders(vec![entry(4.0), leg(), whole(95.0)]);
    assert_eq!(ask(&mut due, &store, 6_000.0), (vec![], None));
    // One further away does not cover it.
    store.set_orders(vec![entry(4.0), leg(), whole(80.0)]);
    assert_eq!(ask(&mut due, &store, 7_000.0), (vec![], Some(8_000.0)));
}

#[test]
fn an_entry_whose_separate_stop_is_gone_is_looked_at_again_once() {
    let (mut due, mut store) = (CoverDue::default(), book(vec![entry(4.0), leg()]));
    ask(&mut due, &store, 0.0);
    assert_eq!(ask(&mut due, &store, 1_000.0), (one(false), None));
    due.asked(7, "1");
    store.set_orders(vec![entry(4.0), leg(), ours()]);
    due.finished(7, None, 1_100.0);
    assert_eq!(ask(&mut due, &store, 5_000.0), (vec![], None));
    store.set_orders(vec![entry(4.0), leg()]);
    assert_eq!(ask(&mut due, &store, 9_000.0), (vec![], Some(10_000.0)));
    assert_eq!(ask(&mut due, &store, 10_000.0), (one(false), None));
    due.asked(8, "1");
    due.finished(8, None, 10_100.0);
    assert_eq!(ask(&mut due, &store, 60_000.0), (vec![], None));
}

#[test]
fn an_out_of_date_list_proves_nothing() {
    let mut due = CoverDue::default();
    let mut store = book(vec![entry(4.0), leg()]);
    ask(&mut due, &store, 0.0);
    store.mark_orders_stale(500.0);
    assert!(store.loaded().orders_stale);
    assert_eq!(ask(&mut due, &store, 1_000.0), (vec![], Some(2_000.0)));
    assert_eq!(
        ask(&mut CoverDue::default(), &Store::default(), 0.0).0,
        vec![]
    );
    store.set_orders(vec![entry(4.0), leg()]);
    assert_eq!(ask(&mut due, &store, 2_000.0), (one(false), None));
}

#[test]
fn a_refused_or_unknown_one_waits_longer_each_time() {
    let (mut due, store) = (CoverDue::default(), book(vec![entry(4.0), leg()]));
    ask(&mut due, &store, 0.0);
    due.asked(1, "1");
    due.finished(1, Some(&failed(Outcome::Rejected)), 1_000.0);
    assert_eq!(ask(&mut due, &store, 1_000.0), (vec![], Some(6_000.0)));
    assert_eq!(ask(&mut due, &store, 6_000.0), (one(true), None));
    due.asked(2, "1");
    due.finished(2, Some(&failed(Outcome::NotSent)), 6_000.0);
    assert_eq!(ask(&mut due, &store, 6_000.0), (vec![], Some(16_000.0)));
    due.asked(3, "1");
    due.finished(3, Some(&failed(Outcome::Unknown)), 16_000.0);
    assert_eq!(ask(&mut due, &store, 16_000.0), (vec![], Some(36_000.0)));
    assert_eq!(ask(&mut due, &store, 36_000.0), (one(true), None));
    // An error that does not say what happened counts as unknown.
    let (mut due, store) = (CoverDue::default(), book(vec![entry(4.0), leg()]));
    ask(&mut due, &store, 0.0);
    due.asked(1, "1");
    due.finished(1, Some(&VenueError::new("no")), 1_000.0);
    assert_eq!(ask(&mut due, &store, 1_000.0), (vec![], Some(6_000.0)));
}

#[test]
fn an_ended_entry_is_looked_at_only_while_our_stop_rests() {
    let mut due = CoverDue::default();
    let mut store = book(vec![entry(4.0), leg()]);
    ask(&mut due, &store, 0.0);
    due.asked(1, "1");
    due.finished(1, None, 1_000.0);
    store.set_orders(vec![leg(), ours()]);
    let mut now = 10_000.0;
    for (command, wait) in [(2, 1_000.0), (3, 5_000.0), (4, 30_000.0)] {
        assert_eq!(ask(&mut due, &store, now), (vec![], Some(now + wait)));
        now += wait;
        assert_eq!(ask(&mut due, &store, now), (one(false), None));
        due.asked(command, "1");
        due.finished(command, None, now);
    }
    assert_eq!(ask(&mut due, &store, 1e9), (vec![], None));

    let mut due = CoverDue::default();
    store.set_orders(vec![entry(4.0), leg()]);
    ask(&mut due, &store, 0.0);
    store.set_orders(vec![]);
    assert_eq!(ask(&mut due, &store, 1.0), (vec![], None));
    // One whose answer was lost turns up after all.
    store.set_orders(vec![ours()]);
    assert_eq!(ask(&mut due, &store, 60_000.0), (vec![], Some(61_000.0)));
    assert_eq!(ask(&mut due, &store, 61_000.0), (one(false), None));
    store.set_orders(vec![]);
    assert_eq!(ask(&mut due, &store, 1.0 + LATE_MS), (vec![], None));
    assert!(due.0.is_empty());
}

#[test]
fn a_second_separate_stop_or_a_closed_position_makes_the_entry_due_once() {
    let mut late = ours();
    late.id = "5".into();
    let position = |contracts| crate::model::Position {
        id: "p".into(),
        symbol: "AUSDT".into(),
        side: crate::model::PositionSide::Long,
        entry_price: 100.0,
        notional: 0.0,
        leverage: 1.0,
        margin_type: None,
        position_mode: None,
        unrealized_pnl: 0.0,
        realized_pnl: None,
        contracts,
        liquidation_price: 0.0,
        margin_size: None,
        last_update: None,
    };
    // Also where a stop on the whole position covers the part.
    for beside in [leg(), whole(95.0)] {
        let rows = |more: &[Order]| {
            let mut rows = vec![entry(4.0), leg(), beside.clone(), ours()];
            rows.dedup_by(|a, b| a.id == b.id);
            rows.extend_from_slice(more);
            rows
        };
        let mut due = CoverDue::default();
        let mut store = book(rows(&[]));
        store.set_positions(vec![position(4.0)]);
        store.set_loaded(|loaded| loaded.positions = true);
        ask(&mut due, &store, 0.0);
        due.asked(1, "1");
        due.finished(1, None, 1_000.0);
        assert_eq!(ask(&mut due, &store, 2_000.0), (vec![], None));

        store.set_orders(rows(std::slice::from_ref(&late)));
        assert_eq!(ask(&mut due, &store, 3_000.0), (vec![], Some(4_000.0)));
        assert_eq!(ask(&mut due, &store, 4_000.0), (one(false), None));
        due.asked(2, "1");
        due.finished(2, None, 4_000.0);
        assert_eq!(ask(&mut due, &store, 1e6), (vec![], None), "once");

        store.set_positions(vec![]);
        assert_eq!(ask(&mut due, &store, 1e6), (vec![], Some(1e6 + SETTLE_MS)));
        due.asked(3, "1");
        due.finished(3, None, 2e6);
        assert_eq!(ask(&mut due, &store, 3e6), (vec![], None), "once");
    }
}

#[test]
fn a_new_fill_is_due_at_once_while_an_earlier_stop_is_unknown() {
    let mut due = CoverDue::default();
    ask(&mut due, &book(vec![entry(4.0), leg()]), 0.0);
    due.asked(1, "1");
    due.finished(1, Some(&failed(Outcome::Unknown)), 1_000.0);
    let more = book(vec![entry(6.0), leg()]);
    assert_eq!(ask(&mut due, &more, 1_100.0), (vec![], Some(2_100.0)));
    // Also one that came while the earlier stop was still waited for.
    let mut due = CoverDue::default();
    ask(&mut due, &book(vec![entry(4.0), leg()]), 0.0);
    due.asked(1, "1");
    ask(&mut due, &more, 1_100.0);
    due.finished(1, Some(&failed(Outcome::Unknown)), 9_000.0);
    assert_eq!(ask(&mut due, &more, 9_000.0), (one(false), None));
}

#[test]
fn only_an_entry_with_an_attached_stop_counts() {
    let mut closing = entry(4.0);
    closing.reduce_only = true;
    let mut priced = entry(4.0);
    priced.stop_loss = Some(90.0);
    for (orders, due) in [
        (vec![entry(4.0)], false),
        (vec![closing, leg()], false),
        (vec![priced], true),
    ] {
        let next = ask(&mut CoverDue::default(), &book(orders), 0.0).1;
        assert_eq!(next.is_some(), due);
    }
}
