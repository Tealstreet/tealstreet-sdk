//! Order-lock capacity refusals (docs/plans/RUST_ORDER_LOCK_CAPACITY.md).
use super::*;
use crate::model::PlaceOrderOpts;

/// Holds every order command in flight; a FetchCandles finishes command 1.
#[derive(Default)]
struct Held {
    entries: usize,
    /// Guard order mutations without taking scopes for placements.
    placements_unguarded: bool,
}

impl Venue for Held {
    type Pending = ();
    fn guard_pending_placements(&self) -> bool {
        !self.placements_unguarded
    }
    fn guard_order_mutations(&self) -> bool {
        true
    }
    fn orders_named_by_client_id(&self) -> bool {
        true
    }
    fn start(&mut self, _: &mut Cx<'_, ()>) {}
    fn on_command(&mut self, cx: &mut Cx<'_, ()>, command: Command) {
        if let Command::FetchCandles { command, .. } = command {
            cx.done(1, "[]".into());
            cx.done(command, "{}".into());
            return;
        }
        self.entries += 1;
    }
    fn on_open(&mut self, _: &mut Cx<'_, ()>, _: SocketId) {}
    fn on_close(&mut self, _: &mut Cx<'_, ()>, _: SocketId, _: u16) {}
    fn on_message(&mut self, _: &mut Cx<'_, ()>, _: SocketId, _: &str) {}
    fn on_timer(&mut self, _: &mut Cx<'_, ()>, _: TimerId) {}
    fn on_response(&mut self, _: &mut Cx<'_, ()>, _: (), _: Response<'_>) {}
    fn on_request_failed(&mut self, _: &mut Cx<'_, ()>, _: (), _: &str) {}
    fn book(&self, _: &str) -> Option<&crate::book::Book> {
        None
    }
    fn books(&self) -> Box<dyn Iterator<Item = (&str, &crate::book::Book)> + '_> {
        Box::new(std::iter::empty())
    }
}

const CAPACITY_MESSAGE: &str =
    "Order command capacity reached: 64 order commands are in flight; retry after one finishes";
const CONFLICT_MESSAGE: &str = "Order amendment or cancellation is already in flight";

fn order(symbol: &str) -> PlaceOrderOpts {
    serde_json::from_value(serde_json::json!({
        "symbol": symbol, "type": "limit", "side": "buy", "amount": 1.0, "price": 1.0,
    }))
    .expect("placement fixture")
}

fn place(command: CommandId, symbol: &str) -> Command {
    Command::PlaceOrders {
        command,
        orders: vec![order(symbol)],
    }
}

fn started() -> Engine<Held> {
    started_with(Held::default())
}

fn started_with(venue: Held) -> Engine<Held> {
    let mut e = crate::test_support::seeded_engine(venue);
    e.start(0.);
    e.drain_actions().for_each(drop);
    e
}

/// Hold `count` placements on distinct symbols, commands 1..=count.
fn fill(e: &mut Engine<Held>, count: CommandId) {
    let before = e.venue.entries;
    for command in 1..=count {
        e.handle(1., Event::Command(place(command, &format!("S{command}"))));
    }
    let actions = e.drain_actions().collect::<Vec<_>>();
    assert!(
        !actions
            .iter()
            .any(|a| matches!(a, Action::Notice(Notice::CommandFailed { .. }))),
        "{actions:?}"
    );
    assert_eq!(e.venue.entries, before + count as usize);
}

fn failures(actions: &[Action], command: CommandId) -> Vec<&VenueError> {
    actions
        .iter()
        .filter_map(|a| match a {
            Action::Notice(Notice::CommandFailed { command: id, error }) if *id == command => {
                Some(error)
            }
            _ => None,
        })
        .collect()
}

fn nothing_sent(actions: &[Action]) -> bool {
    !actions.iter().any(|a| {
        matches!(
            a,
            Action::Http(_) | Action::ManagedHttp(_) | Action::Sign { .. }
        )
    })
}

#[test]
fn original_a_new_placement_at_the_scope_cap_is_not_sent_with_a_capacity_message() {
    let mut e = started();
    fill(&mut e, 64);
    e.handle(2., Event::Command(place(65, "S65")));
    let actions = e.drain_actions().collect::<Vec<_>>();
    let errors = failures(&actions, 65);
    assert_eq!(errors.len(), 1, "{actions:?}");
    assert_eq!(errors[0].legacy_text(), CAPACITY_MESSAGE);
    assert!(CAPACITY_MESSAGE.contains(&crate::order_locks::ACTIVE_SCOPES.to_string()));
    assert_eq!(errors[0].kind, Some(ErrorKind::Internal));
    assert_eq!(errors[0].outcome, Some(crate::Outcome::NotSent));
    assert!(nothing_sent(&actions));
    assert_eq!(
        e.venue.entries, 64,
        "the venue never sees the refused placement"
    );
    assert!((1..=64).all(|id| e.io.core.order_locks.contains(id)));
    assert!(!e.io.core.order_locks.contains(65));
}

#[test]
fn control_capacity_frees_when_a_held_placement_finishes() {
    let mut e = started();
    fill(&mut e, 64);
    e.handle(
        2.,
        Event::Command(Command::FetchCandles {
            command: 900,
            symbol: "S1".into(),
            interval: Interval::M1,
            limit: None,
            from_ms: None,
            to_ms: None,
        }),
    );
    e.drain_actions().for_each(drop);
    assert!(!e.io.core.order_locks.contains(1));
    e.handle(3., Event::Command(place(65, "S65")));
    let actions = e.drain_actions().collect::<Vec<_>>();
    assert!(failures(&actions, 65).is_empty(), "{actions:?}");
    assert_eq!(e.venue.entries, 65);
}

#[test]
fn control_a_placement_behind_an_in_flight_cancel_all_keeps_the_conflict_refusal() {
    let mut e = started();
    e.handle(
        1.,
        Event::Command(Command::CancelSymbolOrders {
            command: 1,
            symbol: "BTC".into(),
        }),
    );
    e.drain_actions().for_each(drop);
    e.handle(2., Event::Command(place(2, "BTC")));
    let actions = e.drain_actions().collect::<Vec<_>>();
    let errors = failures(&actions, 2);
    assert_eq!(errors.len(), 1, "{actions:?}");
    assert_eq!(errors[0].legacy_text(), CONFLICT_MESSAGE);
    assert_eq!(errors[0].outcome, Some(crate::Outcome::NotSent));
}

#[test]
fn control_a_conflict_at_the_cap_keeps_the_conflict_refusal() {
    let mut e = started();
    e.handle(
        1.,
        Event::Command(Command::CancelSymbolOrders {
            command: 100,
            symbol: "BTC".into(),
        }),
    );
    fill(&mut e, 63);
    e.handle(2., Event::Command(place(65, "BTC")));
    let actions = e.drain_actions().collect::<Vec<_>>();
    let errors = failures(&actions, 65);
    assert_eq!(errors.len(), 1, "{actions:?}");
    assert_eq!(errors[0].legacy_text(), CONFLICT_MESSAGE);
    assert_eq!(errors[0].outcome, Some(crate::Outcome::NotSent));
}

#[test]
fn amend_and_cancel_refused_only_by_the_cap_are_not_sent_with_the_capacity_message() {
    for command in [
        Command::CancelOrders {
            command: 65,
            ids: vec!["x".into()],
        },
        Command::AmendOrder {
            command: 65,
            id: "x".into(),
            price: Some(2.),
            amount: None,
        },
    ] {
        let mut e = started();
        fill(&mut e, 64);
        e.handle(2., Event::Command(command));
        let actions = e.drain_actions().collect::<Vec<_>>();
        let errors = failures(&actions, 65);
        assert_eq!(errors.len(), 1, "{actions:?}");
        assert_eq!(errors[0].legacy_text(), CAPACITY_MESSAGE);
        assert_eq!(errors[0].kind, Some(ErrorKind::Internal));
        assert_eq!(errors[0].outcome, Some(crate::Outcome::NotSent));
        assert!(nothing_sent(&actions));
        assert!(!e.io.core.order_locks.contains(65));
    }
}

#[test]
fn control_an_amend_behind_an_in_flight_cancel_of_its_order_keeps_the_conflict_refusal() {
    let mut e = started();
    e.handle(
        1.,
        Event::Command(Command::CancelOrders {
            command: 1,
            ids: vec!["x".into()],
        }),
    );
    e.drain_actions().for_each(drop);
    e.handle(
        2.,
        Event::Command(Command::AmendOrder {
            command: 2,
            id: "x".into(),
            price: Some(2.),
            amount: None,
        }),
    );
    let actions = e.drain_actions().collect::<Vec<_>>();
    let errors = failures(&actions, 2);
    assert_eq!(errors.len(), 1, "{actions:?}");
    assert_eq!(errors[0].legacy_text(), CONFLICT_MESSAGE);
    assert_eq!(errors[0].outcome, Some(crate::Outcome::NotSent));
}

/// TEAL-1121: a client id names the same order as the venue id, so its cancel meets the edit:
/// it waits for the edit's answer, or is refused where a venue has no cancel splitting.
#[test]
fn a_cancel_by_client_id_meets_an_in_flight_amend_of_its_order() {
    use crate::model::{Order, OrderSide, OrderStatus, OrderType};
    let mut e = started();
    e.store.upsert_order(Order {
        id: "x".into(),
        parent_id: None,
        status: OrderStatus::Open,
        symbol: "BTCUSDT".into(),
        kind: OrderType::Limit,
        side: OrderSide::Buy,
        price: 1.,
        amount: 1.,
        filled: 0.,
        remaining: 1.,
        reduce_only: false,
        close: None,
        client_order_id: Some("mine".into()),
        time_in_force: None,
        last_update: 0.,
        trigger_type: None,
        take_profit: None,
        stop_loss: None,
        extra: None,
    });
    e.handle(
        1.,
        Event::Command(Command::AmendOrder {
            command: 1,
            id: "x".into(),
            price: Some(2.),
            amount: None,
        }),
    );
    e.drain_actions().for_each(drop);
    e.handle(
        2.,
        Event::Command(Command::CancelOrders {
            command: 2,
            ids: vec!["mine".into()],
        }),
    );
    let actions = e.drain_actions().collect::<Vec<_>>();
    let errors = failures(&actions, 2);
    assert_eq!(e.venue.entries, 1, "the cancel is not at the venue yet");
    if cfg!(not(feature = "cancel-split")) {
        assert_eq!(errors.len(), 1, "{actions:?}");
        assert_eq!(errors[0].legacy_text(), CONFLICT_MESSAGE);
        return;
    }
    assert!(errors.is_empty(), "{actions:?}");
    e.handle(
        3.,
        Event::Command(Command::FetchCandles {
            command: 900,
            symbol: "BTCUSDT".into(),
            interval: Interval::M1,
            limit: None,
            from_ms: None,
            to_ms: None,
        }),
    );
    e.drain_actions().for_each(drop);
    assert_eq!(e.venue.entries, 2, "it goes out once the edit is answered");
}

#[test]
fn control_placements_take_no_scope_without_guard_pending_placements() {
    let mut e = started_with(Held {
        placements_unguarded: true,
        ..Default::default()
    });
    fill(&mut e, 64);
    e.handle(2., Event::Command(place(65, "S65")));
    let actions = e.drain_actions().collect::<Vec<_>>();
    assert!(failures(&actions, 65).is_empty(), "{actions:?}");
    assert_eq!(e.venue.entries, 65);
    assert!(!(1..=65).any(|id| e.io.core.order_locks.contains(id)));
}
