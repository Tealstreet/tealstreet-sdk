//! A cancel of an order whose row a snapshot dropped while it was open still reaches
//! Bitunix, by the row's kept copy (AGT-394, TEAL-289). A rowless id with no copy, or a
//! copy whose native route the copy cannot prove (a TP/SL leg), is refused unsent and
//! never guessed onto a symbol (TEAL-23).
mod support;
use safe_cex_engine::model::CancelOrderRef;
use safe_cex_engine::{
    Action, Command, Event, HttpRequest, Method, Outcome, Response, SocketId, VenueError,
};
use support::*;

const UPDATE: &str = r#"{"ch":"order","data":{"event":"UPDATE","orderId":"one","symbol":"BTCUSDT","qty":"3","dealAmount":"1"}}"#;
const NOT_FOUND: &str = r#"{"code":0,"data":{"successList":[],"failureList":[{"orderId":"one","errorCode":20007,"errorMsg":"Order not found. It may have been filled or canceled"}]}}"#;

struct Harness {
    engine: TestEngine,
    now: f64,
    actions: Vec<Action>,
}

impl Harness {
    fn pump(&mut self) {
        let actions = safe_cex_engine::test_support::prepared_actions(&mut self.engine, self.now);
        self.actions.extend(actions);
    }
    fn command(&mut self, command: Command) {
        self.now += 100.0;
        self.engine.handle(self.now, Event::Command(command));
        self.pump();
    }
    fn cancel(&mut self, command: u32, id: &str) {
        self.command(Command::CancelOrders {
            command,
            ids: vec![id.into()],
        });
    }
    fn writes(&self) -> Vec<&HttpRequest> {
        self.actions
            .iter()
            .filter_map(|a| match a {
                Action::Http(r) if r.method != Method::Get => Some(r),
                _ => None,
            })
            .collect()
    }
    fn cancels(&self) -> usize {
        self.writes()
            .iter()
            .filter(|r| r.url.ends_with("/trade/cancel_orders"))
            .count()
    }
    /// The one cancel sent, taken so a later resend would show.
    fn take_cancel(&mut self) -> HttpRequest {
        let index = self
            .actions
            .iter()
            .position(|a| matches!(a, Action::Http(r) if r.url.ends_with("/trade/cancel_orders")))
            .unwrap_or_else(|| panic!("no cancel sent: {:?}", self.actions));
        let Action::Http(request) = self.actions.remove(index) else {
            unreachable!()
        };
        request
    }
    fn reply(&mut self, request: safe_cex_engine::RequestId, body: &str) {
        self.now += 100.0;
        self.engine.handle(
            self.now,
            Event::HttpResponse {
                request,
                response: Response {
                    status: 200,
                    headers: "",
                    body,
                },
            },
        );
        self.pump();
    }
    /// The one status read of an order a cancel found gone (TEAL-1262).
    fn take_gone_read(&mut self, id: &str) -> HttpRequest {
        let index = self
            .actions
            .iter()
            .position(
                |a| matches!(a, Action::Http(r) if r.url.contains("/trade/get_order_detail?")),
            )
            .unwrap_or_else(|| panic!("no status read: {:?}", self.actions));
        let Action::Http(request) = self.actions.remove(index) else {
            unreachable!()
        };
        assert!(
            request.url.ends_with(&format!("orderId={id}")),
            "{}",
            request.url
        );
        request
    }
    fn answer_gone(&mut self, id: &str, status: &str, filled: &str) {
        let read = self.take_gone_read(id);
        self.reply(
            read.id,
            &format!(
                r#"{{"code":0,"data":{{"orderId":"{id}","symbol":"BTCUSDT","qty":"3","tradeQty":"{filled}","status":"{status}"}}}}"#
            ),
        );
    }
    fn result(&self, command: u32) -> Option<Result<&String, &VenueError>> {
        self.actions.iter().rev().find_map(|a| match a {
            Action::Notice(safe_cex_engine::Notice::CommandDone { command: c, result })
                if *c == command =>
            {
                Some(Ok(result))
            }
            Action::Notice(safe_cex_engine::Notice::CommandFailed { command: c, error })
                if *c == command =>
            {
                Some(Err(error))
            }
            _ => None,
        })
    }
    fn failure(&self, command: u32) -> &VenueError {
        match self.result(command) {
            Some(Err(error)) => error,
            other => panic!("command {command} did not fail: {other:?}"),
        }
    }
    /// Fire every timer due within `ms`, leaving reads unanswered.
    fn advance(&mut self, ms: f64) {
        let until = self.now + ms;
        let mut fired = std::collections::HashSet::new();
        loop {
            let due = self.actions.iter().find_map(|a| match a {
                Action::SetTimer { timer, at_ms } if *at_ms <= until && !fired.contains(timer) => {
                    Some((*timer, *at_ms))
                }
                _ => None,
            });
            let Some((timer, at)) = due else { break };
            fired.insert(timer);
            self.now = self.now.max(at);
            self.engine.handle(self.now, Event::TimerFired { timer });
            self.pump();
        }
        self.now = until;
    }
}

