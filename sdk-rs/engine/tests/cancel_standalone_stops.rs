//! Stops left by one filled entry are cancelled apart: what happens to one says nothing about
//! the others (TEAL-1252, TEAL-1306).
#![cfg(feature = "cancel-split")]
mod support;

use safe_cex_engine::book::Book;
use safe_cex_engine::model::{Order, OrderExtra, OrderSide, OrderStatus, OrderType, StopScope};
use safe_cex_engine::write_plan::ElementResult;
use safe_cex_engine::{
    Command, CommandId, Cx, Event, Notice, Outcome, Response, SocketId, TimerId, Venue, VenueError,
};

const REFUSED: &str = "first__stop_loss";

/// Refuses every request that holds `REFUSED`, without saying which order it is about.
struct Probe {
    rows: Vec<Order>,
    sent: Vec<Vec<String>>,
}

impl Venue for Probe {
    type Pending = ();
    fn splits_cancels() -> bool {
        true
    }
    fn start(&mut self, cx: &mut Cx<'_, ()>) {
        cx.store.set_orders(std::mem::take(&mut self.rows));
    }
    fn on_command(&mut self, cx: &mut Cx<'_, ()>, command: Command) {
        let Command::CancelOrders { command, ids } = command else {
            panic!("a cancel by ID");
        };
        if ids.iter().any(|id| id == REFUSED) {
            let refusal = VenueError::new("not now").outcome(Outcome::Rejected);
            cx.fail(command, refusal);
        } else {
            cx.done(command, "[]".into());
        }
        self.sent.push(ids);
    }
    fn on_timer(&mut self, _: &mut Cx<'_, ()>, _: TimerId) {}
    fn on_open(&mut self, _: &mut Cx<'_, ()>, _: SocketId) {}
    fn on_close(&mut self, _: &mut Cx<'_, ()>, _: SocketId, _: u16) {}
    fn on_message(&mut self, _: &mut Cx<'_, ()>, _: SocketId, _: &str) {}
    fn on_response(&mut self, _: &mut Cx<'_, ()>, _: (), _: Response<'_>) {}
    fn on_request_failed(&mut self, _: &mut Cx<'_, ()>, _: (), _: &str) {}
    fn book(&self, _: &str) -> Option<&Book> {
        None
    }
    fn books(&self) -> Box<dyn Iterator<Item = (&str, &Book)> + '_> {
        Box::new(std::iter::empty())
    }
}

/// A stop naming `entry` as the order it came from.
fn stop(id: &str, scope: Option<StopScope>) -> Order {
    Order {
        id: id.into(),
        parent_id: Some("entry".into()),
        status: OrderStatus::Open,
        symbol: "BTCUSDT".into(),
        kind: OrderType::StopLoss,
        side: OrderSide::Sell,
        price: 90.0,
        amount: 1.0,
        filled: 0.0,
        remaining: 1.0,
        reduce_only: true,
        close: None,
        client_order_id: None,
        time_in_force: None,
        last_update: 0.0,
        trigger_type: None,
        take_profit: None,
        stop_loss: None,
        extra: Some(OrderExtra {
            stop_scope: scope,
            ..OrderExtra::default()
        }),
    }
}

/// The requests the venue got, and whether each order was cancelled.
fn cancel(scope: Option<StopScope>) -> (Vec<Vec<String>>, Vec<bool>) {
    const COMMAND: CommandId = 7;
    let ids = [REFUSED, "second__stop_loss"];
    let mut e = support::seeded_engine(Probe {
        rows: ids.map(|id| stop(id, scope)).into(),
        sent: Vec::new(),
    });
    e.start(0.0);
    e.drain_actions().for_each(drop);
    e.handle(
        1.0,
        Event::Command(Command::CancelOrders {
            command: COMMAND,
            ids: ids.map(String::from).into(),
        }),
    );
    let failures: Vec<VenueError> = e
        .drain_actions()
        .filter_map(|action| match action {
            safe_cex_engine::Action::Notice(Notice::CommandFailed { error, .. }) => Some(error),
            _ => None,
        })
        .collect();
    let [error] = &failures[..] else {
        panic!("one answer: {failures:?}");
    };
    let rows = error.elements.as_ref().expect("a result for each order");
    let cancelled = (rows.0.iter())
        .map(|row| matches!(row.result, ElementResult::Applied { .. }))
        .collect();
    (e.venue().sent.clone(), cancelled)
}

#[test]
fn a_refused_stop_does_not_decide_about_another_from_the_same_filled_entry() {
    let (sent, cancelled) = cancel(Some(StopScope::Standalone));
    assert_eq!(sent, [[REFUSED], ["second__stop_loss"]]);
    assert_eq!(cancelled, [false, true]);
}

/// The control: legs still attached to their entry stay one request.
#[test]
fn legs_still_attached_to_their_entry_go_together() {
    let (sent, cancelled) = cancel(None);
    assert_eq!(sent, [[REFUSED, "second__stop_loss"]]);
    assert_eq!(cancelled, [false, false]);
}
