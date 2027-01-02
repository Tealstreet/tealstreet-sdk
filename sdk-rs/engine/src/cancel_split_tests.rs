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

/// `Splits::begin` with no other command in the way.
fn begin(
    splits: &mut Splits,
    command: &Command,
    store: &Store,
    fenced: bool,
    (halts_unclear, halves): (bool, bool),
    group: impl Fn(&Order) -> CancelGroup,
    family: impl Fn(&str, Option<&Order>) -> Option<String>,
) -> Option<Command> {
    let shape = Shape {
        fenced,
        halts_unclear,
        halves,
        parts: true,
        names_accepted: false,
        passes_cancelled: true,
        needs_row: false,
        again: false,
    };
    match splits.begin(command, store, shape, |_, _| None, group, family, |_| true) {
        Begun::Part(first) => Some(first),
        _ => None,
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
        Self::ruled(rows, max, one_symbol, false, false)
    }

    fn halting(rows: Vec<Order>, max: usize, one_symbol: bool, halts_unclear: bool) -> Self {
        Self::ruled(rows, max, one_symbol, halts_unclear, false)
    }

    fn ruled(
        rows: Vec<Order>,
        max: usize,
        one_symbol: bool,
        halts_unclear: bool,
        halves: bool,
    ) -> Self {
        let mut store = Store::default();
        let asked: Vec<String> = rows.iter().map(|row| row.id.clone()).collect();
        store.set_orders(rows);
        let mut splits = Splits::default();
        let first = begin(
            &mut splits,
            &Command::CancelOrders {
                command: COMMAND,
                ids: asked,
            },
            &store,
            false,
            (halts_unclear, halves),
            |_| CancelGroup {
                key: 1,
                max,
                one_symbol,
            },
            |id, _| id.split_once('-').map(|(stem, _)| stem.to_owned()),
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
        match self
            .splits
            .terminal(COMMAND, result, &self.store, &OrderLocks::default())
        {
            Terminal::Ends(result) => Some(result),
            Terminal::Held => {
                let next = self.splits.next(&self.store, &OrderLocks::default());
                let Some(Next::Send(next)) = next else {
                    panic!("a further part")
                };
                self.splits.dispatched();
                self.part = named(&next);
                None
            }
        }
    }
}

fn named(command: &Command) -> Vec<String> {
    match command {
        Command::CancelOrders { ids, .. } => ids.clone(),
        Command::CancelOrdersWithSymbols { orders, .. } => {
            orders.iter().map(|order| order.id.clone()).collect()
        }
        _ => panic!("a cancel by ID"),
    }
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

/// A part names the entry before its legs.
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

/// An order its venue gave no row for is unproven, and its cancel is not sent again.
#[test]
fn an_order_without_a_row_is_unknown() {
    let mut own = Rig::new(limits(&["1", "2", "3"]), 10, false);
    let end = own.end(Err(rows("yn"))).expect("never sent again");
    assert_eq!(ends(&end), "yn?");
    assert_eq!(end.unwrap_err().outcome, Some(Outcome::Unknown));
}

/// The venue's rows for `sent`, in that order, placed by the orders `own.part` names.
fn placed(own: &Rig, sent: &[&str], ends: &str) -> VenueError {
    let mut error = rows(ends);
    let rows = error.elements.take().unwrap().0;
    let rows = sent.iter().map(|id| Some((*id).to_owned())).zip(rows);
    let rows = rows_by_order(&own.part, rows);
    error.elements = Some(Box::new(ElementOutcomes(rows)));
    error
}

/// A venue that sends a part in its own order still answers for each order by name.
#[test]
fn rows_belong_to_their_orders_whatever_order_they_were_sent_in() {
    let mut own = Rig::new(limits(&["1", "2", "3"]), 10, false);
    let error = placed(&own, &["3", "1", "2"], "yn-");
    assert!(own.end(Err(error)).is_none());
    assert_eq!(own.part, ["2"], "only the one never begun goes out again");
    assert_eq!(ends(&own.end(Ok("[]".into())).unwrap()), "nyy");
}

/// Rows that name other orders than their places say prove nothing, and nothing is resent.
#[test]
fn rows_of_other_orders_prove_nothing() {
    for ends_of in ["yn", "y-"] {
        let mut own = Rig::new(limits(&["1", "2"]), 10, false);
        let mut error = rows(ends_of);
        let ElementResult::Applied {
            target_order_id, ..
        } = &mut error.elements.as_mut().unwrap().0[0].result
        else {
            panic!("a cancelled row");
        };
        *target_order_id = Some("2".into());
        let end = own.end(Err(error)).expect("never sent again");
        assert_eq!(ends(&end), "??");
    }
}

/// A leg that is part of its entry's order never takes the entry's row, wherever it is named.
#[test]
fn a_leg_named_before_its_entry_leaves_the_entry_its_row() {
    let rows_of = vec![
        row("1__stop_loss", "BTCUSDT", OrderType::StopLoss),
        row("2", "BTCUSDT", OrderType::Limit),
        row("1", "BTCUSDT", OrderType::Limit),
    ];
    let mut own = Rig::new(rows_of, 10, false);
    let error = placed(&own, &["1", "2"], "yn");
    assert_eq!(ends(&own.end(Err(error)).unwrap()), "yny");
    let ids = ["1__stop_loss", "1"].map(str::to_owned);
    let one = rows("y").elements.unwrap().0;
    let own = rows_by_order(&ids, one.into_iter().map(|row| (Some("1".into()), row)));
    assert_eq!(own[0].element.index, 1);
}

/// What the venue never sent beside a cancelled order is not that order's own leg: the leg
/// went with it, and gets no second cancel.
#[test]
fn a_leg_cancelled_with_its_order_gets_no_second_cancel() {
    let legs = || ["1_tp", "2_sl", "2_tp"].map(|id| row(id, "BTCUSDT", OrderType::TakeProfit));
    let mut own = Rig::new(legs().to_vec(), 10, false);
    assert_eq!(own.part, ["1_tp", "2_sl", "2_tp"]);
    // The third row is a put-back of order 1's other leg that never went out.
    let mut error = rows("ny-");
    let rows = error.elements.take().unwrap().0;
    let ids = [Some("1".to_owned()), Some("2".to_owned()), None];
    let rows = rows_by_order(&own.part, ids.into_iter().zip(rows));
    error.elements = Some(Box::new(ElementOutcomes(rows)));
    let end = own.end(Err(error)).expect("nothing is sent again");
    assert_eq!(ends(&end), "nyy");
}

/// A venue may have an unclear answer stop the rest, in this part and the next.
#[test]
fn an_unclear_answer_stops_the_rest_only_where_the_venue_says_so() {
    for (halts, further) in [(true, false), (false, true)] {
        let mut own = Rig::halting(limits(&["1", "2", "3"]), 2, false, halts);
        let mut error = rows("n-").outcome(Outcome::Unknown);
        error.elements.as_mut().unwrap().0[0].result = ElementResult::Unknown {
            error: Box::new(refusal().outcome(Outcome::Unknown)),
        };
        let end = own.end(Err(error));
        assert_eq!(end.is_none(), further);
        if let Some(end) = end {
            assert_eq!(ends(&end), "?nn");
        } else {
            assert_eq!(own.part, ["2"], "never the unclear one");
        }
    }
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

/// A cancel of `asked` where the store lists only `rows`; `1-…` rows are linked by family.
fn unlisted(rows: Vec<Order>, asked: &[(&str, &str)]) -> Rig {
    let mut store = Store::default();
    store.set_orders(rows);
    let mut splits = Splits::default();
    let order = |(id, symbol): &(&str, &str)| CancelOrderRef {
        id: (*id).into(),
        symbol: (*symbol).into(),
    };
    let first = begin(
        &mut splits,
        &Command::CancelOrdersWithSymbols {
            command: COMMAND,
            orders: asked.iter().map(order).collect(),
            own_orders: false,
        },
        &store,
        false,
        (false, false),
        |_| CancelGroup {
            key: 1,
            max: 20,
            one_symbol: false,
        },
        |id, row| row.and_then(|_| Some(id.split_once('-')?.0.to_owned())),
    );
    let part = named(&first.expect("a split cancel"));
    Rig {
        splits,
        store,
        part,
    }
}

/// TEAL-1361: an order that is neither listed nor accepted may be the entry of a stop whose own
/// entry isn't listed. It goes first, and only its accepted cancel lets the stop go.
#[test]
fn a_stop_waits_for_an_unlisted_order_that_may_be_its_entry() {
    let stop = |id| row(id, "BTCUSDT", OrderType::StopLoss);
    let attached = |entry: &str| {
        let mut own = stop("s");
        own.parent_id = Some(entry.into());
        own
    };
    let limit = |id| row(id, "BTCUSDT", OrderType::Limit);
    // The rows, the symbol the caller names for the unlisted order 9, and whether it may be the
    // stop's entry.
    for (rows, symbol, waits) in [
        (vec![stop("1-s")], "BTCUSDT", true),
        (vec![stop("1-s")], "", true),
        (vec![stop("1-s")], "ETHUSDT", false),
        (vec![stop("1-s"), limit("1-e")], "BTCUSDT", false),
        (vec![attached("9")], "BTCUSDT", true),
        (vec![attached("8")], "BTCUSDT", false),
        (vec![stop("s")], "BTCUSDT", false),
        (vec![limit("1-s")], "BTCUSDT", false),
    ] {
        let id = rows[0].id.clone();
        for accepted in [true, false] {
            let mut own = unlisted(rows.clone(), &[(&id, "BTCUSDT"), ("9", symbol)]);
            let mut sent = vec![own.part.concat()];
            let end = loop {
                let result = match own.part[0] == "9" && !accepted {
                    true => Err(VenueError::new("unlisted").outcome(Outcome::NotSent)),
                    false => Ok("[]".into()),
                };
                if let Some(end) = own.end(result) {
                    break end;
                }
                sent.push(own.part.concat());
            };
            let case = format!("{id} {symbol} {accepted}");
            match (waits, accepted) {
                (true, true) => assert_eq!(sent, ["9", &id], "{case}"),
                (true, false) => {
                    assert_eq!(sent, ["9"], "{case}");
                    assert_eq!(ends(&end), "nn", "{case}");
                    let text = end.unwrap_err().message;
                    assert!(text.contains(HELD_LEG), "{text}");
                }
                (false, _) => assert_eq!(sent, [&id, "9"], "{case}"),
            }
        }
    }
}

/// Its status read says cancelled, but not that nothing had filled before.
#[cfg(feature = "gone-orders")]
#[test]
fn a_possible_entry_found_gone_keeps_the_stop() {
    let rows = vec![row("1-s", "BTCUSDT", OrderType::StopLoss)];
    let mut own = unlisted(rows, &[("9", "BTCUSDT"), ("1-s", "BTCUSDT")]);
    assert_eq!(own.part, ["9"]);
    assert!(own.splits.prove(COMMAND));
    let Proven::Part(Terminal::Ends(end)) =
        own.splits
            .proven(COMMAND, Ok("[]".into()), &own.store, &OrderLocks::default())
    else {
        panic!("nothing more to send")
    };
    assert_eq!(ends(&end), "yn");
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

/// The part names entries first, the caller in the order it chose.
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

/// `error` as the row at `index` of a refused part.
fn with_row(ends: &str, index: usize, error: VenueError) -> VenueError {
    let mut whole = rows(ends);
    let error = Box::new(error);
    whole.elements.as_mut().unwrap().0[index].result = match error.outcome {
        Some(Outcome::Unknown) => ElementResult::Unknown { error },
        _ => ElementResult::NotSent { error: Some(error) },
    };
    whole
}

/// A venue's own proof about one order keeps its words, and the orders after it get their turn.
#[test]
fn an_order_its_venue_explains_keeps_those_words_and_stops_no_other() {
    let mut held = refusal();
    held.message = format!(
        "Your order was not cancelled: {}",
        crate::error::CANCEL_HELD
    );
    held.presents = true;
    let filled = crate::error::already_filled("BTCUSDT", Some((1., 1.)));
    let unread = crate::error::closed_unconfirmed("BTCUSDT", "in the venue's own words", false);
    for (own, end) in [(held, 'n'), (filled, 'n'), (unread, '?')] {
        // Each is a clear answer, so a venue that stops at an unclear one goes on too.
        let mut rig = Rig::halting(limits(&["1", "2", "3"]), 10, false, true);
        let text = own.message.clone();
        assert!(rig.end(Err(with_row("yy-", 0, own))).is_none(), "{text}");
        assert_eq!(rig.part, ["3"]);
        let result = rig.end(Ok("[]".into())).unwrap();
        assert_eq!(ends(&result), format!("{end}yy"));
        let message = result.unwrap_err().message;
        let text = text.trim_end_matches('.');
        assert_eq!(message.matches(text).count(), 1, "{message}");
        assert!(!message.contains("may still be open"), "{message}");
    }
}

/// An order whose venue gives a reason is not tried again: its next try could place a second stop.
#[test]
fn an_unsent_order_with_its_own_reason_gets_no_second_try() {
    let mut rig = Rig::new(limits(&["1", "2", "3"]), 10, false);
    let unsent = VenueError::new("It could not be sent").outcome(Outcome::NotSent);
    assert!(rig.end(Err(with_row("-y-", 0, unsent))).is_none());
    assert_eq!(rig.part, ["3"]);
    assert_eq!(ends(&rig.end(Ok("[]".into())).unwrap()), "nyy");
}

/// The trader's "cancel anyway" holds for every part.
#[test]
fn cancel_anyway_stays_so_in_every_part() {
    let mut store = Store::default();
    store.set_orders(limits(&["1", "2"]));
    let command = Command::CancelOrdersWithoutStop {
        command: COMMAND,
        ids: vec!["1".into(), "2".into()],
    };
    let mut splits = Splits::default();
    let own = |_: &str, row: Option<&Order>| row.map(|order| order.id.clone());
    let first = begin(
        &mut splits,
        &command,
        &store,
        false,
        (false, false),
        |_| CancelGroup::ALONE,
        own,
    );
    let anyway = |part: Option<Command>, id: &str| matches!(part, Some(Command::CancelOrdersWithoutStop { ids, .. }) if ids == [id]);
    assert!(anyway(first, "1"));
    let end = splits.terminal(COMMAND, Ok("[]".into()), &store, &OrderLocks::default());
    assert!(matches!(end, Terminal::Held));
    let Some(Next::Send(next)) = splits.next(&store, &OrderLocks::default()) else {
        panic!("the second one")
    };
    assert!(anyway(Some(next), "2"));
}

/// Two open orders with one client ID: that is why nothing was sent, not a missing order.
#[test]
fn a_client_id_two_orders_share_is_not_told_as_missing() {
    let mut orders = limits(&["1", "2", "3"]);
    orders[1].client_order_id = Some("mine".into());
    orders[2].client_order_id = Some("mine".into());
    let mut store = Store::default();
    store.set_orders(orders);
    let command = Command::CancelOrders {
        command: COMMAND,
        ids: vec!["mine".into(), "1".into()],
    };
    let mut splits = Splits::default();
    let family = |_: &str, row: Option<&Order>| row.map(|order| order.id.clone());
    let first = begin(
        &mut splits,
        &command,
        &store,
        false,
        (false, false),
        |_| CancelGroup::ALONE,
        family,
    );
    let part = named(&first.unwrap());
    assert_eq!(part, ["1"]);
    let mut rig = Rig {
        splits,
        store,
        part,
    };
    assert!(rig.end(Ok("[]".into())).is_none());
    assert_eq!(rig.part, ["mine"]);
    let unsent = VenueError::new("not found").outcome(Outcome::NotSent);
    let result = rig.end(Err(unsent)).unwrap();
    assert_eq!(ends(&result), "ny");
    let message = result.unwrap_err().message;
    let shared = "More than one open order has the client ID mine, so nothing was sent for it";
    assert!(message.contains(shared), "{message}");
    assert!(!message.contains("open orders list"), "{message}");
}

/// The app translates this sentence by its exact words, so every way to it gives the same ones.
#[test]
fn a_stop_kept_for_a_part_filled_entry_is_told_in_the_apps_words() {
    let text = "Order 9 was not cancelled: part of its entry had already filled, so it was kept.";
    assert_eq!(kept_leg("9", PART_FILLED_LEG), text);

    let mut own = unlisted(limits(&["1"]), &[("1", "BTCUSDT"), ("9", "BTCUSDT")]);
    let mut result = Ok("[]".into());
    let end = loop {
        if own.part[0] == "9" {
            result = Err(VenueError::new(PART_FILLED_LEG).outcome(Outcome::NotSent));
        }
        if let Some(end) = own.end(std::mem::replace(&mut result, Ok("[]".into()))) {
            break end;
        }
    };
    let message = end.unwrap_err().message;
    assert_eq!(message, text);
}

/// A venue may queue a cancel-all behind a placement. What that placed before the cancel-all left
/// is covered; what it placed later, or an order the venue has not listed, is not (TEAL-1409).
#[test]
fn a_whole_cancel_covers_what_was_placed_before_it_left() {
    let place = Command::PlaceOrders {
        command: 1,
        orders: vec![
            serde_json::from_str(
                r#"{"symbol":"A","type":"limit","side":"buy","price":1,"amount":1}"#,
            )
            .unwrap(),
        ],
    };
    let named = || Ok(r#"["9"]"#.to_owned());
    for (left, answered_first, misses, done) in [
        (true, true, false, true),
        (true, false, false, false),
        (true, true, true, false),
        (false, true, false, false),
    ] {
        let (mut splits, store) = (Splits::default(), Store::default());
        let locks = OrderLocks::default();
        splits.admitted(&place, &store);
        splits.begin_whole(2, "", &store, &locks, misses);
        assert_eq!(splits.unsent(), [2]);
        if answered_first {
            splits.ended(1, &[], &named(), &store, &locks);
        }
        if left {
            splits.sent(2);
        }
        splits.ended(1, &[], &named(), &store, &locks);
        let Terminal::Ends(end) = splits.terminal(2, Ok("[]".into()), &store, &locks) else {
            panic!("nothing follows it");
        };
        let case = format!("left {left}, answered first {answered_first}, misses {misses}");
        assert_eq!(end.is_ok(), done, "{case}");
        assert!(splits.unsent().is_empty(), "{case}");
    }
}

/// An account-wide cancel can't wait, so an order it ran beside must be known to have ended.
#[test]
fn an_account_cancel_reports_an_order_still_being_confirmed() {
    let locks = OrderLocks::default();
    type Case = (
        Option<Result<&'static str, Outcome>>,
        Option<OrderStatus>,
        bool,
    );
    let answers: [Case; 8] = [
        (None, None, false),
        (Some(Err(Outcome::Unknown)), None, false),
        (Some(Err(Outcome::Rejected)), None, true),
        (Some(Ok("[]")), None, false),
        (Some(Ok(r#"["9"]"#)), None, false),
        (Some(Ok(r#"["9"]"#)), Some(OrderStatus::Open), false),
        (Some(Ok(r#"["9"]"#)), Some(OrderStatus::Canceled), true),
        (Some(Ok(r#""9""#)), Some(OrderStatus::Closed), true),
    ];
    for (answer, status, done) in answers {
        let (mut splits, mut store) = (Splits::default(), Store::default());
        let edit = Command::AmendOrder {
            command: 1,
            id: "9".into(),
            price: Some(1.),
            amount: None,
        };
        splits.admitted(&edit, &store);
        splits.begin_whole(2, "", &store, &locks, false);
        splits.sent(2);
        if let Some(status) = status {
            let mut own = row("9", "A", OrderType::Limit);
            own.status = status;
            store.set_orders(vec![own]);
        }
        if let Some(answer) = answer {
            let answer = answer
                .map(str::to_owned)
                .map_err(|outcome| VenueError::new("No").outcome(outcome));
            splits.ended(1, &[], &answer, &store, &locks);
        }
        let end = splits.terminal(2, Ok("[]".into()), &store, &locks);
        let Terminal::Ends(end) = end else {
            panic!("nothing follows it");
        };
        assert_eq!(end.is_ok(), done, "{answer:?}, {status:?}");
    }
}

/// Where the coin's own cancel is made from the order rows, a row that still shows a cancelled order
/// would ask for it again, so the rest goes by ID if nothing can stop that halfway.
#[test]
fn the_last_request_of_a_cancel_all_never_asks_again_through_a_late_row() {
    for (misses, parts, passes_cancelled) in [
        (true, true, false),
        (true, false, false),
        (false, false, false),
        (true, true, true),
        (false, false, true),
    ] {
        let by_id = !passes_cancelled;
        let mut store = Store::default();
        store.set_orders(["1", "2"].map(|id| row(id, "A", OrderType::Limit)).into());
        let (mut splits, mut locks) = (Splits::default(), OrderLocks::default());
        let edit = Command::AmendOrder {
            command: 1,
            id: "1".into(),
            price: Some(1.),
            amount: None,
        };
        locks.acquire(&edit, &store).unwrap();
        splits.admitted(&edit, &store);
        let all = Command::CancelSymbolOrders {
            command: 2,
            symbol: "A".into(),
        };
        let shape = Shape {
            fenced: false,
            halts_unclear: false,
            halves: false,
            parts,
            names_accepted: false,
            passes_cancelled,
            needs_row: false,
            again: false,
        };
        let first = splits.begin_all(&all, &store, &locks, true, &shape, misses);
        assert!(matches!(first, Begun::Part(Command::CancelOrders { ids, .. }) if ids == ["2"]));
        let held = splits.terminal(2, Ok("[]".into()), &store, &locks);
        assert!(matches!(held, Terminal::Held));
        splits.ended(1, &["1".into()], &Ok(r#"["1"]"#.into()), &store, &locks);
        locks.finish(1, false);
        let Some(Next::Send(last)) = splits.next(&store, &locks) else {
            panic!("order 1 is left");
        };
        match last {
            Command::CancelOrders { ids, .. } => assert!(by_id && ids == ["1"]),
            Command::CancelSymbolOrders { .. } => assert!(!by_id),
            other => panic!("{other:?}"),
        }
    }
}

/// Where nothing on the symbol is locked, the cancel-all goes first as it came. It goes out once more
/// only for an opening order beside it that had no clear answer, or that is still open (TEAL-1372).
#[test]
fn a_cancel_all_beside_an_opening_goes_first_and_again_only_when_unclear() {
    let place = Command::PlaceOrders {
        command: 1,
        orders: vec![
            serde_json::from_str(
                r#"{"symbol":"A","type":"limit","side":"buy","price":1,"amount":1}"#,
            )
            .unwrap(),
        ],
    };
    let all = Command::CancelSymbolOrders {
        command: 2,
        symbol: "A".into(),
    };
    let lost = || Err(VenueError::new("no answer").outcome(Outcome::Unknown));
    for (answer, again, sends, done) in [
        (lost(), true, true, false),
        (Ok(r#"["9"]"#.to_owned()), true, true, true),
        (Ok("{}".to_owned()), true, true, true),
        (Err(refusal()), true, false, true),
        (lost(), false, false, false),
    ] {
        let case = format!("{:?}, again {again}", answer.as_ref().map_err(|_| "error"));
        let (mut splits, mut store) = (Splits::default(), Store::default());
        store.set_orders(vec![row("1", "A", OrderType::Limit)]);
        let locks = OrderLocks::default();
        let shape = Shape {
            fenced: false,
            halts_unclear: false,
            halves: false,
            parts: true,
            names_accepted: false,
            passes_cancelled: true,
            needs_row: true,
            again,
        };
        splits.admitted(&place, &store);
        let first = splits.begin_all(&all, &store, &locks, false, &shape, false);
        assert!(matches!(first, Begun::Whole), "{case}");
        splits.sent(2);
        let held = splits.terminal(2, Ok("[]".into()), &store, &locks);
        assert!(matches!(held, Terminal::Held), "{case}");
        assert!(splits.next(&store, &locks).is_none(), "{case}");
        splits.ended(1, &[], &answer, &store, &locks);
        let end = match splits.next(&store, &locks) {
            Some(Next::Ends(2, end)) => {
                assert!(!sends, "{case}");
                end
            }
            Some(Next::Send(Command::CancelSymbolOrders { command: 2, symbol })) => {
                assert!(sends && symbol == "A", "{case}");
                splits.dispatched();
                match splits.terminal(2, Ok("[]".into()), &store, &locks) {
                    Terminal::Ends(end) => end,
                    Terminal::Held => panic!("a third request: {case}"),
                }
            }
            _ => panic!("neither sent nor ended: {case}"),
        };
        assert_eq!(end.is_ok(), done, "{case}");
    }
}

/// A venue's cancel by ID that stops partway names what it cancelled. The rest gets one more turn,
/// the one it stopped at last, and only what is open after that is not confirmed.
#[test]
fn a_cancel_all_asks_once_more_for_what_a_cancel_that_stopped_did_not_reach() {
    let partway = |done: &[&str]| {
        let ids: Vec<String> = done.iter().map(|id| (*id).to_owned()).collect();
        let error = VenueError::new("Unknown order").outcome(Outcome::Unknown);
        Err(error.partial_ids(&ids))
    };
    for (last, left) in [
        (Ok("[]".to_owned()), 0),
        (partway(&["1", "4"]), 1),
        (partway(&["1"]), 2),
    ] {
        let mut store = Store::default();
        let rows = ["1", "2", "3", "4"].map(|id| row(id, "A", OrderType::Limit));
        store.set_orders(rows.into());
        let (mut splits, mut locks) = (Splits::default(), OrderLocks::default());
        let edit = Command::AmendOrder {
            command: 1,
            id: "1".into(),
            price: Some(1.),
            amount: None,
        };
        locks.acquire(&edit, &store).unwrap();
        splits.admitted(&edit, &store);
        let all = Command::CancelSymbolOrders {
            command: 2,
            symbol: "A".into(),
        };
        let shape = Shape {
            fenced: false,
            halts_unclear: false,
            halves: false,
            parts: false,
            names_accepted: false,
            passes_cancelled: false,
            needs_row: false,
            again: false,
        };
        let first = splits.begin_all(&all, &store, &locks, true, &shape, false);
        assert!(
            matches!(first, Begun::Part(Command::CancelOrders { ids, .. }) if ids == ["2", "3", "4"])
        );
        let held = splits.terminal(2, partway(&["2"]), &store, &locks);
        assert!(matches!(held, Terminal::Held));
        splits.ended(1, &["1".into()], &Ok(r#"["1"]"#.into()), &store, &locks);
        locks.finish(1, false);
        let Some(Next::Send(Command::CancelOrders { ids, .. })) = splits.next(&store, &locks)
        else {
            panic!("three are left");
        };
        assert_eq!(ids, ["1", "4", "3"]);
        let end = match splits.terminal(2, last, &store, &locks) {
            Terminal::Ends(end) => end,
            Terminal::Held => panic!("each was asked for twice"),
        };
        match left {
            0 => assert!(end.is_ok()),
            _ => {
                let error = end.unwrap_err();
                let theirs = match left {
                    1 => "your A order, so it".to_owned(),
                    _ => format!("{left} of your A orders, so they"),
                };
                assert_eq!(error.outcome, Some(Outcome::Unknown));
                assert_eq!(
                    error.message,
                    format!(
                        "We couldn’t confirm the cancel of {theirs} may still be open. Check your open orders and fills before trying again."
                    )
                );
            }
        }
    }
}

/// A cancel that stops while another order of it is still being changed says that one was not sent.
#[test]
fn an_order_still_being_changed_when_a_cancel_stops_is_not_told_as_cancelled() {
    let mut store = Store::default();
    store.set_orders(limits(&["a", "b"]));
    let (mut splits, locks) = (Splits::default(), OrderLocks::default());
    let cancel = Command::CancelOrders {
        command: COMMAND,
        ids: vec!["a".into(), "b".into()],
    };
    let shape = Shape {
        fenced: false,
        halts_unclear: false,
        halves: false,
        parts: true,
        names_accepted: false,
        passes_cancelled: true,
        needs_row: false,
        again: false,
    };
    let edit = |id: &str, _: &str| {
        (id == "a").then_some(Busy {
            command: 1,
            cancels: false,
        })
    };
    let group = |_: &Order| CancelGroup::ALONE;
    let begun = splits.begin(&cancel, &store, shape, edit, group, |_, _| None, |_| true);
    assert!(matches!(begun, Begun::Part(first) if named(&first) == ["b"]));
    let limit = VenueError::new("Slow down")
        .kind(ErrorKind::RateLimited)
        .outcome(Outcome::NotSent);
    let Terminal::Ends(Err(error)) = splits.terminal(COMMAND, Err(limit), &store, &locks) else {
        panic!("it stops with the reason");
    };
    let rows = error.elements.expect("one result for each order").0;
    assert_eq!(rows.len(), 2);
    let unsent = |row: &ElementOutcome| matches!(row.result, ElementResult::NotSent { .. });
    assert!(rows.iter().all(unsent));
}

/// An edit that names its symbol keeps out of another symbol's cancel-all, also without a row.
#[test]
fn a_cancel_all_leaves_an_edit_on_another_symbol_alone() {
    let mut store = Store::default();
    store.set_orders(vec![row("1", "A", OrderType::Limit)]);
    let (mut splits, locks) = (Splits::default(), OrderLocks::default());
    let edit = Command::AmendOrderWithSymbol {
        command: 1,
        id: "9".into(),
        symbol: "B".into(),
        price: Some(1.),
        amount: None,
    };
    splits.admitted(&edit, &store);
    let all = Command::CancelSymbolOrders {
        command: 2,
        symbol: "A".into(),
    };
    let shape = Shape {
        fenced: false,
        halts_unclear: false,
        halves: false,
        parts: false,
        names_accepted: false,
        passes_cancelled: true,
        needs_row: false,
        again: false,
    };
    let begun = splits.begin_all(&all, &store, &locks, true, &shape, false);
    assert!(matches!(begun, Begun::Whole));
    assert_eq!(splits.sweeps[0].covers, ["1"]);
}

/// Where the venue asks for halves, one order that something else is cancelling is found
/// in a few steps, and the others stay together: alone, each of fifty would wait for the answer to
/// the one before it.
#[test]
fn a_request_that_could_not_leave_is_halved() {
    let ids = ["a", "b", "c", "d", "e", "f", "g", "h"];
    let mut own = Rig::ruled(limits(&ids), 50, false, false, true);
    let mut sent = Vec::new();
    let result = loop {
        let clash = own.part.contains(&"c".to_owned());
        if !clash {
            sent.push(own.part.concat());
        }
        let answer = match clash {
            true => Err(VenueError::new("in flight").outcome(Outcome::NotSent)),
            false => Ok("null".into()),
        };
        if let Some(result) = own.end(answer) {
            break result;
        }
    };
    assert_eq!(sent, ["ab", "d", "efgh"]);
    assert_eq!(ends(&result), "yynyyyyy");
}

/// With writes that overlap, there is always one under way. What the venue said has ended is kept just
/// for those under way when it said so, an edit as well as a placement.
#[test]
fn an_ended_order_is_kept_only_for_the_writes_beside_it() {
    let (store, locks) = (Store::default(), OrderLocks::default());
    let mut splits = Splits::default();
    let begin = |splits: &mut Splits, command: CommandId| {
        let write = if command.is_multiple_of(2) {
            let order = serde_json::json!({"symbol": "A", "type": "limit", "side": "buy",
                "price": 1, "amount": 1});
            let orders = vec![serde_json::from_value(order).unwrap()];
            Command::PlaceOrders { command, orders }
        } else {
            Command::AmendOrder {
                command,
                id: format!("source-{command}"),
                price: Some(2.),
                amount: None,
            }
        };
        splits.admitted(&write, &store);
    };
    let end = |splits: &mut Splits, command: CommandId| {
        let answer = Ok(format!(r#"["new-{command}"]"#));
        splits.ended(command, &[], &answer, &store, &locks);
        assert!(
            splits.landed.is_empty(),
            "{command}: told before its answer"
        );
    };
    let kept =
        |splits: &Splits| -> Vec<String> { splits.over.iter().map(|(_, id)| id.clone()).collect() };
    begin(&mut splits, 1);
    splits.over("new-1");
    for command in 2..200 {
        begin(&mut splits, command);
        splits.over(&format!("new-{command}"));
        end(&mut splits, command - 1);
        assert_eq!(kept(&splits), [format!("new-{command}")]);
    }
    // One that stays under way keeps what was told beside it, until it is answered.
    for command in 200..205 {
        begin(&mut splits, command);
        splits.over(&format!("new-{command}"));
    }
    for command in 200..205 {
        end(&mut splits, command);
    }
    assert_eq!(kept(&splits).len(), 6);
    end(&mut splits, 199);
    assert!(kept(&splits).is_empty());
}
