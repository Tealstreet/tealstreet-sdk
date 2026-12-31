//! TEAL-1104: one Bitunix order holds both legs of a TP/SL. Cancelling one leg edits it out of
//! that order, so the other never leaves the venue; it used to be cancelled and put back.
mod support;
use safe_cex_engine::model::*;
use safe_cex_engine::test_support::{prepared_actions, prepared_now};
use safe_cex_engine::{
    Action, Command, Event, HttpRequest, Method, Notice, Outcome, SocketId, VenueError,
};
use support::*;

const TP: &str = "protect__position-1__tp";
const SL: &str = "protect__position-1__sl";
const NULL_ACK: &str = r#"{"code":0,"data":{"orderId":null,"clientId":null},"msg":"Success"}"#;
const ID_ACK: &str = r#"{"code":0,"data":{"orderId":"protect","clientId":null},"msg":"Success"}"#;

/// The pending list with the legs given, as Bitunix answers it: a removed leg's price is null.
fn listed(tp: Option<&str>, sl: Option<&str>) -> String {
    serde_json::json!({"code":0,"data":[{"id":"protect","positionId":"position-1",
        "symbol":"BTCUSDT","tpPrice":tp,"slPrice":sl,"tpQty":"0.01","slQty":"0.01",
        "tpStopType":"LAST_PRICE","slStopType":"MARK_PRICE"}],"msg":"Success"})
    .to_string()
}

struct Cancel {
    e: TestEngine,
    socket: SocketId,
    write: HttpRequest,
    keep: &'static str,
    now: f64,
}

/// Asks to cancel `drop` alone; the one write it sends is held in `write`.
fn cancel(sized: bool, drop: &'static str) -> Cancel {
    let (mut e, socket) = startup();
    if sized {
        event(&mut e, socket, TPSL_SIZED);
    }
    prepared_now(&mut e);
    e.handle(
        1.0,
        Event::Command(Command::CancelOrders {
            command: 1,
            ids: vec![drop.into()],
        }),
    );
    let mut sent = requests(&mut e);
    assert_eq!(sent.len(), 1, "{sent:?}");
    let keep = if drop == TP { SL } else { TP };
    Cancel {
        e,
        socket,
        write: sent.remove(0),
        keep,
        now: 100.0,
    }
}

impl Cancel {
    fn status(&self, id: &str) -> OrderStatus {
        self.e.store().order(id).unwrap().status
    }
    fn answer(&mut self, id: safe_cex_engine::RequestId, body: &str) -> Vec<Action> {
        self.e.handle(
            self.now,
            Event::HttpResponse {
                request: id,
                response: safe_cex_engine::Response {
                    status: 200,
                    headers: "",
                    body,
                },
            },
        );
        self.settled()
    }
    /// The kept leg stays open and nothing but the one edit is ever written.
    fn settled(&mut self) -> Vec<Action> {
        let actions = prepared_actions(&mut self.e, self.now);
        assert!(
            !actions
                .iter()
                .any(|a| matches!(a, Action::Http(r) if r.method != Method::Get)),
            "{actions:?}"
        );
        assert_eq!(self.status(self.keep), OrderStatus::Open);
        actions
    }
    /// Fires the wait before the next read.
    fn wait(&mut self, actions: &[Action]) -> Vec<Action> {
        let at = self.now + 500.0;
        let timer = actions
            .iter()
            .find_map(|a| match a {
                Action::SetTimer { timer, at_ms } if *at_ms == at => Some(*timer),
                _ => None,
            })
            .expect("a wait before another read");
        self.now = at;
        self.e.handle(at, Event::TimerFired { timer });
        self.settled()
    }
}

fn read(actions: &[Action]) -> HttpRequest {
    actions
        .iter()
        .find_map(|a| match a {
            Action::Http(r)
                if r.url.contains("/tpsl/get_pending_orders?")
                    && r.url.contains("symbol=BTCUSDT") =>
            {
                Some(r.clone())
            }
            _ => None,
        })
        .unwrap_or_else(|| panic!("a pending TP/SL read: {actions:?}"))
}

fn result(actions: &[Action]) -> Result<String, VenueError> {
    actions
        .iter()
        .find_map(|a| match a {
            Action::Notice(Notice::CommandDone { command: 1, result }) => Some(Ok(result.clone())),
            Action::Notice(Notice::CommandFailed { command: 1, error }) => Some(Err(error.clone())),
            _ => None,
        })
        .unwrap_or_else(|| panic!("command completion: {actions:?}"))
}

