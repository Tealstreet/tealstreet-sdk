//! The held cancel through a real engine: what each status publishes, one read at a time,
//! and the bound.
use super::{GONE_BOUND_MS, GoneRead, OrderEnd};
use crate::book::Book;
use crate::engine::{Action, Command, Cx, Engine, Event, Notice, Venue, VenueAction};
use crate::error::{ErrorCause, GONE_ORDER_TEXT};
use crate::model::{Order, OrderSide, OrderStatus, OrderType};
use crate::write_plan::ElementResult;
use crate::{Outcome, Response, SocketId, TimerId, VenueError};
use std::cell::RefCell;
use std::rc::Rc;

/// Reads the venue has answered: each token and how its order ended.
type Answers = Rc<RefCell<Vec<(u64, Option<OrderEnd>)>>>;

const DOUBT: &str = "symbol not exist";

/// Answers every cancel at once: each `gone` order it names was found gone.
#[derive(Default)]
struct Probe {
    gone: Vec<(&'static str, Option<OrderEnd>)>,
    /// What a cancel-all sent cancels for.
    listed: Option<Vec<&'static str>>,
    fails: bool,
    /// The orders' rows leave the store, no copy kept, before the cancel is answered.
    drops_rows: bool,
    /// The venue's words only may mean these are gone; what it was told of each.
    doubts: bool,
    held: Vec<bool>,
    reads: Vec<GoneRead>,
    answers: Answers,
}

impl Probe {
    fn cancel(&mut self, cx: &mut Cx<'_, u32>, command: u32) {
        if let Some(listed) = &self.listed {
            cx.cancel_targets(command, listed.iter().map(|id| (*id).into()).collect());
        }
        for (id, end) in &self.gone {
            if self.drops_rows {
                cx.store.remove_orders(&[id]);
            }
            if self.doubts {
                let error = VenueError::new(DOUBT).outcome(Outcome::Unknown);
                self.held.push(cx.cancel_doubted(command, id, error));
            }
            cx.cancel_found_gone(command, id, *end);
        }
        if self.fails {
            cx.fail(
                command,
                VenueError::new("refused").outcome(Outcome::Rejected),
            );
        } else {
            cx.done(command, "[]".to_owned());
        }
    }
}

impl Venue for Probe {
    type Pending = u32;
    fn capabilities(&self) -> crate::Capabilities {
        crate::Capabilities::BASE
    }
    fn start(&mut self, _: &mut Cx<'_, u32>) {}
    fn on_open(&mut self, _: &mut Cx<'_, u32>, _: SocketId) {}
    fn on_message(&mut self, _: &mut Cx<'_, u32>, _: SocketId, _: &str) {}
    fn on_close(&mut self, _: &mut Cx<'_, u32>, _: SocketId, _: u16) {}
    fn on_response(&mut self, _: &mut Cx<'_, u32>, _: u32, _: Response<'_>) {}
    fn on_request_failed(&mut self, _: &mut Cx<'_, u32>, _: u32, _: &str) {}
    fn on_timer(&mut self, _: &mut Cx<'_, u32>, _: TimerId) {}
    fn on_command(&mut self, cx: &mut Cx<'_, u32>, command: Command) {
        match command {
            Command::CancelOrders { command, .. }
            | Command::CancelSymbolOrders { command, .. }
            | Command::AmendOrder { command, .. } => self.cancel(cx, command),
            // Any subscribe delivers the answers a test queued.
            _ => {
                for (token, end) in self.answers.borrow_mut().drain(..) {
                    cx.gone_order_read(token, end);
                }
            }
        }
    }
    fn on_venue_action(&mut self, cx: &mut Cx<'_, u32>, command: u32, _: VenueAction) {
        self.cancel(cx, command);
    }
    fn read_gone_order(&mut self, _: &mut Cx<'_, u32>, read: GoneRead) {
        self.reads.push(read);
    }
    fn book(&self, _: &str) -> Option<&Book> {
        None
    }
    fn books(&self) -> Box<dyn Iterator<Item = (&str, &Book)> + '_> {
        Box::new(std::iter::empty())
    }
}

struct Rig {
    engine: Engine<Probe>,
    answers: Answers,
    timers: Vec<(TimerId, f64)>,
    now: f64,
    done: Vec<(u32, Result<String, VenueError>)>,
}

impl Rig {
    fn new(probe: Probe) -> Self {
        Self {
            answers: probe.answers.clone(),
            timers: Vec::new(),
            engine: crate::test_support::seeded_engine(probe),
            now: 1_000.,
            done: Vec::new(),
        }
    }

    fn event(&mut self, event: Event<'_>) {
        self.engine.handle(self.now, event);
        for action in crate::test_support::prepared_actions(&mut self.engine, self.now) {
            match action {
                Action::Notice(Notice::CommandDone { command, result }) => {
                    self.done.push((command, Ok(result)));
                }
                Action::Notice(Notice::CommandFailed { command, error }) => {
                    self.done.push((command, Err(error)));
                }
                Action::SetTimer { timer, at_ms } => self.timers.push((timer, at_ms)),
                Action::ClearTimer { timer } => self.timers.retain(|(id, _)| *id != timer),
                _ => {}
            }
        }
    }

    fn cancel(&mut self, command: u32, ids: &[&str]) {
        self.event(Event::Command(Command::CancelOrders {
            command,
            ids: ids.iter().map(|id| (*id).into()).collect(),
        }));
    }

    /// The venue answers the newest read.
    fn answer(&mut self, end: Option<OrderEnd>) {
        let token = self.reads().last().expect("a read").token;
        self.answers.borrow_mut().push((token, end));
        self.event(Event::Command(Command::SubscribeOrderBook {
            symbol: "BTCUSDT".into(),
        }));
    }

    fn reads(&self) -> &[GoneRead] {
        &self.engine.venue().reads
    }

    /// Fires every timer due at `now`.
    fn at(&mut self, now: f64) {
        self.now = now;
        while let Some(due) = self.timers.iter().position(|(_, at)| *at <= now) {
            let (timer, _) = self.timers.remove(due);
            self.event(Event::TimerFired { timer });
        }
    }

    fn error(&self) -> &VenueError {
        let [(_, Err(error))] = self.done.as_slice() else {
            panic!("{:?}", self.done);
        };
        error
    }
}

const FILLED: Option<OrderEnd> = Some(OrderEnd::Filled(Some((2., 2.))));

fn gone(ids: &[&'static str]) -> Probe {
    Probe {
        gone: ids.iter().map(|id| (*id, None)).collect(),
        ..Probe::default()
    }
}

fn row(id: &str) -> Order {
    Order {
        id: id.into(),
        parent_id: None,
        status: OrderStatus::Open,
        symbol: "ETHUSDT".into(),
        kind: OrderType::StopLoss,
        side: OrderSide::Buy,
        price: 1.,
        amount: 1.,
        filled: 0.,
        remaining: 1.,
        reduce_only: false,
        close: None,
        client_order_id: None,
        time_in_force: None,
        last_update: 0.,
        trigger_type: None,
        take_profit: None,
        stop_loss: None,
        extra: None,
    }
}

/// A fill often takes the row before the cancel is answered; the read still has the symbol
/// and the row from when the cancel was sent.
#[test]
fn a_row_gone_before_the_answer_is_still_read_by_its_symbol() {
    let by_id = |command| Command::CancelOrders {
        command,
        ids: vec!["a".into()],
    };
    let by_symbol = |command| Command::CancelSymbolOrders {
        command,
        symbol: "ETHUSDT".into(),
    };
    for (listed, command, has_row) in [
        (None, by_id(1), true),
        (Some(vec!["a"]), by_symbol(1), true),
        (None, by_symbol(1), false),
    ] {
        let mut rig = Rig::new(Probe {
            listed,
            drops_rows: true,
            ..gone(&["a"])
        });
        rig.engine.store_mut().set_orders(vec![row("a")]);
        rig.event(Event::Command(command));
        let [read] = rig.reads() else {
            panic!("{:?}", rig.reads());
        };
        assert_eq!(read.symbol, "ETHUSDT");
        let kept = read.order.as_ref().map(|order| order.kind);
        assert_eq!(kept, has_row.then_some(OrderType::StopLoss));
        rig.answer(FILLED);
        assert!(rig.error().message.contains("already filled"));
    }
}

#[test]
fn a_cancel_that_found_nothing_gone_ends_at_once() {
    let mut rig = Rig::new(gone(&[]));
    rig.cancel(1, &["a"]);
    assert_eq!(rig.done, vec![(1, Ok("[]".to_owned()))]);
    assert!(rig.reads().is_empty());
}

#[test]
fn a_proven_cancel_publishes_the_venues_own_success() {
    let mut rig = Rig::new(gone(&["a"]));
    rig.cancel(1, &["a"]);
    assert!(rig.done.is_empty(), "held until the status: {:?}", rig.done);
    rig.answer(Some(OrderEnd::Cancelled));
    assert_eq!(rig.done, vec![(1, Ok("[]".to_owned()))]);
}

/// An answer that never said the order is gone ends as a read proves, and else in its own
/// words: nothing tells the caller that the order was already closed.
#[test]
fn a_doubted_cancel_is_done_only_once_a_read_proves_it() {
    for (end, message) in [
        (Some(OrderEnd::Cancelled), None),
        (FILLED, Some("already filled")),
        (None, Some(DOUBT)),
    ] {
        let mut rig = Rig::new(Probe {
            doubts: true,
            ..gone(&["a"])
        });
        rig.cancel(1, &["a"]);
        assert_eq!(rig.engine.venue().held, [true]);
        assert!(rig.done.is_empty(), "held until a read: {:?}", rig.done);
        assert!(rig.reads()[0].doubted);
        rig.answer(end);
        rig.at(1_000. + GONE_BOUND_MS);
        let Some(message) = message else {
            assert_eq!(rig.done, vec![(1, Ok("[]".to_owned()))]);
            continue;
        };
        let error = rig.error();
        assert!(error.message.contains(message), "{}", error.message);
        assert_eq!(error.outcome == Some(Outcome::Unknown), end.is_none());
    }
}

/// Nothing holds an edit's own cancel, so its venue is told to report the answer itself.
#[test]
fn a_doubted_cancel_inside_an_edit_is_not_held() {
    let mut rig = Rig::new(Probe {
        doubts: true,
        ..gone(&["a"])
    });
    rig.event(Event::Command(Command::AmendOrder {
        command: 1,
        id: "a".into(),
        price: Some(1.),
        amount: None,
    }));
    assert_eq!(rig.engine.venue().held, [false]);
    assert!(rig.reads().is_empty());
}

#[test]
fn a_proven_fill_is_refused_as_already_filled() {
    let mut rig = Rig::new(gone(&["a"]));
    rig.cancel(1, &["a"]);
    rig.answer(FILLED);
    let error = rig.error();
    assert_eq!(error.cause_code, Some(ErrorCause::OrderGone));
    assert_eq!(error.outcome, Some(Outcome::Rejected));
    assert_eq!(
        error.message,
        "Your order had already filled (2 of 2) before the cancel, so it was not cancelled."
    );
}

/// The venue's own answer can prove the end: nothing is read.
#[test]
fn an_end_the_answer_itself_proves_needs_no_read() {
    let mut rig = Rig::new(Probe {
        gone: vec![("a", Some(OrderEnd::Filled(None)))],
        ..Probe::default()
    });
    rig.cancel(1, &["a"]);
    assert_eq!(rig.error().cause_code, Some(ErrorCause::OrderGone));
    assert!(rig.reads().is_empty());
}

/// Neither a failed read nor a silent one may become a success or "already filled".
#[test]
fn an_unproven_end_is_unknown_at_the_bound() {
    for answered in [true, false] {
        let mut rig = Rig::new(gone(&["a"]));
        rig.cancel(1, &["a"]);
        if answered {
            rig.answer(None);
            rig.at(1_100.);
            assert_eq!(rig.reads().len(), 1, "asked again only after a pause");
            rig.at(1_400.);
            assert_eq!(rig.reads().len(), 2);
        }
        rig.at(1_000. + GONE_BOUND_MS - 1.);
        assert!(rig.done.is_empty());
        rig.at(1_000. + GONE_BOUND_MS);
        let error = rig.error();
        assert_eq!(error.outcome, Some(Outcome::Unknown));
        assert_eq!(error.cause_code, None);
        assert!(error.message.contains(GONE_ORDER_TEXT), "{}", error.message);
        assert!(
            error.message.contains("Check your fills"),
            "{}",
            error.message
        );
        // A late answer changes nothing.
        rig.answer(FILLED);
        assert_eq!(rig.done.len(), 1);
    }
}

#[test]
fn a_triggered_stop_stays_unknown() {
    let mut rig = Rig::new(gone(&["a"]));
    rig.cancel(1, &["a"]);
    rig.answer(Some(OrderEnd::Triggered));
    assert_eq!(rig.error().outcome, Some(Outcome::Unknown));
    assert!(rig.error().message.contains("had already triggered"));
}

/// Many gone orders, over two commands, are read one after another.
#[test]
fn reads_go_out_one_at_a_time() {
    let mut rig = Rig::new(gone(&["a", "b", "c"]));
    rig.cancel(1, &["a", "b", "c"]);
    rig.cancel(2, &["a", "b", "c"]);
    for sent in 1..=6 {
        assert_eq!(rig.reads().len(), sent);
        rig.answer(Some(OrderEnd::Cancelled));
    }
    assert_eq!(rig.reads().len(), 6);
    let done: Vec<_> = rig
        .done
        .iter()
        .map(|(id, end)| (*id, end.is_ok()))
        .collect();
    assert_eq!(done, vec![(1, true), (2, true)]);
}

/// One filled among cancelled orders: the command is unknown as a whole, each row exact.
#[test]
fn a_mixed_cancel_reports_each_order() {
    let mut rig = Rig::new(gone(&["b", "c"]));
    rig.cancel(1, &["a", "b", "c"]);
    rig.answer(FILLED);
    rig.answer(Some(OrderEnd::Triggered));
    let error = rig.error();
    assert_eq!(
        (error.outcome, error.cause_code),
        (Some(Outcome::Unknown), None)
    );
    let rows = &error.elements.as_ref().expect("rows").0;
    assert!(matches!(
        rows.iter().map(|row| &row.result).collect::<Vec<_>>()[..],
        [
            ElementResult::Applied { .. },
            ElementResult::NotSent { error: Some(_) },
            ElementResult::Unknown { .. }
        ]
    ));
}

/// A cancel-all names nothing, so a filled order says nothing of the rest; a venue that
/// lists what it cancelled lets a lone filled one be a plain refusal.
#[test]
fn a_cancel_all_is_a_refusal_only_when_its_orders_are_listed() {
    for (listed, outcome) in [
        (None, Outcome::Unknown),
        (Some(vec!["a"]), Outcome::Rejected),
        (Some(vec!["a", "b"]), Outcome::Unknown),
    ] {
        let mut rig = Rig::new(Probe {
            listed,
            ..gone(&["a"])
        });
        rig.event(Event::Command(Command::CancelSymbolOrders {
            command: 1,
            symbol: "BTCUSDT".into(),
        }));
        rig.answer(FILLED);
        assert_eq!(rig.error().outcome, Some(outcome));
        assert!(rig.error().message.contains("already filled"));
    }
}

/// An edit's own cancel leg settles inside its venue.
#[test]
fn an_edit_is_never_held() {
    let mut rig = Rig::new(gone(&["a"]));
    rig.event(Event::Command(Command::AmendOrder {
        command: 1,
        id: "a".into(),
        price: Some(1.),
        amount: None,
    }));
    assert_eq!(rig.done.len(), 1, "{:?}", rig.done);
    assert!(rig.reads().is_empty());
}

#[test]
fn a_cancel_that_failed_on_its_own_ends_at_once() {
    let mut rig = Rig::new(Probe {
        fails: true,
        ..gone(&["a"])
    });
    rig.cancel(1, &["a"]);
    assert_eq!(rig.error().message, "refused");
    assert!(rig.reads().is_empty());
    rig.at(10_000.);
    assert_eq!(rig.done.len(), 1);
}
