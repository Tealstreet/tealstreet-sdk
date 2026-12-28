//! `51400` covers filled, cancelled and absent alike, so the order's own row decides how a
//! plain cancel ends (TEAL-1262).
use super::*;
use safe_cex_engine::model::OrderType;
use safe_cex_engine::{ErrorCause, Method, Outcome, VenueError};

/// Cancels `ids`, all of which OKX answers `51400`.
fn cancel_gone(e: &mut Engine<Okx>, command: Command, ids: &[&str]) -> Vec<Action> {
    for id in ids {
        let kind = if id.ends_with("_sl") {
            OrderType::StopLoss
        } else {
            OrderType::Limit
        };
        e.store_mut().upsert_order(stored(id, kind));
    }
    e.handle(5., Event::Command(command));
    let out = prepared(e, 5.);
    let rows: Vec<_> = ids
        .iter()
        .map(|id| match id.strip_suffix("_sl") {
            Some(native) => format!(r#"{{"algoId":"{native}","sCode":"51400","sMsg":"gone"}}"#),
            None => format!(r#"{{"ordId":"{id}","sCode":"51400","sMsg":"gone"}}"#),
        })
        .collect();
    reply(e, http(&out), &envelope(&rows.join(",")), 6.);
    prepared(e, 6.)
}

fn by_id(ids: &[&str]) -> Command {
    Command::CancelOrders {
        command: 2,
        ids: ids.iter().map(|id| (*id).into()).collect(),
    }
}

fn status_reads(out: &[Action]) -> Vec<&str> {
    out.iter()
        .filter_map(|action| match action {
            Action::Http(r)
                if r.method == Method::Get
                    && (r.url.contains("/trade/order?")
                        || r.url.contains("/trade/order-algo?")) =>
            {
                Some(r.url.as_str())
            }
            _ => None,
        })
        .collect()
}

fn only_failure(out: &[Action]) -> VenueError {
    let [Err(error)] = &terminals(out, 2)[..] else {
        panic!("{out:?}")
    };
    error.clone()
}

#[test]
fn a_gone_order_ends_as_its_own_row_proves() {
    for (id, state, outcome, said) in [
        ("1", "filled", Outcome::Rejected, "had already filled"),
        ("1", "live", Outcome::Unknown, "Check your fills"),
        ("91_sl", "effective", Outcome::Unknown, "already triggered"),
    ] {
        let mut e = trading_engine();
        let out = cancel_gone(&mut e, by_id(&[id]), &[id]);
        assert_eq!(terminals(&out, 2).len(), 0, "held until the status");
        let [read] = status_reads(&out)[..] else {
            panic!("one status read: {out:?}")
        };
        if id == "1" {
            assert!(read.ends_with("/api/v5/trade/order?instId=BTC-USDT-SWAP&ordId=1"));
        } else {
            assert!(read.ends_with("/api/v5/trade/order-algo?algoId=91"));
        }
        let mut out = support::gone_reads(&mut e, out, 6., state);
        if state == "live" {
            assert!(terminals(&out, 2).is_empty(), "asked again in the bound");
            let bound = out
                .iter()
                .rev()
                .find_map(|action| match action {
                    Action::SetTimer { timer, at_ms } if *at_ms == 406. => Some(*timer),
                    _ => None,
                })
                .expect("the retry timer");
            e.handle(406., Event::TimerFired { timer: bound });
            out = prepared(&mut e, 406.);
            assert_eq!(status_reads(&out).len(), 1);
            let bound = out
                .iter()
                .find_map(|action| match action {
                    Action::SetTimer { timer, at_ms } if *at_ms == 5_006. => Some(*timer),
                    _ => None,
                })
                .expect("the bound");
            e.handle(5_006., Event::TimerFired { timer: bound });
            out = prepared(&mut e, 5_006.);
        }
        let error = only_failure(&out);
        assert_eq!(error.outcome, Some(outcome), "{state}");
        assert!(error.message.contains(said), "{}", error.message);
        assert_eq!(
            error.cause_code == Some(ErrorCause::OrderGone),
            state == "filled"
        );
    }
}

/// A fill's own frame can take the row first; the row kept from when the cancel was sent
/// still names the instrument, and whether the order is an algo.
#[test]
fn a_gone_order_whose_row_already_left_is_still_read() {
    for (id, kind, answer, path) in [
        (
            "1",
            OrderType::Limit,
            r#"{"ordId":"1","sCode":"51400","sMsg":"gone"}"#,
            "/api/v5/trade/order?instId=BTC-USDT-SWAP&ordId=1",
        ),
        (
            "91_sl",
            OrderType::StopLoss,
            r#"{"algoId":"91","sCode":"51400","sMsg":"gone"}"#,
            "/api/v5/trade/order-algo?algoId=91",
        ),
    ] {
        let mut e = trading_engine();
        e.store_mut().upsert_order(stored(id, kind));
        e.handle(5., Event::Command(by_id(&[id])));
        let out = prepared(&mut e, 5.);
        e.store_mut().remove_orders(&[id]);
        reply(&mut e, http(&out), &envelope(answer), 6.);
        let out = prepared(&mut e, 6.);
        let [read] = status_reads(&out)[..] else {
            panic!("{id}: one status read: {out:?}")
        };
        assert!(read.ends_with(path), "{read}");
    }
}

/// Cancel All over many gone orders reads them one after another, and a filled one among
/// cancelled ones leaves the command unknown, with each row exact.
#[test]
fn a_cancel_all_reads_its_gone_orders_one_at_a_time() {
    let ids = ["1", "2", "3"];
    let mut e = trading_engine();
    let command = Command::CancelSymbolOrders {
        command: 2,
        symbol: "BTCUSDT".into(),
    };
    let mut out = cancel_gone(&mut e, command, &ids);
    for (index, state) in ["canceled", "filled", "canceled"].into_iter().enumerate() {
        let id = ids[index];
        assert!(terminals(&out, 2).is_empty());
        let reads = status_reads(&out);
        assert_eq!(reads.len(), 1, "{reads:?}");
        assert!(reads[0].ends_with(&format!("ordId={id}")), "{reads:?}");
        let read = out
            .iter()
            .find(|a| matches!(a, Action::Http(r) if r.url.contains("ordId=")))
            .unwrap()
            .clone();
        reply(
            &mut e,
            &read,
            &envelope(&format!(r#"{{"ordId":"{id}","state":"{state}"}}"#)),
            6.,
        );
        out = prepared(&mut e, 6.);
    }
    let error = only_failure(&out);
    assert_eq!(
        (error.outcome, error.cause_code),
        (Some(Outcome::Unknown), None)
    );
    let rows = serde_json::to_value(error.elements.as_ref().unwrap()).unwrap();
    assert_eq!(rows[0]["status"], "applied");
    assert_eq!(rows[1]["status"], "notSent");
    assert_eq!(rows[2]["status"], "applied");
}

/// Cancel All without a current order list reads OKX's own first. A listed order that fills
/// before its cancel is told apart there too.
#[test]
fn a_cancel_all_that_reads_the_list_first_proves_its_gone_order() {
    let mut e = trading_engine();
    e.store_mut().reset_account();
    e.store_mut().upsert_order(stored("1", OrderType::Limit));
    e.handle(
        5.,
        Event::Command(Command::CancelSymbolOrders {
            command: 2,
            symbol: "BTCUSDT".into(),
        }),
    );
    let mut out = Vec::new();
    let mut pending = prepared(&mut e, 5.);
    while let Some(action) = pending.pop() {
        if let Action::Http(request) = &action {
            let row = if request.url.contains("/trade/orders-pending?instId=") {
                r#"{"instId":"BTC-USDT-SWAP","ordId":"1","ordType":"limit","state":"live"}"#
            } else if request.url.contains("/trade/cancel-batch-orders") {
                r#"{"ordId":"1","sCode":"51400","sMsg":"gone"}"#
            } else if request.url.contains("/trade/order?") {
                r#"{"instId":"BTC-USDT-SWAP","ordId":"1","state":"filled"}"#
            } else {
                ""
            };
            reply(&mut e, &action, &envelope(row), 6.);
            pending.extend(prepared(&mut e, 6.));
        }
        out.push(action);
    }
    assert_eq!(status_reads(&out).len(), 1);
    let error = only_failure(&out);
    assert_eq!(error.outcome, Some(Outcome::Rejected), "{}", error.message);
    assert_eq!(error.cause_code, Some(ErrorCause::OrderGone));
}