fn after(drop: &str) -> String {
    if drop == TP {
        listed(None, Some("100000"))
    } else {
        listed(Some("90000"), None)
    }
}

#[test]
fn cancelling_one_leg_edits_it_out_and_never_cancels_the_order() {
    for (sized, drop) in [(false, TP), (false, SL), (true, TP), (true, SL)] {
        let mut c = cancel(sized, drop);
        let body: serde_json::Value =
            serde_json::from_str(c.write.body.as_deref().unwrap()).unwrap();
        let mut want = if drop == TP {
            serde_json::json!({"slPrice":"100000","slStopType":"MARK_PRICE"})
        } else {
            serde_json::json!({"tpPrice":"90000","tpStopType":"LAST_PRICE"})
        };
        let leg = if drop == TP { "sl" } else { "tp" };
        let path = if sized {
            want["orderId"] = "protect".into();
            want[format!("{leg}Qty")] = "0.01".into();
            want[format!("{leg}OrderType")] = "MARKET".into();
            "/futures/tpsl/modify_order"
        } else {
            // A whole TP/SL stays whole: named by its position, without a size.
            want["symbol"] = "BTCUSDT".into();
            want["positionId"] = "position-1".into();
            "/futures/tpsl/position/modify_order"
        };
        assert!(c.write.url.ends_with(path), "{}", c.write.url);
        assert_eq!(body, want);
        assert_eq!(c.status(c.keep), OrderStatus::Open);
        assert_eq!(c.status(drop), OrderStatus::Canceling);

        let kept = c.e.store().order(c.keep).unwrap().clone();
        let actions = c.answer(c.write.id, if sized { ID_ACK } else { NULL_ACK });
        let actions = c.answer(read(&actions).id, &after(drop));
        assert!(result(&actions).is_ok(), "{actions:?}");
        assert_eq!(c.status(drop), OrderStatus::Canceled);
        let still = c.e.store().order(c.keep).unwrap();
        assert_eq!(
            (still.price, still.amount, still.reduce_only),
            (kept.price, kept.amount, kept.reduce_only)
        );
    }
}

/// The venue can list a change late, or a read can come back unreadable.
#[test]
fn a_late_or_failed_read_is_read_again() {
    for drop in [TP, SL] {
        for first in [
            listed(Some("90000"), Some("100000")),
            r#"{"code":0,"data":[]}"#.to_owned(),
            r#"{"code":10001,"msg":"Network error"}"#.to_owned(),
            "not json".to_owned(),
        ] {
            let mut c = cancel(false, drop);
            let mut actions = c.answer(c.write.id, NULL_ACK);
            for _ in 0..3 {
                actions = c.answer(read(&actions).id, &first);
                actions = c.wait(&actions);
            }
            let actions = c.answer(read(&actions).id, &after(drop));
            assert!(result(&actions).is_ok(), "{first}: {actions:?}");
            assert_eq!(c.status(drop), OrderStatus::Canceled);
        }
    }
}

/// Absence proves nothing: the removal stays Unknown, says so, and the other leg stays listed.
#[test]
fn an_unproven_removal_stays_unknown_and_names_the_leg_that_stays() {
    for (drop, text) in [(TP, "kept your stop"), (SL, "kept your take profit")] {
        for body in [
            r#"{"code":0,"data":[]}"#.to_owned(),
            listed(Some("90000"), Some("100000")),
            listed(None, None),
            after(drop).replace("protect", "other"),
            after(drop).replace("BTCUSDT", "ETHUSDT"),
        ] {
            let mut c = cancel(false, drop);
            let mut actions = c.answer(c.write.id, NULL_ACK);
            for _ in 0..3 {
                actions = c.answer(read(&actions).id, &body);
                actions = c.wait(&actions);
            }
            let actions = c.answer(read(&actions).id, &body);
            let error = result(&actions).expect_err("never success without proof");
            assert_eq!(error.outcome, Some(Outcome::Unknown), "{body}");
            assert!(error.message.contains(text), "{}", error.message);
            assert_eq!(c.status(drop), OrderStatus::Open);
        }
    }
    let mut c = cancel(false, TP);
    let actions = c.answer(c.write.id, NULL_ACK);
    c.e.handle(
        c.now,
        Event::HttpFailed {
            request: read(&actions).id,
            error: "timeout",
        },
    );
    let actions = c.settled();
    let error = result(&actions).expect_err("a lost read proves nothing");
    assert_eq!(error.outcome, Some(Outcome::Unknown));
}