fn body(request: &HttpRequest) -> &str {
    request.body.as_deref().unwrap_or("")
}

fn ready() -> (Harness, SocketId) {
    let (engine, socket) = startup();
    let mut h = Harness {
        engine,
        now: 2000.0,
        actions: Vec::new(),
    };
    h.pump();
    h.actions.clear();
    (h, socket)
}

/// `ready()` lists the BTCUSDT limit `one` (with its attached legs) and the position
/// TP/SL `protect`; Bitunix's own order census without them drops every row.
fn dropped() -> Harness {
    dropped_on().0
}

/// `dropped()` with the private socket that can still push rows.
fn dropped_on() -> (Harness, SocketId) {
    let (mut h, socket) = ready();
    h.now += 100.0;
    h.engine.handle(
        h.now,
        Event::WsMessage {
            socket,
            text: UPDATE,
        },
    );
    h.pump();
    h.advance(1500.0);
    let reads: Vec<_> = h
        .actions
        .iter()
        .filter_map(|a| match a {
            Action::Http(r) if r.url.contains("get_pending_orders") => Some(r.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(reads.len(), 2, "both order endpoints read: {:?}", h.actions);
    for read in reads {
        let body = if read.url.contains("/tpsl/") {
            r#"{"code":0,"data":[]}"#
        } else {
            r#"{"code":0,"data":{"orderList":[]}}"#
        };
        h.reply(read.id, body);
    }
    assert!(h.engine.store().order("one").is_none());
    assert!(h.engine.store().lost_order("one").is_some());
    assert!(
        h.engine
            .store()
            .lost_order("protect__position-1__tp")
            .is_some()
    );
    h.actions.clear();
    (h, socket)
}

fn page(frames: &[&[u8]]) -> Harness {
    let mut engine = support::engine(support::Options {
        key: Some("replay-key".into()),
        secret: Some("replay-secret".into()),
        ..support::Options::default()
    });
    engine.set_frame_fed().unwrap();
    let mut h = Harness {
        engine,
        now: 1000.0,
        actions: Vec::new(),
    };
    h.engine.start(h.now);
    h.pump();
    let reads: Vec<_> = h
        .actions
        .drain(..)
        .filter_map(|a| match a {
            Action::Http(r) => Some(r),
            _ => None,
        })
        .collect();
    for read in reads {
        if read.url.ends_with("/trading_pairs") {
            h.reply(read.id, PAIRS);
        } else if read.url.ends_with("/tickers") {
            h.reply(read.id, TICKERS);
        }
    }
    for frame in frames {
        h.engine.apply_frame(h.now, frame, true).unwrap();
    }
    h.pump();
    h.actions.clear();
    h
}

#[test]
fn a_dropped_open_limit_is_cancelled_on_its_own_symbol() {
    let mut h = dropped();
    h.cancel(7, "one");
    let request = h.take_cancel();
    assert!(
        body(&request).contains(r#""symbol":"BTCUSDT""#)
            && body(&request).contains(r#""orderId":"one""#),
        "{}",
        body(&request)
    );
    h.reply(
        request.id,
        r#"{"code":0,"data":{"successList":[{"orderId":"one"}],"failureList":[]}}"#,
    );
    assert!(matches!(h.result(7), Some(Ok(_))), "{:?}", h.result(7));
    assert!(h.engine.store().lost_order("one").is_none());
}

/// Bitunix's "Order not found" for a kept copy answers as it does for a listed row,
/// and the copy ends.
#[test]
fn a_dropped_row_the_venue_no_longer_has_ends_its_copy() {
    let (mut listed, _) = ready();
    // The control is a listed plain limit: attached legs would widen its cancel.
    listed
        .engine
        .store_mut()
        .remove_orders(&["one__tp", "one__sl"]);
    listed.cancel(7, "one");
    let request = listed.take_cancel();
    listed.reply(request.id, NOT_FOUND);
    assert!(listed.result(7).is_none(), "held until the status");
    listed.answer_gone("one", "CANCELED", "0");
    assert!(
        matches!(listed.result(7), Some(Ok(_))),
        "{:?}",
        listed.result(7)
    );

    let mut h = dropped();
    h.cancel(7, "one");
    let request = h.take_cancel();
    h.reply(request.id, NOT_FOUND);
    h.answer_gone("one", "CANCELED", "1");
    assert!(matches!(h.result(7), Some(Ok(_))), "{:?}", h.result(7));
    assert!(h.engine.store().lost_order("one").is_none());
    assert!(h.engine.store().order("one").is_none());
}

/// TEAL-1262: 20007 covers a fill too, so the order's own status decides.
#[test]
fn a_cancel_that_found_its_order_gone_says_what_the_status_proves() {
    use safe_cex_engine::error::ErrorCause;
    let whole = r#"{"code":20007,"msg":"Order not found"}"#;
    for answer in [NOT_FOUND, whole] {
        let mut h = ready().0;
        h.cancel(7, "one");
        let request = h.take_cancel();
        h.reply(request.id, answer);
        assert!(h.result(7).is_none(), "held until the status");
        h.answer_gone("one", "FILLED", "3");
        let error = h.failure(7);
        assert_eq!(error.outcome, Some(Outcome::Rejected), "{answer}");
        assert_eq!(error.cause_code, Some(ErrorCause::OrderGone));
        assert!(
            error.message.contains("already filled (3 of 3)"),
            "{}",
            error.message
        );
        assert_eq!(h.cancels(), 0, "never resent");
    }
}

/// An entry's fill arms its legs on the position, so one named with it is not proven gone.
#[test]
fn a_leg_named_with_its_filled_entry_is_unknown() {
    let mut h = ready().0;
    h.command(Command::CancelOrders {
        command: 7,
        ids: vec!["one".into(), "one__sl".into()],
    });
    let request = h.take_cancel();
    h.reply(request.id, NOT_FOUND);
    h.answer_gone("one", "FILLED", "3");
    h.answer_gone("one", "FILLED", "3");
    assert!(h.result(7).is_none());
    h.advance(5_000.0);
    let error = h.failure(7);
    assert_eq!(error.outcome, Some(Outcome::Unknown));
    assert_eq!(error.cause_code, None);
}

/// A part fill arms the leg too: only an explicit zero fill says it went with its entry.
#[test]
fn a_leg_of_a_cancelled_entry_is_cancelled_only_when_the_entry_never_filled() {
    for (filled, gone) in [("0", true), ("1", false), ("", false), ("?", false)] {
        let mut h = ready().0;
        h.command(Command::CancelOrders {
            command: 7,
            ids: vec!["one".into(), "one__tp".into()],
        });
        let request = h.take_cancel();
        h.reply(request.id, NOT_FOUND);
        h.answer_gone("one", "CANCELED", filled);
        h.answer_gone("one", "CANCELED", filled);
        if gone {
            assert!(matches!(h.result(7), Some(Ok(_))), "{:?}", h.result(7));
            continue;
        }
        assert!(h.result(7).is_none(), "{filled:?}: {:?}", h.result(7));
        h.advance(5_000.0);
        let error = h.failure(7);
        assert_eq!(error.outcome, Some(Outcome::Unknown), "{filled:?}");
    }
}

/// An open row or a failed read proves nothing: unknown at the bound.
#[test]
fn an_unread_status_is_unknown_and_says_to_check_fills() {
    let mut h = ready().0;
    h.cancel(7, "one");
    let request = h.take_cancel();
    h.reply(request.id, NOT_FOUND);
    h.answer_gone("one", "PART_FILLED", "1");
    h.advance(450.0);
    let read = h.take_gone_read("one");
    h.reply(read.id, r#"{"code":10001,"msg":"Network error"}"#);
    assert!(h.result(7).is_none());
    h.advance(5_000.0);
    let error = h.failure(7);
    assert_eq!(error.outcome, Some(Outcome::Unknown));
    assert_eq!(error.cause_code, None);
    assert!(
        error.message.contains("Check your fills"),
        "{}",
        error.message
    );
}

/// An unknown cancel of a kept copy is never resent: the copy stays for the census.
#[test]
fn an_unknown_cancel_of_a_dropped_row_is_not_resent() {
    let mut h = dropped();
    h.cancel(7, "one");
    let request = h.take_cancel();
    h.now += 100.0;
    h.engine.handle(
        h.now,
        Event::HttpFailed {
            request: request.id,
            error: "connection reset",
        },
    );
    h.pump();
    assert_eq!(h.failure(7).outcome, Some(Outcome::Unknown));
    h.advance(10_000.0);
    assert_eq!(h.cancels(), 0, "never resent: {:?}", h.writes());
    assert!(h.engine.store().lost_order("one").is_some());
}

#[test]
fn a_rowless_id_with_no_copy_is_refused_unsent_and_says_so_plainly() {
    let (mut h, _) = ready();
    h.cancel(9, "77");
    assert!(h.writes().is_empty(), "{:?}", h.writes());
    let error = h.failure(9);
    assert_eq!(error.outcome, Some(Outcome::NotSent));
    assert_eq!(
        error.message,
        "Order 77 isn’t among your open orders, so it wasn’t cancelled. Check Open Orders."
    );
}

/// One position TP/SL order carries both legs under one id; dropping one
/// names the leg that stays from native metadata the copy does not hold. A dropped
/// leg's copy cannot prove that route, so it stays refused unsent (AGT-71).
#[test]
fn a_dropped_protection_leg_stays_refused_unsent() {
    for id in ["protect__position-1__tp", "one__sl"] {
        let mut h = dropped();
        h.cancel(9, id);
        assert!(h.writes().is_empty(), "{id}: {:?}", h.writes());
        assert_eq!(h.failure(9).outcome, Some(Outcome::NotSent), "{id}");
        assert!(h.engine.store().lost_order(id).is_some(), "{id}");
    }
}

/// Bitunix answers no symbol-routed cancel: the caller's symbol never routes a
/// dropped row's cancel, and nothing is sent (TEAL-23).
/// A placement still creating carries a placeholder id, never a native one: its copy
/// is not sent.
#[test]
fn a_dropped_placement_still_creating_is_refused_unsent() {
    let (mut h, _) = ready();
    let id = "creating:5:0";
    let mut creating = h.engine.store().order("one").unwrap().clone();
    creating.id = id.into();
    creating.status = safe_cex_engine::model::OrderStatus::Creating;
    h.engine.store_mut().upsert_order(creating);
    h.engine.store_mut().set_orders(vec![]);
    assert!(h.engine.store().lost_order(id).is_some());
    h.cancel(9, id);
    assert!(h.writes().is_empty(), "{:?}", h.writes());
    assert_eq!(h.failure(9).outcome, Some(Outcome::NotSent));
}

#[test]
fn a_named_cancel_of_a_dropped_row_is_never_routed_by_the_name() {
    let mut h = dropped();
    h.command(Command::CancelOrdersWithSymbols {
        command: 11,
        orders: vec![CancelOrderRef {
            id: "one".into(),
            symbol: "ETHUSDT".into(),
        }],
        own_orders: false,
    });
    assert!(h.writes().is_empty(), "{:?}", h.writes());
    assert_eq!(h.failure(11).outcome, Some(Outcome::NotSent));
}

/// The page engine drops a row when a later source snapshot omits it; the user's
/// cancel of the row it still shows reaches Bitunix.
#[test]
fn a_page_engine_cancels_a_row_a_later_snapshot_dropped() {
    let (mut source, _) = ready();
    let listed = source.engine.snapshot_frame(source.now).to_vec();
    source.engine.store_mut().set_orders(vec![]);
    let without = source.engine.snapshot_frame(source.now).to_vec();
    let mut page = page(&[&listed, &without]);
    assert!(page.engine.store().order("one").is_none());
    assert!(page.engine.store().lost_order("one").is_some());
    page.cancel(7, "one");
    let request = page.take_cancel();
    assert!(
        body(&request).contains(r#""orderId":"one""#) && body(&request).contains("BTCUSDT"),
        "{}",
        body(&request)
    );
}

/// A source snapshot without its orders leaves the page engine with none loaded: a
/// rowless id is "still loading", not "not found". A row it dropped on the way still
/// reaches Bitunix from its kept copy.
#[test]
fn a_page_engine_without_its_sources_orders_says_they_are_still_loading() {
    let (mut source, _) = ready();
    let listed = source.engine.snapshot_frame(source.now).to_vec();
    source.engine.store_mut().reset_account();
    let unloaded = source.engine.snapshot_frame(source.now).to_vec();
    let mut page = page(&[&listed, &unloaded]);
    assert!(!page.engine.store().loaded().orders);
    page.cancel(9, "77");
    assert!(page.writes().is_empty(), "{:?}", page.writes());
    let error = page.failure(9);
    assert_eq!(error.outcome, Some(Outcome::NotSent));
    assert_eq!(
        error.message,
        "Open orders are still loading, so order 77 wasn’t cancelled. Try again in a moment."
    );
    page.cancel(10, "one");
    page.take_cancel();
}

const ACCEPTED: &str = r#"{"code":0,"data":{"successList":[{"orderId":"one"}],"failureList":[]}}"#;
/// The private CREATE of `one` with both attached legs, as Bitunix pushes it.
const RESTORED: &str = r#"{"ch":"order","data":{"event":"CREATE","symbol":"BTCUSDT","orderId":"one","side":"SELL","orderType":"LIMIT","qty":"3","price":"100","dealAmount":"1","tpPrice":"80","slPrice":"110"}}"#;
const TREE: [&str; 3] = ["one", "one__tp", "one__sl"];

/// Neither a row nor a kept copy of `id` is still open.
fn ended(h: &Harness, id: &str) -> bool {
    use safe_cex_engine::model::OrderStatus;
    h.engine.store().lost_order(id).is_none()
        && h.engine
            .store()
            .order(id)
            .is_none_or(|o| matches!(o.status, OrderStatus::Canceled | OrderStatus::Closed))
}

/// One native cancel of a dropped entry takes its attached legs with it: its answer ends
/// the whole kept tree, and nothing is sent for the legs.
fn dropped_tree_ends_on(answer: &str) -> Harness {
    let mut h = dropped();
    h.cancel(7, "one");
    let request = h.take_cancel();
    assert_eq!(
        body(&request).matches(r#""orderId""#).count(),
        1,
        "{}",
        body(&request)
    );
    h.reply(request.id, answer);
    if answer == NOT_FOUND {
        h.answer_gone("one", "CANCELED", "0");
    }
    assert!(h.result(7).is_some());
    for id in TREE {
        assert!(ended(&h, id), "{id} still open");
    }
    assert_eq!(h.cancels(), 0, "legs never cancelled again");
    h
}

#[test]
fn an_accepted_cancel_of_a_dropped_entry_ends_its_kept_legs() {
    let h = dropped_tree_ends_on(ACCEPTED);
    assert!(matches!(h.result(7), Some(Ok(_))), "{:?}", h.result(7));
}

#[test]
fn an_already_gone_dropped_entry_ends_its_kept_legs() {
    let h = dropped_tree_ends_on(NOT_FOUND);
    assert!(matches!(h.result(7), Some(Ok(_))), "{:?}", h.result(7));
}

/// A requested kept leg rides its entry's cancel rather than being refused.
#[test]
fn a_dropped_leg_requested_with_its_entry_rides_the_entry_cancel() {
    let mut h = dropped();
    h.command(Command::CancelOrders {
        command: 7,
        ids: TREE.map(String::from).to_vec(),
    });
    let request = h.take_cancel();
    assert_eq!(body(&request).matches(r#""orderId""#).count(), 1);
    h.reply(request.id, ACCEPTED);
    assert!(matches!(h.result(7), Some(Ok(_))), "{:?}", h.result(7));
    for id in TREE {
        assert!(ended(&h, id), "{id} still open");
    }
    assert_eq!(h.cancels(), 0);
}

/// A CREATE that restores the entry and its legs before the accepted reply: the reply
/// ends every restored row, keeping the fill the push carried.
#[test]
fn a_tree_restored_before_the_reply_ends_with_it() {
    let (mut h, socket) = dropped_on();
    h.cancel(7, "one");
    let request = h.take_cancel();
    h.now += 100.0;
    h.engine.handle(
        h.now,
        Event::WsMessage {
            socket,
            text: RESTORED,
        },
    );
    h.pump();
    for id in TREE {
        assert!(h.engine.store().order(id).is_some(), "{id} restored");
    }
    h.reply(request.id, ACCEPTED);
    assert!(matches!(h.result(7), Some(Ok(_))), "{:?}", h.result(7));
    for id in TREE {
        assert!(ended(&h, id), "{id} still open");
    }
    assert_eq!(h.engine.store().order("one").unwrap().filled, 1.0);
    assert_eq!(h.cancels(), 0);
}

/// An Unknown cancel keeps the whole kept tree for the census.
#[test]
fn an_unknown_cancel_keeps_the_dropped_tree() {
    let mut h = dropped();
    h.cancel(7, "one");
    let request = h.take_cancel();
    h.now += 100.0;
    h.engine.handle(
        h.now,
        Event::HttpFailed {
            request: request.id,
            error: "connection reset",
        },
    );
    h.pump();
    assert_eq!(h.failure(7).outcome, Some(Outcome::Unknown));
    for id in TREE {
        assert!(h.engine.store().lost_order(id).is_some(), "{id} kept");
    }
}

/// A success echo or `20007` row ends the kept tree only as valid, uniquely correlated
/// evidence for its target: a contradictory or malformed reply ends Unknown and keeps every copy.
fn dropped_tree_kept_on(answer: &str) {
    let mut h = dropped();
    h.cancel(7, "one");
    let request = h.take_cancel();
    h.reply(request.id, answer);
    assert_eq!(h.failure(7).outcome, Some(Outcome::Unknown));
    for id in TREE {
        assert!(h.engine.store().lost_order(id).is_some(), "{id} kept");
    }
    assert_eq!(h.cancels(), 0, "never resent");
}

#[test]
fn a_contradicted_not_found_row_keeps_the_dropped_tree() {
    dropped_tree_kept_on(
        r#"{"code":0,"data":{"successList":[],"failureList":[{"orderId":"one","errorCode":20007,"errorMsg":"Order not found"},{"orderId":"one","errorCode":10001,"errorMsg":"Network error"}]}}"#,
    );
}

#[test]
fn a_not_found_row_in_a_malformed_reply_keeps_the_dropped_tree() {
    dropped_tree_kept_on(
        r#"{"code":0,"data":{"successList":42,"failureList":[{"orderId":"one","errorCode":20007,"errorMsg":"Order not found"}]}}"#,
    );
}

#[test]
fn a_contradicted_success_echo_keeps_the_dropped_tree() {
    dropped_tree_kept_on(
        r#"{"code":0,"data":{"successList":[{"orderId":"one"}],"failureList":[{"orderId":"one","errorCode":20007,"errorMsg":"Order not found"}]}}"#,
    );
}

#[test]
fn a_duplicated_success_echo_keeps_the_dropped_tree() {
    dropped_tree_kept_on(
        r#"{"code":0,"data":{"successList":[{"orderId":"one"},{"orderId":"one"}],"failureList":[]}}"#,
    );
}

/// A failure row with no order identity could be the entry's own answer.
#[test]
fn an_unattributed_failure_row_keeps_the_dropped_tree() {
    dropped_tree_kept_on(
        r#"{"code":0,"data":{"successList":[{"orderId":"one"}],"failureList":[{"errorCode":10001,"errorMsg":"Network error"}]}}"#,
    );
}

/// An entry both echoed and failed is never reported Applied: it and every leg riding its
/// cancel end Unknown, not Rejected, while the kept tree stays.
#[test]
fn a_contradicted_success_echo_reports_the_tree_unknown() {
    use safe_cex_engine::write_plan::ElementResult;
    let mut h = dropped();
    h.command(Command::CancelOrders {
        command: 7,
        ids: TREE.map(String::from).to_vec(),
    });
    let request = h.take_cancel();
    h.reply(
        request.id,
        r#"{"code":0,"data":{"successList":[{"orderId":"one"}],"failureList":[{"orderId":"one","errorCode":20007,"errorMsg":"Order not found"}]}}"#,
    );
    let error = h.failure(7);
    assert_eq!(error.outcome, Some(Outcome::Unknown));
    let elements = error.elements.as_ref().expect("per-order outcomes");
    assert_eq!(elements.len(), TREE.len(), "{elements:?}");
    for element in elements.iter() {
        assert!(
            matches!(&element.result, ElementResult::Unknown { error } if error.outcome == Some(Outcome::Unknown)),
            "{element:?}"
        );
    }
    for id in TREE {
        assert!(h.engine.store().lost_order(id).is_some(), "{id} kept");
    }
    assert_eq!(h.cancels(), 0, "never resent");
}

/// A kept entry whose attached legs are still listed: asking for all three sends one
/// cancel, in either order, and its acceptance ends every row and copy.
#[test]
fn listed_legs_asked_with_their_kept_entry_ride_its_cancel() {
    for ids in [TREE, ["one__sl", "one__tp", "one"]] {
        let (mut h, _) = ready();
        let legs = h
            .engine
            .store()
            .orders()
            .iter()
            .filter(|o| o.id != "one")
            .cloned()
            .collect();
        h.engine.store_mut().set_orders(legs);
        assert!(h.engine.store().lost_order("one").is_some());
        h.command(Command::CancelOrders {
            command: 7,
            ids: ids.map(String::from).to_vec(),
        });
        let request = h.take_cancel();
        assert_eq!(body(&request).matches(r#""orderId""#).count(), 1);
        h.reply(request.id, ACCEPTED);
        assert!(
            matches!(h.result(7), Some(Ok(_))),
            "{ids:?}: {:?}",
            h.result(7)
        );
        for id in TREE {
            assert!(ended(&h, id), "{ids:?}: {id} still open");
        }
        assert_eq!(h.cancels(), 0);
    }
}
