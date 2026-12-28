//! How one cancel of several orders is shared out, and what a part's failure means for the
//! orders in it (TEAL-1306). Each venue's own tests cover its requests.
use super::*;
use crate::model::{OrderSide, OrderStatus, OrderType};

const COMMAND: CommandId = 7;

fn row(id: &str, symbol: &str, kind: OrderType) -> Order {
    Order {
        id: id.into(),
        parent_id: None,
        status: OrderStatus::Open,
        symbol: symbol.into(),
        kind,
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

struct Rig {
    splits: Splits,
    store: Store,
    part: Vec<String>,
}

impl Rig {
    /// Orders whose IDs start alike (`a-1`, `a-2`) are one family.
    fn new(rows: Vec<Order>, max: usize, one_symbol: bool) -> Self {
        let mut store = Store::default();
        let asked: Vec<String> = rows.iter().map(|row| row.id.clone()).collect();
        store.set_orders(rows);
        let mut splits = Splits::default();
        let first = splits.begin(
            &Command::CancelOrders {
                command: COMMAND,
                ids: asked,
            },
            &store,
            false,
            |_| CancelGroup {
                key: 1,
                max,
                one_symbol,
            },
            |order| order.id.split_once('-').map(|(stem, _)| stem.to_owned()),
        );
        let part = named(&first.expect("a split cancel"));
        Self {
            splits,
            store,
            part,
        }
    }

    /// The venue ends the part it has; the next one, or the caller's own terminal.
    fn end(&mut self, result: Result<String, VenueError>) -> Option<Result<String, VenueError>> {
        match self.splits.terminal(COMMAND, result) {
            Terminal::Ends(result) => Some(result),
            Terminal::Held => {
                let next = self.splits.next(&self.store).expect("a further part");
                self.splits.dispatched();
                self.part = named(&next);
                None
            }
        }
    }
}

fn named(command: &Command) -> Vec<String> {
    let Command::CancelOrders { ids, .. } = command else {
        panic!("a cancel by ID")
    };
    ids.clone()
}

fn refusal() -> VenueError {
    VenueError::new("refused").outcome(Outcome::Rejected)
}

/// `y` cancelled, `n` refused, `-` never sent.
fn rows(ends: &str) -> VenueError {
    let mut error = refusal();
    let rows = ends.chars().enumerate().map(|(index, end)| ElementOutcome {
        element: Element {
            index,
            client_order_id: None,
            role: None,
        },
        result: match end {
            'y' => ElementResult::Applied {
                effect: AppliedEffect::Cancel,
                target_order_id: None,
                position_key: None,
            },
            'n' => ElementResult::NotSent {
                error: Some(Box::new(refusal())),
            },
            _ => ElementResult::NotSent { error: None },
        },
    });
    error.elements = Some(Box::new(ElementOutcomes(rows.collect())));
    error
}

/// The same letters for the caller's result, `?` for unknown.
fn ends(result: &Result<String, VenueError>) -> String {
    let error = result.as_ref().expect_err("a failure");
    let rows = error.elements.as_ref().expect("a row for each order");
    rows.iter()
        .map(|row| match row.result {
            ElementResult::Unknown { .. } => '?',
            ElementResult::NotSent { .. } => 'n',
            _ => 'y',
        })
        .collect()
}

fn limits(ids: &[&str]) -> Vec<Order> {
    let limit = |id: &&str| row(id, "BTCUSDT", OrderType::Limit);
    ids.iter().map(limit).collect()
}

#[test]
fn a_request_for_one_symbol_holds_no_other() {
    let rows = || {
        vec![
            row("1", "BTCUSDT", OrderType::Limit),
            row("2", "ETHUSDT", OrderType::Limit),
            row("3", "BTCUSDT", OrderType::Limit),
        ]
    };
    assert_eq!(Rig::new(rows(), 10, false).part, ["1", "2", "3"]);
    let mut own = Rig::new(rows(), 10, true);
    assert_eq!(own.part, ["1", "3"]);
    assert!(own.end(Ok("[]".into())).is_none());
    assert_eq!(own.part, ["2"]);
    assert!(own.end(Ok("[]".into())).unwrap().is_ok());
}

/// The venue's rows count its orders as it sends them: the entry, then its legs.
#[test]
fn an_entry_comes_before_its_own_legs_and_each_keeps_its_result() {
    let rows_of = vec![
        row("a-stop", "BTCUSDT", OrderType::StopLoss),
        row("b", "BTCUSDT", OrderType::Limit),
        row("a-entry", "BTCUSDT", OrderType::Limit),
    ];
    let mut own = Rig::new(rows_of, 1, false);
    assert_eq!(own.part, ["a-entry", "a-stop"]);
    assert!(own.end(Err(rows("yn"))).is_none());
    assert_eq!(own.part, ["b"]);
    assert_eq!(ends(&own.end(Ok("[]".into())).unwrap()), "nyy");
}

#[test]
fn stops_go_after_every_entry() {
    let mut own = Rig::new(
        vec![
            row("1", "BTCUSDT", OrderType::StopLoss),
            row("2", "BTCUSDT", OrderType::Limit),
            row("3", "BTCUSDT", OrderType::Limit),
        ],
        1,
        false,
    );
    let mut sent = vec![own.part.concat()];
    while own.end(Ok("[]".into())).is_none() {
        sent.push(own.part.concat());
    }
    assert_eq!(sent, ["2", "3", "1"]);
}

#[test]
fn orders_a_venue_gave_up_before_still_get_their_turn() {
    let mut own = Rig::new(limits(&["1", "2", "3", "4"]), 10, false);
    assert!(own.end(Err(rows("yn--"))).is_none());
    assert_eq!(own.part, ["3", "4"]);
    assert_eq!(ends(&own.end(Ok("[]".into())).unwrap()), "ynyy");
}

/// Each further try gets past at least one order, so it ends.
#[test]
fn a_venue_that_begins_nothing_is_not_asked_for_ever() {
    let mut own = Rig::new(limits(&["1", "2"]), 10, false);
    assert_eq!(ends(&own.end(Err(rows("--"))).unwrap()), "nn");
}

#[test]
fn a_rate_limit_leaves_orders_not_yet_begun_unsent() {
    let mut own = Rig::new(limits(&["1", "2", "3"]), 10, false);
    let limited = rows("y--").kind(ErrorKind::RateLimited);
    let end = own.end(Err(limited)).expect("nothing further is sent");
    assert_eq!(ends(&end), "ynn");
}

/// A short report shifts every row after the gap, so it proves nothing about any order.
#[test]
fn a_report_with_too_few_rows_proves_nothing() {
    let mut own = Rig::new(limits(&["1", "2", "3"]), 10, false);
    let end = own.end(Err(rows("yn"))).expect("never sent again");
    assert_eq!(ends(&end), "???");
    assert_eq!(end.unwrap_err().outcome, Some(Outcome::Unknown));
}

/// A cancelled entry whose own stop, not named here, could not be cancelled: the warning stays.
#[test]
fn what_failed_beside_the_named_orders_is_still_told() {
    let warned = |ends: &str| {
        let mut error = rows(ends).outcome(Outcome::Unknown);
        error.message = "The stop of cancelled entry 1 may still be open".into();
        error
    };
    // Its rows are all cancelled, or a row after the part's own failed.
    for ends_of in ["y", "yn"] {
        let mut own = Rig::new(limits(&["1", "2"]), 1, false);
        assert!(own.end(Err(warned(ends_of))).is_none());
        assert_eq!(own.part, ["2"]);
        let end = own.end(Ok("[]".into())).unwrap();
        assert_eq!(ends(&end), "yy");
        let error = end.unwrap_err();
        assert_eq!(error.outcome, Some(Outcome::Unknown));
        assert!(
            error.message.contains("may still be open"),
            "{}",
            error.message
        );
    }
}

/// A leg follows its cancelled entry, never one whose cancel failed: that one keeps its stop.
#[test]
fn a_leg_not_yet_begun_follows_only_a_cancelled_entry() {
    let bracket = || {
        vec![
            row("a-entry", "BTCUSDT", OrderType::Limit),
            row("b", "BTCUSDT", OrderType::Limit),
            row("a-stop", "BTCUSDT", OrderType::StopLoss),
        ]
    };
    let mut own = Rig::new(bracket(), 10, false);
    assert_eq!(own.part, ["a-entry", "b", "a-stop"]);
    assert!(own.end(Err(rows("yn-"))).is_none());
    assert_eq!(own.part, ["a-stop"]);
    let mut own = Rig::new(bracket(), 10, false);
    assert!(own.end(Err(rows("n--"))).is_none());
    assert_eq!(own.part, ["b"]);
}

/// The venue counts entries first, the caller in the order it named them.
#[test]
fn a_whole_requests_own_rows_answer_in_the_callers_order() {
    let mut rig = Rig::new(
        vec![
            row("s", "BTCUSDT", OrderType::StopLoss),
            row("1", "BTCUSDT", OrderType::Limit),
            row("2", "BTCUSDT", OrderType::Limit),
        ],
        usize::MAX,
        false,
    );
    assert_eq!(rig.part, ["1", "2", "s"]);
    let end = rig.end(Err(rows("yny"))).expect("the only part");
    assert_eq!(ends(&end), "yyn");
}

/// A row after the named orders' own that says what stayed open is told in its own words.
#[test]
fn what_stayed_open_beside_a_refused_order_is_told_once() {
    let mut rig = Rig::new(limits(&["1", "2"]), usize::MAX, false);
    let mut error = rows("yny");
    let left = VenueError {
        presents: true,
        ..VenueError::new("The stop of order 1 may still be open")
    };
    error.elements.as_mut().unwrap().0[2].result = ElementResult::Unknown {
        error: Box::new(left),
    };
    let end = rig.end(Err(error)).expect("the only part");
    assert_eq!(ends(&end), "yn");
    let message = end.unwrap_err().message;
    assert_eq!(message.matches("The stop of order 1").count(), 1);
    assert_eq!(message.matches("refused").count(), 2, "{message}");
}

/// One unproven order makes the request unknown, whatever its venue says of the whole.
#[test]
fn a_whole_request_with_an_unproven_order_is_unknown() {
    let mut rig = Rig::new(limits(&["1", "2"]), usize::MAX, false);
    let mut error = rows("yn");
    error.outcome = None;
    error.elements.as_mut().unwrap().0[1].result = ElementResult::Unknown {
        error: Box::new(refusal().outcome(Outcome::Unknown)),
    };
    let end = rig.end(Err(error)).expect("the only part");
    assert_eq!(ends(&end), "y?");
    assert_eq!(end.unwrap_err().outcome, Some(Outcome::Unknown));
}

/// An order its exchange found gone keeps that answer, while its leg may have been armed.
#[test]
fn an_order_found_gone_beside_a_refused_one_is_not_told_as_open() {
    let mut orders = limits(&["1", "2"]);
    orders.push(row("2__stop_loss", "BTCUSDT", OrderType::StopLoss));
    let mut rig = Rig::new(orders, usize::MAX, false);
    let mut error = rows("yy");
    let gone = crate::error::closed_unconfirmed("BTCUSDT", crate::error::GONE_ORDER_TEXT, false);
    error.elements.as_mut().unwrap().0[0].result = ElementResult::NotSent {
        error: Some(Box::new(refusal())),
    };
    error.elements.as_mut().unwrap().0[1].result = ElementResult::Unknown {
        error: Box::new(gone),
    };
    let end = rig.end(Err(error)).expect("the only part");
    let error = end.unwrap_err();
    assert_eq!(error.outcome, Some(Outcome::Unknown));
    let ElementResult::Unknown { error: own } = &error.elements.as_ref().unwrap()[1].result else {
        panic!("the gone order is unproven");
    };
    assert!(own.message.contains("Check your fills"));
    assert!(!own.message.contains("may still be open"));
    let ElementResult::Unknown { error: leg } = &error.elements.as_ref().unwrap()[2].result else {
        panic!("its leg is unproven");
    };
    assert!(leg.message.contains("may still be open"));
}