/// An ended status proves a whole cancel (TEAL-1147), never that one leg was removed: only the
/// list showing the kept leg alone does.
#[test]
fn an_ended_status_proves_a_whole_cancel_but_not_a_removed_leg() {
    for status in ["CANCELED", "SYSTEM_CANCELED"] {
        let row = |body: String| {
            let mut row: serde_json::Value = serde_json::from_str(&body).unwrap();
            row["data"][0]["status"] = status.into();
            row
        };
        for drop in [TP, SL] {
            let mut c = cancel(false, drop);
            let mut actions = c.answer(c.write.id, NULL_ACK);
            let both = row(listed(Some("90000"), Some("100000"))).to_string();
            for _ in 0..3 {
                actions = c.answer(read(&actions).id, &both);
                actions = c.wait(&actions);
            }
            let actions = c.answer(read(&actions).id, &both);
            let error = result(&actions).expect_err("both legs are still listed");
            assert_eq!(error.outcome, Some(Outcome::Unknown), "{status} {drop}");
        }

        let (mut e, _) = startup();
        prepared_now(&mut e);
        let ids = vec![TP.into(), SL.into()];
        e.handle(
            1.0,
            Event::Command(Command::CancelOrders { command: 1, ids }),
        );
        let write = requests(&mut e).remove(0);
        assert!(write.url.ends_with("/tpsl/cancel_order"), "{}", write.url);
        reply(&mut e, write.id, ID_ACK);
        let read = requests(&mut e).remove(0);
        assert!(
            read.url.contains("/tpsl/get_history_orders?"),
            "{}",
            read.url
        );
        let ended = row(listed(Some("90000"), Some("100000")))["data"].clone();
        let history = serde_json::json!({"code":0,"msg":"Success",
            "data":{"total":"1","orderList":ended}});
        reply(&mut e, read.id, &history.to_string());
        let actions = prepared_now(&mut e);
        assert!(result(&actions).is_ok(), "{status}: {actions:?}");
    }
}

