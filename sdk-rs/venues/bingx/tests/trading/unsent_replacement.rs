//! A moved stop whose cancel landed but whose replacement never left: the old one goes back.
use super::*;
use safe_cex_engine::error::Protection;
use safe_cex_engine::request_context::Error;
use safe_cex_engine::write_plan::ElementResult;
use safe_cex_engine::{Method, Outcome, VenueError};

/// Where a write is stopped before it leaves.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Stopped {
    /// The engine won't go on to the next call.
    Call,
    /// The engine won't issue the placement.
    Leg,
    Signing,
    /// The last check before the bytes go out.
    Release,
}
use Stopped::*;
const EACH: [Stopped; 4] = [Call, Leg, Signing, Release];
const GONE: &str = "; protection is not in place; re-place it now";
const UNPREPARED: &str = "; restoring the original order couldn’t be prepared: ";
const REFUSED: &str = r#"{"code":110411,"msg":"would immediately trigger"}"#;

impl Stopped {
    /// Stops the next `times` placements here.
    fn stop(self, h: &Harness, times: usize) {
        let refused = std::iter::repeat_n(Error::Stale, times);
        let mut refusals = h.engine.venue().trading.refusals.lock().unwrap();
        match self {
            Call => refusals.calls.extend(refused),
            Leg => refusals.legs.extend(refused),
            Signing => SIGNING_FAILURES.set(times),
            Release => RELEASE_VETOES.set(times),
        }
    }
    /// Every stop armed was used, so the case was really exercised.
    fn used(self, h: &Harness) {
        let refusals = h.engine.venue().trading.refusals.lock().unwrap();
        assert!(refusals.calls.is_empty() && refusals.legs.is_empty());
        assert_eq!(SIGNING_FAILURES.get(), 0, "{self:?}");
        assert_eq!(RELEASE_VETOES.get(), 0, "{self:?}");
    }
}

fn posts(h: &Harness) -> Vec<&str> {
    let posts = h.sent.iter().filter(|(method, ..)| *method == Method::Post);
    posts.map(|(.., body)| body.as_deref().unwrap()).collect()
}
fn failure(h: &Harness) -> &VenueError {
    assert_eq!(h.failures.len(), 1, "{:?}", h.failures);
    &h.failures[0]
}
fn unprotected(h: &Harness, at: Stopped) {
    at.used(h);
    assert!(h.requests.is_empty(), "{at:?}: {:?}", h.requests);
    let error = failure(h);
    assert!(error.message.ends_with(GONE), "{at:?}: {error:?}");
    assert_eq!(error.protection, Some(Protection::Unprotected), "{at:?}");
    assert_ne!(error.outcome, Some(Outcome::Unknown), "{at:?}");
    assert!(!error.message.contains("declined"), "{}", error.message);
    assert!(
        !error.message.contains("replacement was refused"),
        "{at:?}: {}",
        error.message
    );
}
/// The confirmed cancel is handled, but nothing that follows it has left yet.
fn cancel_answered(h: &mut Harness) {
    let id = h.requests.remove(0).id;
    let body = serde_json::json!({"code":0,"data":{"orderId":order().id,"status":"CANCELED","executedQty":"0"}});
    h.now += 1.;
    h.engine.handle(
        h.now,
        Event::HttpResponse {
            request: id,
            response: Response {
                status: 200,
                headers: "",
                body: &body.to_string(),
            },
        },
    );
}

#[test]
fn a_replacement_that_never_left_puts_the_old_stop_back_once() {
    for at in EACH {
        let mut h = guarded_stop(true);
        edit_stop(&mut h);
        at.stop(&h, 1);
        cancel_stop(&mut h);
        at.used(&h);
        let [body] = posts(&h)[..] else {
            panic!("{at:?}: {:?} {:?}", h.sent, h.failures)
        };
        let body: serde_json::Value = serde_json::from_str(body).unwrap();
        assert_eq!(body["stopPrice"].as_f64(), Some(90.0), "{at:?}: {body}");
        assert_eq!(body["type"], "STOP_MARKET", "{at:?}");
        assert_eq!(body["reduceOnly"], true, "{at:?}");
        assert!(h.failures.is_empty(), "{at:?}: settled before the answer");
        placed_stop(&mut h);
        assert!(h.requests.is_empty(), "{at:?}");
        assert_eq!(posts(&h).len(), 1, "{at:?}: put back once");
        let error = failure(&h);
        assert!(
            error
                .message
                .ends_with("; your original order was put back"),
            "{at:?}: {error:?}"
        );
        assert!(
            !error.message.contains("was refused"),
            "{at:?}: {}",
            error.message
        );
        assert_eq!(error.protection, Some(Protection::Restored), "{at:?}");
        let rows = error
            .elements
            .as_ref()
            .expect("the cancel and the replacement");
        assert_eq!(rows.len(), 2, "{at:?}: {rows:?}");
        assert!(
            matches!(rows[1].result, ElementResult::NotSent { .. }),
            "{at:?}: the put-back is not the replacement: {rows:?}"
        );
        assert_ne!(error.outcome, Some(Outcome::Unknown), "{at:?}");
    }
}