#[test]
fn a_refused_or_unreadable_edit_leaves_both_legs() {
    for (body, outcome) in [
        (r#"{"code":30001,"msg":"refused"}"#, Outcome::Rejected),
        // TEAL-1147 counts this as cancelled, but here the leg to keep would be gone too.
        (
            r#"{"code":20007,"msg":"Order not found"}"#,
            Outcome::Rejected,
        ),
        (r#"{"code":0,"data":null}"#, Outcome::Unknown),
        (r#"{"code":0,"data":{}}"#, Outcome::Unknown),
        (
            r#"{"code":0,"data":{"orderId":"other","clientId":null}}"#,
            Outcome::Unknown,
        ),
    ] {
        for sized in [false, true] {
            let mut c = cancel(sized, TP);
            let actions = c.answer(c.write.id, body);
            let error = result(&actions).expect_err("nothing was removed");
            assert_eq!(error.outcome, Some(outcome), "{body}");
            assert_eq!(c.status(TP), OrderStatus::Open);
        }
    }
}

/// The edit's own push names only the leg that stays; the other must not come back from memory.
#[test]
fn the_edits_push_does_not_list_the_removed_leg_again() {
    let mut c = cancel(false, TP);
    let actions = c.answer(c.write.id, NULL_ACK);
    let push = r#"{"ch":"tpsl","data":{"event":"UPDATE","symbol":"BTCUSDT","orderId":"protect","positionId":"position-1","side":"BUY","status":"NEW","type":"POSITION_TPSL","slPrice":"100000","slQty":"0.01","slStopType":"MARK_PRICE"}}"#;
    event(&mut c.e, c.socket, push);
    assert_eq!(c.status(TP), OrderStatus::Canceling);
    let actions = c.answer(read(&actions).id, &after(TP));
    assert!(result(&actions).is_ok());
    event(&mut c.e, c.socket, push);
    assert_eq!(c.status(TP), OrderStatus::Canceled);
    assert_eq!(c.status(SL), OrderStatus::Open);
}

/// The stop's own cancel waits until the first removal settles, then ends the whole order.
#[test]
fn cancelling_the_other_leg_too_ends_the_order_once_the_first_settled() {
    let mut c = cancel(false, TP);
    let actions = c.answer(c.write.id, NULL_ACK);
    let first = read(&actions);
    let stop = |c: &mut Cancel, command| {
        c.e.handle(
            c.now,
            Event::Command(Command::CancelOrders {
                command,
                ids: vec![SL.into()],
            }),
        );
        prepared_now(&mut c.e)
    };
    let held = stop(&mut c, 2);
    assert!(!held.iter().any(|a| matches!(a, Action::Http(_))));
    assert!(
        !held
            .iter()
            .any(|a| matches!(a, Action::Notice(Notice::CommandFailed { .. })))
    );
    reply(&mut c.e, first.id, &after(TP));
    let sent = prepared_now(&mut c.e);
    assert!(result(&sent).is_ok());
    assert!(sent.iter().any(|a| matches!(
        a,
        Action::Http(r) if r.method == Method::Post && r.url.ends_with("/tpsl/cancel_order")
    )));
}

/// The venue ending the whole order meanwhile proves the removal too.
#[test]
fn the_orders_own_cancellation_proves_the_removal() {
    let mut c = cancel(false, TP);
    let actions = c.answer(c.write.id, NULL_ACK);
    event(
        &mut c.e,
        c.socket,
        r#"{"ch":"tpsl","data":{"event":"CLOSE","symbol":"BTCUSDT","orderId":"protect","positionId":"position-1","status":"CANCELED"}}"#,
    );
    reply(&mut c.e, read(&actions).id, r#"{"code":0,"data":[]}"#);
    assert!(result(&prepared_now(&mut c.e)).is_ok());
    assert_eq!(c.status(TP), OrderStatus::Canceled);
    assert_eq!(c.status(SL), OrderStatus::Canceled);
}

/// The edit restates the kept price, so it must not undo a move of it still in flight,
/// whether an edit of this order or a new whole stop on the position.
#[test]
fn a_leg_is_not_removed_while_the_other_is_being_moved() {
    for placed in [false, true] {
        let (mut e, socket) = startup();
        let whole = TPSL_SIZED.replace(r#""type":"TPSL""#, r#""type":"POSITION_TPSL""#);
        event(&mut e, socket, &whole);
        prepared_now(&mut e);
        e.handle(
            101.0,
            Event::Command(if placed {
                let mut stop: PlaceOrderOpts = serde_json::from_str(
                    r#"{"symbol":"BTCUSDT","type":"limit","side":"buy","price":101000,"amount":0}"#,
                )
                .unwrap();
                stop.kind = OrderType::StopLoss;
                Command::PlaceOrders {
                    command: 3,
                    orders: vec![stop],
                }
            } else {
                Command::AmendOrder {
                    command: 3,
                    id: SL.into(),
                    price: Some(101000.0),
                    amount: None,
                }
            }),
        );
        let write = (0..10)
            .find_map(|_| {
                let mut write = None;
                for r in requests(&mut e) {
                    let body = if r.method == Method::Post {
                        write = Some(r);
                        continue;
                    } else if r.url.contains("get_pending_positions") {
                        POSITIONS
                    } else if r.url.contains("/tpsl/") {
                        TPSL
                    } else {
                        r#"{"code":0,"data":{"orderList":[]}}"#
                    };
                    reply(&mut e, r.id, body);
                }
                write
            })
            .expect("the stop's move");
        assert!(write.body.as_deref().unwrap().contains("101000"));
        e.handle(
            102.0,
            Event::Command(Command::CancelOrders {
                command: 1,
                ids: vec![TP.into()],
            }),
        );
        let actions = prepared_now(&mut e);
        assert!(!actions.iter().any(|a| matches!(a, Action::Http(_))));
        assert_eq!(e.store().order(TP).unwrap().status, OrderStatus::Open);
        // An edit holds the cancel back until its answer; a placement refuses it.
        let ended = actions.iter().any(|a| {
            matches!(
                a,
                Action::Notice(
                    Notice::CommandDone { command: 1, .. }
                        | Notice::CommandFailed { command: 1, .. }
                )
            )
        });
        assert_eq!(ended, placed, "{actions:?}");
        if placed {
            let error = result(&actions).expect_err("the stop is still moving");
            assert_eq!(error.outcome, Some(Outcome::NotSent));
            assert!(error.message.contains("still being changed"), "{error:?}");
        }
    }
}