#[test]
fn a_put_back_that_never_left_either_keeps_both_reasons() {
    for at in EACH {
        let mut h = guarded_stop(true);
        edit_stop(&mut h);
        at.stop(&h, 2);
        cancel_stop(&mut h);
        assert!(posts(&h).is_empty(), "{at:?}");
        assert!(failure(&h).message.contains(UNPREPARED), "{at:?}");
        unprotected(&h, at);
    }
}

/// BingX refused the replacement, so the result still says so; the put-back never left.
#[test]
fn a_put_back_that_never_left_after_a_refusal_keeps_the_refusal() {
    for at in EACH {
        let mut h = guarded_stop(true);
        edit_stop(&mut h);
        cancel_stop(&mut h);
        at.stop(&h, 1);
        h.reply(REFUSED);
        at.used(&h);
        assert_eq!(posts(&h).len(), 1, "{at:?}: only the refused replacement");
        assert!(h.requests.is_empty(), "{at:?}");
        let error = failure(&h);
        for part in [
            "is unprotected",
            "replacement was refused",
            "would immediately trigger",
            UNPREPARED,
        ] {
            let said = error.message.matches(part).count();
            assert_eq!(said, 1, "{at:?}: {part} in {}", error.message);
        }
        assert_eq!(error.protection, Some(Protection::Unprotected), "{at:?}");
        assert_ne!(error.outcome, Some(Outcome::Unknown), "{at:?}");
    }
}

#[test]
fn a_put_back_bingx_refuses_or_leaves_unclear_is_never_resent() {
    for at in EACH {
        for refused in [true, false] {
            let mut h = guarded_stop(true);
            edit_stop(&mut h);
            at.stop(&h, 1);
            cancel_stop(&mut h);
            if refused {
                h.reply(REFUSED);
                let error = failure(&h);
                assert!(
                    error.message.contains("; putting it back failed too: "),
                    "{at:?}: {error:?}"
                );
                unprotected(&h, at);
            } else {
                h.failed();
                let error = failure(&h);
                assert_eq!(error.outcome, Some(Outcome::Unknown), "{at:?}: {error:?}");
                assert_eq!(error.protection, None, "{at:?}: {error:?}");
                assert!(error.message.contains("check protection"), "{error:?}");
            }
            assert!(h.requests.is_empty(), "{at:?}");
            assert_eq!(posts(&h).len(), 1, "{at:?}: never resent");
        }
    }
}

/// The old order filled or changed after its cancel was confirmed: it is not whole any more.
#[test]
fn an_order_that_filled_during_the_move_is_not_put_back() {
    for at in [Signing, Release] {
        let mut h = guarded_stop(true);
        edit_stop(&mut h);
        cancel_answered(&mut h);
        h.engine.store_mut().update_order(&order().id, |o| {
            o.filled = 0.25;
            o.remaining = o.amount - 0.25;
        });
        at.stop(&h, 1);
        h.collect();
        assert!(posts(&h).is_empty(), "{at:?}");
        unprotected(&h, at);
    }
}

/// TP/SL seen on the old order, or its row dropped with that unread: a bare copy could lose it,
/// and no read may follow an unsent write.
#[test]
fn an_order_whose_tp_sl_is_in_doubt_is_not_put_back() {
    let dropped = Trading::default().export_venue_state(true);
    let dropped = format!("venue-state:{}", serde_json::to_string(&dropped).unwrap());
    for at in [Signing, Release] {
        for seen in ["linked:", dropped.as_str()] {
            let mut h = guarded_stop(true);
            edit_stop(&mut h);
            cancel_answered(&mut h);
            h.engine.handle(
                h.now,
                Event::WsMessage {
                    socket: SocketId(1),
                    text: seen,
                },
            );
            at.stop(&h, 1);
            h.collect();
            at.used(&h);
            assert!(posts(&h).is_empty(), "{at:?}");
            assert!(h.requests.is_empty(), "{at:?}: {:?}", h.requests);
            let error = failure(&h);
            assert_eq!(error.protection, None, "{at:?}: {error:?}");
            assert!(
                error
                    .message
                    .contains("its replacement was not placed. Attached protection"),
                "{at:?}: {error:?}"
            );
        }
    }
}

/// Neither a closing limit nor a stop replaced in parts has a whole copy to put back.
#[test]
fn a_closing_limit_or_split_stop_that_never_left_puts_nothing_back() {
    for at in EACH {
        let mut h = closing_limit();
        at.stop(&h, 1);
        cancel_limit(&mut h);
        assert!(posts(&h).is_empty(), "{at:?}");
        unprotected(&h, at);

        let mut stop = order();
        stop.kind = OrderType::StopLoss;
        stop.side = OrderSide::Sell;
        stop.price = 90.0;
        stop.reduce_only = true;
        stop.client_order_id = None;
        stop.trigger_type = Some(StopTriggerType::MarkPrice);
        let mut native = market();
        native.limits.amount.max = stop.amount / 2.0;
        let mut h = Harness::new(Some((stop, "TRIGGER_MARKET")));
        h.engine.store_mut().set_markets(vec![native]);
        h.engine.store_mut().set_positions(vec![position()]);
        edit_stop(&mut h);
        at.stop(&h, 1);
        cancel_stop(&mut h);
        assert!(posts(&h).is_empty(), "{at:?}");
        unprotected(&h, at);
    }
}
