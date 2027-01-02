// Documented BloFin REST and private-channel payload shapes.
mod support;
use safe_cex_engine::{Action, Event};
use support::*;

/// Native cadence of the venue's recurring account poll; policy scales it.
const POLL_MS: f64 = 10_000.0;

#[test]
fn startup_authenticates_and_loads_account_atomically() {
    let mut h = Harness::new();
    let headers = &h
        .pending
        .iter()
        .find(|r| r.url.ends_with("margin-mode"))
        .unwrap()
        .headers;
    for name in [
        "ACCESS-KEY",
        "ACCESS-NONCE",
        "ACCESS-PASSPHRASE",
        "ACCESS-TIMESTAMP",
        "ACCESS-SIGN",
    ] {
        assert!(headers.iter().any(|(k, _)| *k == name));
    }
    h.handle(0.0, Event::WsOpened { socket: h.private });
    h.collect();
    assert!(
        h.actions
            .iter()
            .any(|a| matches!(a,Action::WsSend{text,..}if text.contains("\"op\":\"login\"")))
    );
    h.ws(r#"{"event":"login","code":"0","msg":""}"#);
    assert_eq!(
        h.actions
            .iter()
            .filter(|a| matches!(a,Action::WsSend{text,..}if text.contains("\"subscribe\"")))
            .count(),
        5
    );
    h.seed();
    let b = h.e.store().balance();
    assert_eq!(
        (b.used, b.free, b.total, b.upnl),
        (0.72, 1009.78, 1010.0, 0.5)
    );
    let p = &h.e.store().positions()[0];
    assert_eq!(p.contracts, 0.004);
    assert_eq!(p.notional, 240.0);
    assert_eq!(h.e.store().setting("BTCUSDT").unwrap().leverage, 20.0);
    assert!(
        h.e.store().loaded().orders
            && h.e.store().loaded().balance
            && h.e.store().loaded().positions
    );
}
#[test]
fn cumulative_fills_emit_execution_deltas_and_prices_once() {
    let mut h = Harness::new();
    h.open_private();
    h.seed();
    h.e.take_frame(0.0);
    let event = |qty: &str, average: &str, state: &str| {
        format!(
            r#"{{"arg":{{"channel":"orders"}},"data":[{{"instId":"BTC-USDT","orderCategory":"normal","orderId":"123","orderType":"limit","side":"buy","size":"10","price":"60000","createTime":"1","filledSize":"{qty}","averagePrice":"{average}","state":"{state}"}}]}}"#
        )
    };
    h.ws(&event("0.1", "100", "partially_filled"));
    h.ws(&event("0.3", "120", "partially_filled"));
    h.ws(&event("0.3", "120", "partially_filled"));
    h.ws(&event("0.2", "110", "partially_filled"));
    h.ws(&event("0.5", "140", "filled"));
    h.ws(&event("0.5", "140", "filled"));
    h.ws(&event("0.3", "120", "partially_filled"));
    let fills = executions(h.e.take_frame(2.0).unwrap());
    assert_eq!(fills, [(100.0, 0.0001), (130.0, 0.0002), (170.0, 0.0002)]);
    assert_eq!(
        h.e.store().orders()[0].status,
        safe_cex_engine::model::OrderStatus::Closed
    );
}

#[test]
fn a_fill_reported_after_a_limit_change_keeps_its_exact_price() {
    let mut h = Harness::new();
    h.open_private();
    h.seed();
    h.e.take_frame(0.0);
    // It bought at 130, and its limit was lowered to 110 before the report.
    for (limit, qty, average) in [("130", "0.1", "100"), ("110", "0.3", "120")] {
        h.ws(&format!(
            r#"{{"arg":{{"channel":"orders"}},"data":[{{"instId":"BTC-USDT","orderCategory":"normal","orderId":"123","orderType":"limit","side":"buy","size":"10","price":"{limit}","createTime":"1","filledSize":"{qty}","averagePrice":"{average}","state":"partially_filled"}}]}}"#
        ));
    }
    let fills = executions(h.e.take_frame(2.0).unwrap());
    assert_eq!(fills, [(100.0, 0.0001), (130.0, 0.0002)]);
}

#[test]
fn a_fill_priced_from_running_averages_has_no_binary_noise() {
    let mut h = Harness::new();
    h.open_private();
    h.seed();
    h.e.take_frame(0.0);
    for (qty, average) in [("41", "60321.4132"), ("42", "60321.420028571428571429")] {
        h.ws(&format!(
            r#"{{"arg":{{"channel":"orders"}},"data":[{{"instId":"BTC-USDT","orderCategory":"normal","orderId":"123","orderType":"limit","side":"buy","size":"100","price":"60000","createTime":"1","filledSize":"{qty}","averagePrice":"{average}","state":"partially_filled"}}]}}"#
        ));
    }
    assert_eq!(
        executions(h.e.take_frame(2.0).unwrap()),
        [(60321.4132, 0.041), (60321.7, 0.001)]
    );
}

#[test]
fn new_live_fill_survives_protocol_clock_corrections_in_both_directions() {
    for jump in [0., 7_200_000., -7_200_000.] {
        const START: f64 = 1_800_000_000_000.;
        let mut h = Harness::new_at(START);
        h.open_private();
        h.seed();
        h.e.take_frame(START);
        assert!(h.e.sync_host_time(START, START));
        let utc = START + jump;
        let raw = START + 100.;
        assert!(h.e.sync_host_time(raw, utc + 100.));
        // Correcting the boundary must not turn an older terminal prefix into
        // a live fill. Forward sleep recovery keeps the original UTC floor.
        let session_start = START + jump.min(0.);
        let historical = startup_execution(
            "old-before-start",
            1,
            60000,
            session_start - 1000.,
            session_start - 500.,
            "filled",
        );
        h.handle(
            raw,
            Event::WsMessage {
                socket: h.private,
                text: &historical,
            },
        );
        h.collect();
        assert!(
            h.e.take_frame(raw)
                .map(executions)
                .unwrap_or_default()
                .is_empty()
        );
        let text = startup_execution(
            "new-after-sync",
            1,
            60000,
            utc,
            utc + 50.,
            "partially_filled",
        );
        h.handle(
            raw,
            Event::WsMessage {
                socket: h.private,
                text: &text,
            },
        );
        h.collect();
        let fills = h.e.take_frame(raw).map(executions).unwrap_or_default();
        assert_eq!(fills, [(60000., 0.001)], "UTC correction {jump}");
        // An identical echo cannot replay the fill.
        h.handle(
            raw,
            Event::WsMessage {
                socket: h.private,
                text: &text,
            },
        );
        h.collect();
        assert!(
            h.e.take_frame(raw)
                .map(executions)
                .unwrap_or_default()
                .is_empty()
        );
    }
}
#[test]
fn temporary_clock_rollback_cannot_replay_an_unseen_historical_fill() {
    const START: f64 = 1_800_000_000_000.;
    for rollback in [false, true] {
        let mut h = Harness::new_at(START);
        h.open_private();
        h.seed();
        h.e.take_frame(START);
        assert!(h.e.sync_host_time(START, START));
        if rollback {
            let raw = START + 100.;
            assert!(h.e.sync_host_time(raw, raw - 7_200_000.));
            // Deliver a row older than either boundary while the temporary
            // calibration is active, exercising the lazy execution-clock path.
            let quiet = startup_execution(
                "older-than-rollback",
                1,
                60000,
                START - 10_800_000.,
                START - 10_799_000.,
                "filled",
            );
            h.handle(
                raw,
                Event::WsMessage {
                    socket: h.private,
                    text: &quiet,
                },
            );
            h.collect();
            assert!(
                h.e.take_frame(raw)
                    .map(executions)
                    .unwrap_or_default()
                    .is_empty()
            );
        }
        let raw = START + 200.;
        assert!(h.e.sync_host_time(raw, raw));
        let delayed = startup_execution(
            "unseen-before-session",
            1,
            60000,
            START - 3_600_000.,
            START - 3_599_000.,
            "filled",
        );
        h.handle(
            raw,
            Event::WsMessage {
                socket: h.private,
                text: &delayed,
            },
        );
        h.collect();
        assert!(
            h.e.take_frame(raw)
                .map(executions)
                .unwrap_or_default()
                .is_empty(),
            "temporary rollback {rollback} must not emit historical cumulative fills"
        );
    }
}

#[test]
fn corrected_clock_then_frozen_sleep_preserves_proven_live_order_suffix() {
    const START: f64 = 1_800_000_000_000.;
    let true_start = START - 7_200_000.;
    for (sleep, fill_after_capture) in [(false, false), (true, true), (true, false)] {
        let mut h = Harness::new_at(START);
        h.open_private();
        h.seed();
        h.e.take_frame(START);
        assert!(h.e.sync_host_time(START, START));
        assert!(h.e.sync_host_time(START + 100., true_start + 100.));
        let first = startup_execution(
            "proven-live",
            1,
            60000,
            true_start + 1.,
            true_start + 50.,
            "partially_filled",
        );
        h.handle(
            START + 100.,
            Event::WsMessage {
                socket: h.private,
                text: &first,
            },
        );
        h.collect();
        assert_eq!(
            h.e.take_frame(START + 100.)
                .map(executions)
                .unwrap_or_default(),
            [(60000., 0.001)]
        );
        let utc = if sleep {
            START + 200.
        } else {
            true_start + 200.
        };
        assert!(h.e.sync_host_time(START + 200., utc));
        let updated = if fill_after_capture {
            START + 150.
        } else if sleep {
            true_start + 3_600_000. + 50.
        } else {
            true_start + 150.
        };
        // An unpriceable observation must not consume proven live quantity as a
        // historical floor when the clock has moved past its updateTime: it is a
        // live fill, announced once without a price.
        let unpriceable = startup_execution(
            "proven-live",
            2,
            0,
            true_start + 1.,
            updated,
            "partially_filled",
        );
        h.handle(
            START + 200.,
            Event::WsMessage {
                socket: h.private,
                text: &unpriceable,
            },
        );
        h.collect();
        assert_eq!(
            h.e.take_frame(START + 200.)
                .map(executions)
                .unwrap_or_default(),
            [(0., 0.001)],
            "sleep={sleep}, fill_after_capture={fill_after_capture}"
        );
        // The same quantity priced late announces nothing, but starts the next fill.
        let late = startup_execution(
            "proven-live",
            2,
            60000,
            true_start + 1.,
            updated,
            "partially_filled",
        );
        h.handle(
            START + 200.,
            Event::WsMessage {
                socket: h.private,
                text: &late,
            },
        );
        h.collect();
        assert!(
            h.e.take_frame(START + 200.)
                .map(executions)
                .unwrap_or_default()
                .is_empty()
        );
        let suffix = startup_execution(
            "proven-live",
            3,
            60100,
            true_start + 1.,
            updated,
            "partially_filled",
        );
        h.handle(
            START + 200.,
            Event::WsMessage {
                socket: h.private,
                text: &suffix,
            },
        );
        h.collect();
        assert_eq!(
            h.e.take_frame(START + 200.)
                .map(executions)
                .unwrap_or_default(),
            [(60300., 0.001)],
            "sleep={sleep}, fill_after_capture={fill_after_capture}"
        );
        h.handle(
            START + 200.,
            Event::WsMessage {
                socket: h.private,
                text: &suffix,
            },
        );
        h.collect();
        assert!(
            h.e.take_frame(START + 200.)
                .map(executions)
                .unwrap_or_default()
                .is_empty()
        );
        // Provenance belongs to this order. An unseen old terminal order must
        // still remain historical after the same correction/sleep sequence.
        let old = startup_execution(
            "unseen-before-session",
            1,
            60000,
            true_start - 1000.,
            true_start - 500.,
            "filled",
        );
        h.handle(
            START + 200.,
            Event::WsMessage {
                socket: h.private,
                text: &old,
            },
        );
        h.collect();
        assert!(
            h.e.take_frame(START + 200.)
                .map(executions)
                .unwrap_or_default()
                .is_empty()
        );
    }
}

#[test]
fn authenticated_open_order_keeps_its_first_fill_after_clock_correction_and_sleep() {
    const START: f64 = 1_800_000_000_000.;
    let true_start = START - 7_200_000.;
    for (sleep, fill_after_capture) in [(false, false), (true, true), (true, false)] {
        let mut h = Harness::new_at(START);
        h.open_private();
        h.seed();
        h.e.take_frame(START);
        assert!(h.e.sync_host_time(START, START));
        assert!(h.e.sync_host_time(START + 100., true_start + 100.));
        let open = startup_execution(
            "open-before-sleep",
            0,
            0,
            true_start + 1.,
            true_start + 50.,
            "live",
        );
        h.handle(
            START + 100.,
            Event::WsMessage {
                socket: h.private,
                text: &open,
            },
        );
        h.collect();
        assert!(h.e.store().order("open-before-sleep").is_some());
        assert!(
            h.e.take_frame(START + 100.)
                .map(executions)
                .unwrap_or_default()
                .is_empty()
        );
        let utc = if sleep {
            START + 200.
        } else {
            true_start + 200.
        };
        assert!(h.e.sync_host_time(START + 200., utc));
        let updated = if fill_after_capture {
            START + 150.
        } else if sleep {
            true_start + 3_600_000. + 50.
        } else {
            true_start + 150.
        };
        let fill = startup_execution(
            "open-before-sleep",
            1,
            60000,
            true_start + 1.,
            updated,
            "partially_filled",
        );
        h.handle(
            START + 200.,
            Event::WsMessage {
                socket: h.private,
                text: &fill,
            },
        );
        h.collect();
        assert_eq!(
            h.e.take_frame(START + 200.)
                .map(executions)
                .unwrap_or_default(),
            [(60000., 0.001)],
            "sleep={sleep}, fill_after_capture={fill_after_capture}"
        );
        h.handle(
            START + 200.,
            Event::WsMessage {
                socket: h.private,
                text: &fill,
            },
        );
        h.collect();
        assert!(
            h.e.take_frame(START + 200.)
                .map(executions)
                .unwrap_or_default()
                .is_empty()
        );
    }
}

#[test]
fn live_stream_without_fill_quantity_does_not_invent_a_zero_prefix() {
    const START: f64 = 1_800_000_000_000.;
    let true_start = START - 7_200_000.;
    let mut h = Harness::new_at(START);
    h.open_private();
    h.seed();
    h.e.take_frame(START);
    assert!(h.e.sync_host_time(START, START));
    assert!(h.e.sync_host_time(START + 100., true_start + 100.));
    let open = startup_execution(
        "live-unknown-prefix",
        0,
        0,
        true_start - 1000.,
        true_start + 50.,
        "live",
    )
    .replace("\"filledSize\":\"0\",", "");
    h.handle(
        START + 100.,
        Event::WsMessage {
            socket: h.private,
            text: &open,
        },
    );
    h.collect();
    assert!(h.e.store().order("live-unknown-prefix").is_some());
    h.e.take_frame(START + 100.);
    assert!(h.e.sync_host_time(START + 200., START + 200.));
    for qty in [1, 2] {
        let fill = startup_execution(
            "live-unknown-prefix",
            qty,
            60000,
            true_start - 1000.,
            true_start + 3_600_000. + f64::from(qty),
            "partially_filled",
        );
        h.handle(
            START + 200.,
            Event::WsMessage {
                socket: h.private,
                text: &fill,
            },
        );
        h.collect();
        let actual =
            h.e.take_frame(START + 200.)
                .map(executions)
                .unwrap_or_default();
        let expected = if qty == 1 {
            vec![]
        } else {
            vec![(60000., 0.001)]
        };
        assert_eq!(
            actual, expected,
            "unknown prefix at cumulative quantity {qty}"
        );
    }
}

#[test]
fn stale_rest_cannot_reopen_a_filled_order() {
    let mut h = Harness::new();
    h.open_private();
    h.modes();
    let old = h.take("orders-pending");
    h.ws(r#"{"arg":{"channel":"orders"},"data":[{"instId":"BTC-USDT","orderCategory":"normal","orderId":"123","orderType":"limit","side":"buy","size":"1","filledSize":"1","averagePrice":"60000","state":"filled"}]}"#);
    h.respond(old,r#"{"code":"0","data":[{"instId":"BTC-USDT","orderCategory":"normal","orderId":"123","orderType":"limit","side":"buy","size":"1","price":"60000","state":"live"}]}"#);
    h.reply("orders-pending", r#"{"code":"0","data":[]}"#);
    h.reply("orders-tpsl-pending", r#"{"code":"0","data":[]}"#);
    h.reply("orders-algo-pending", r#"{"code":"0","data":[]}"#);
    assert!(h.e.store().orders().is_empty());
}
#[test]
fn failed_later_page_preserves_last_known_orders() {
    let mut h = Harness::new();
    h.open_private();
    h.seed();
    h.ws(r#"{"arg":{"channel":"orders"},"data":[{"instId":"BTC-USDT","orderCategory":"normal","orderId":"original","orderType":"limit","side":"buy","size":"1","price":"60000","state":"live"}]}"#);
    h.handle(10_000.0, Event::TimerFired { timer: h.tick });
    h.collect();
    h.reply("orders-pending",r#"{"code":"0","data":[{"instId":"BTC-USDT","orderCategory":"normal","orderId":"other","orderType":"limit","side":"buy","size":"1","state":"live"}]}"#);
    h.reply(
        "orders-pending",
        r#"{"code":"152401","msg":"Access key does not exist","data":[]}"#,
    );
    assert_eq!(h.e.store().orders().len(), 1);
    assert_eq!(h.e.store().orders()[0].id, "original");
}
#[test]
fn position_closure_keeps_settings_and_blank_liquidation_preserves_display() {
    let mut h = Harness::new();
    h.open_private();
    h.seed();
    let partial = POSITION
        .replace("\"leverage\":\"20\"", "\"leverage\":\"\"")
        .replace(
            "\"liquidationPrice\":\"26914.9\"",
            "\"liquidationPrice\":\"\"",
        );
    h.ws(&format!(
        r#"{{"arg":{{"channel":"positions"}},"data":[{partial}]}}"#
    ));
    assert_eq!(h.e.store().positions()[0].leverage, 20.0);
    assert_eq!(h.e.store().positions()[0].liquidation_price, 26914.9);
    h.ws(r#"{"arg":{"channel":"positions"},"data":[]}"#);
    assert!(h.e.store().positions().is_empty());
    assert_eq!(h.e.store().setting("BTCUSDT").unwrap().leverage, 20.0);
    assert_eq!(h.e.store().balance().used, 0.0);
    assert_eq!(h.e.store().balance().upnl, 0.0);
}
#[test]
fn stale_balance_snapshot_cannot_overwrite_newer_account_push() {
    let mut h = Harness::new();
    h.open_private();
    h.seed();
    h.handle(POLL_MS, Event::TimerFired { timer: h.tick });
    h.collect();
    h.reply("account/positions", r#"{"code":"0","data":[]}"#);
    h.ws(r#"{"arg":{"channel":"account"},"data":{"totalEquity":"1234"}}"#);
    h.reply(
        "balances",
        r#"{"code":"0","data":[{"balance":"10","available":"10","frozen":"0"}]}"#,
    );
    assert_eq!(h.e.store().balance().total, 1233.5);
}

#[test]
fn login_waits_for_valid_global_modes_before_initial_snapshot() {
    let mut h = Harness::new();
    h.ws(r#"{"event":"login","code":"0","msg":""}"#);
    assert!(
        !h.pending
            .iter()
            .any(|r| r.url.contains("orders-pending") || r.url.ends_with("account/positions"))
    );
    h.reply("margin-mode", r#"{"code":"0","data":{}}"#);
    h.reply(
        "position-mode",
        r#"{"code":"0","data":{"positionMode":"unknown"}}"#,
    );
    assert!(!h.e.store().loaded().positions);
    assert!(h.pending.is_empty());
}
/// TEAL-1133: a push carries equity or exposure, never both, so neither loads the balance or
/// makes the first read's answer stale.
#[test]
fn a_push_before_the_first_read_loads_no_balance() {
    let positions = format!(r#"{{"arg":{{"channel":"positions"}},"data":[{POSITION}]}}"#);
    let account = r#"{"arg":{"channel":"account"},"data":{"totalEquity":"1234"}}"#;
    for pushes in [
        vec![positions.as_str()],
        vec![account],
        vec![account, &positions],
    ] {
        let mut h = Harness::new();
        h.open_private();
        h.modes();
        h.reply(
            "account/positions",
            &format!(r#"{{"code":"0","data":[{POSITION}]}}"#),
        );
        for push in pushes {
            h.ws(push);
            let store = h.e.store();
            assert!(!store.loaded().balance, "{push}: {:?}", store.balance());
        }
        h.reply(
            "balances",
            r#"{"code":"0","data":[{"currency":"USDT","balance":"1010","available":"1000","frozen":"10"}]}"#,
        );
        let b = h.e.store().balance();
        assert!(h.e.store().loaded().balance);
        assert_eq!((b.used, b.total, b.upnl), (0.72, 1010.0, 0.5));
        h.ws(account);
        assert_eq!(h.e.store().balance().total, 1233.5);
    }
}
// Live body with a position open: available has dropped by its initial margin.
#[test]
fn the_rest_total_is_the_wallet_balance_not_available_plus_frozen() {
    let mut h = Harness::new();
    h.modes();
    h.reply("account/positions", r#"{"code":"0","data":[]}"#);
    h.reply(
        "balances",
        r#"{"code":"0","msg":"success","data":[{"currency":"USDT","balance":"68.312724595757791826","available":"67.897153550202236228","frozen":"0.000000000000000065","bonus":"0"}]}"#,
    );
    assert_eq!(h.e.store().balance().total, 68.31);
}
#[test]
fn inline_protection_fallback_only_covers_remaining_limit_quantity() {
    let mut h = Harness::new();
    h.modes();
    h.reply("orders-pending",r#"{"code":"0","data":[{"instId":"BTC-USDT","orderCategory":"normal","orderId":"123","orderType":"limit","side":"buy","size":"10","filledSize":"4","price":"60000","state":"partially_filled","tpTriggerPrice":"65000"}]}"#);
    h.reply("orders-pending", r#"{"code":"0","data":[]}"#);
    h.reply("orders-tpsl-pending", r#"{"code":"0","data":[]}"#);
    h.reply("orders-algo-pending", r#"{"code":"0","data":[]}"#);
    let leg = h.e.store().order("123__take_profit").unwrap();
    assert_eq!(leg.amount, 0.006);
    assert_eq!(leg.remaining, 0.006);
    assert_eq!(leg.extra.as_ref().unwrap().filled_in_placement_units, None);
    assert_eq!(leg.extra.as_ref().unwrap().remaining_native, Some(6.0));
}

fn executions(frame: &[u8]) -> Vec<(f64, f64)> {
    let mut offset = 16;
    while offset < frame.len() {
        let kind = u16::from_le_bytes(frame[offset..offset + 2].try_into().unwrap());
        let len = u32::from_le_bytes(frame[offset + 4..offset + 8].try_into().unwrap()) as usize;
        if kind == 11 {
            let data = &frame[offset + 8..offset + 8 + len];
            let count = u32::from_le_bytes(data[..4].try_into().unwrap()) as usize;
            let start = (4 + count * 12 + 7) & !7;
            return (0..count)
                .map(|i| {
                    let j = start + i * 16;
                    (
                        f64::from_le_bytes(data[j..j + 8].try_into().unwrap()),
                        f64::from_le_bytes(data[j + 8..j + 16].try_into().unwrap()),
                    )
                })
                .collect();
        }
        offset += 8 + len;
    }
    vec![]
}

fn order_event(id: &str, filled: &str, state: &str) -> String {
    format!(
        r#"{{"arg":{{"channel":"orders"}},"data":[{{"instId":"BTC-USDT","orderCategory":"normal","orderId":"{id}","orderType":"limit","side":"buy","size":"10","price":"60000","createTime":"1","filledSize":"{filled}","averagePrice":"100","state":"{state}"}}]}}"#
    )
}

#[test]
fn first_terminal_frames_prevent_later_open_rows_for_normal_and_algo_orders() {
    let mut h = Harness::new();
    h.seed();
    for (id, state, filled) in [("filled", "filled", "4"), ("canceled", "canceled", "0")] {
        h.ws(&order_event(id, filled, state));
        h.ws(&order_event(id, "0", "live"));
        assert!(h.e.store().order(id).is_none());
    }
    let algo = |state| {
        format!(
            r#"{{"arg":{{"channel":"orders-algo"}},"data":[{{"instId":"BTC-USDT","tpslId":"900","side":"sell","size":"1","tpTriggerPrice":"65000","slTriggerPrice":"55000","state":"{state}"}}]}}"#
        )
    };
    h.ws(&algo("canceled"));
    h.ws(&algo("live"));
    assert!(h.e.store().orders().is_empty());
}

/// When an entry fills BloFin replaces its attached leg with a TP/SL order under a new id and no
/// client id, so `sourceOrderId` is all that says whose it was (TEAL-1252). A row without one is
/// nobody's: it must never be guessed onto an entry.
#[test]
fn a_filled_entrys_stop_names_its_entry_and_stands_alone() {
    use safe_cex_engine::model::StopScope;
    let row = |tpsl: &str, link: &str| {
        format!(
            r#"{{"instId":"BTC-USDT","tpslId":"{tpsl}","clientOrderId":null,"side":"sell","size":"1","marginMode":"cross","positionSide":"net","slTriggerPrice":"55000","slTriggerPriceType":"mark","slOrderPrice":"-1"{link},"state":"live"}}"#
        )
    };
    let rows = [
        (row("900", r#","sourceOrderId":"123""#), Some("123")),
        (row("901", ""), None),
        (row("902", r#","sourceOrderId":"""#), None),
        (row("903", r#","sourceOrderId":null"#), None),
        (row("904", r#","sourceOrderId":"0""#), None),
    ];
    let check = |h: &Harness| {
        for (id, (_, entry)) in (900..).zip(&rows) {
            let stop = h.e.store().order(&format!("{id}__stop_loss")).unwrap();
            assert_eq!(stop.parent_id.as_deref(), *entry, "{id}");
            assert_eq!(
                stop.extra.as_ref().and_then(|extra| extra.stop_scope),
                entry.map(|_| StopScope::Standalone),
                "{id}"
            );
            assert!(stop.reduce_only, "{id}");
        }
    };
    let data = rows.each_ref().map(|(row, _)| row.as_str()).join(",");

    let mut stream = Harness::new();
    stream.open_private();
    stream.seed();
    stream.ws(&format!(
        r#"{{"arg":{{"channel":"orders-algo"}},"data":[{data}]}}"#
    ));
    check(&stream);

    let mut census = Harness::new();
    census.open_private();
    census.modes();
    census.reply("account/positions", r#"{"code":"0","data":[]}"#);
    census.reply("balances", r#"{"code":"0","data":[]}"#);
    census.reply("orders-pending", r#"{"code":"0","data":[]}"#);
    census.reply(
        "orders-tpsl-pending",
        &format!(r#"{{"code":"0","data":[{data}]}}"#),
    );
    for path in ["orders-tpsl-pending", "orders-algo-pending"] {
        census.reply(path, r#"{"code":"0","data":[]}"#);
    }
    check(&census);
}

#[test]
fn regressive_partial_preserves_remaining_and_still_honors_terminal_status() {
    use safe_cex_engine::model::OrderStatus;
    let mut h = Harness::new();
    h.open_private();
    h.seed();
    h.e.take_frame(0.0);
    h.ws(&order_event("123", "4", "partially_filled"));
    h.ws(&order_event("123", "2", "partially_filled"));
    let order = h.e.store().order("123").unwrap();
    assert_eq!(order.filled, 0.004);
    assert_eq!(order.remaining, 0.006);
    assert_eq!(order.extra.as_ref().unwrap().remaining_native, Some(6.0));
    assert_eq!(
        order.extra.as_ref().unwrap().filled_in_placement_units,
        Some(4.0)
    );
    h.ws(&order_event("123", "2", "canceled"));
    assert_eq!(
        h.e.store().order("123").unwrap().status,
        OrderStatus::Canceled
    );
    assert_eq!(h.e.store().order("123").unwrap().filled, 0.004);
    h.ws(&order_event("123", "6", "filled"));
    h.ws(&order_event("123", "6", "filled"));
    assert_eq!(
        h.e.store().order("123").unwrap().status,
        OrderStatus::Closed
    );
    h.ws(&order_event("123", "6", "canceled"));
    assert_eq!(
        h.e.store().order("123").unwrap().status,
        OrderStatus::Closed
    );
    assert_eq!(
        executions(h.e.take_frame(2.0).unwrap()),
        [(100.0, 0.004), (100.0, 0.002)]
    );
}

#[test]
fn terminal_memory_survives_empty_reconciliation_and_filters_stale_snapshots() {
    let mut h = Harness::new();
    h.open_private();
    h.seed();
    h.ws(&order_event("123", "4", "partially_filled"));
    h.ws(&order_event("123", "10", "filled"));
    h.handle(10_000.0, Event::TimerFired { timer: h.tick });
    h.collect();
    for path in [
        "orders-pending",
        "orders-tpsl-pending",
        "orders-algo-pending",
    ] {
        h.reply(path, r#"{"code":"0","data":[]}"#);
    }
    assert!(h.e.store().orders().is_empty());
    h.ws(&order_event("123", "0", "live"));
    assert!(h.e.store().orders().is_empty());
    h.reconnect_private();
    h.ws(r#"{"event":"login","code":"0","msg":""}"#);
    h.reply("orders-pending",r#"{"code":"0","data":[{"instId":"BTC-USDT","orderCategory":"normal","orderId":"123","orderType":"limit","side":"buy","size":"10","filledSize":"0","state":"live","tpTriggerPrice":"65000"}]}"#);
    for path in [
        "orders-pending",
        "orders-tpsl-pending",
        "orders-algo-pending",
    ] {
        h.reply(path, r#"{"code":"0","data":[]}"#);
    }
    assert!(h.e.store().orders().is_empty());
}

#[test]
fn terminal_memory_is_bounded_to_the_last_500_distinct_mapped_ids() {
    let mut h = Harness::new();
    h.open_private();
    h.seed();
    for id in 0..501 {
        h.ws(&order_event(&id.to_string(), "0", "canceled"));
    }
    h.ws(&order_event("500", "0", "live"));
    h.ws(&order_event("1", "0", "live"));
    assert!(h.e.store().orders().is_empty());
    h.ws(&order_event("0", "0", "live"));
    assert_eq!(h.e.store().orders().len(), 1);
    assert_eq!(h.e.store().orders()[0].id, "0");
}

#[test]
fn regressive_reconciliation_preserves_filled_and_native_remaining() {
    let mut h = Harness::new();
    h.open_private();
    h.seed();
    h.ws(&order_event("123", "4", "partially_filled"));
    h.handle(10_000.0, Event::TimerFired { timer: h.tick });
    h.collect();
    h.reply("orders-pending",r#"{"code":"0","data":[{"instId":"BTC-USDT","orderCategory":"normal","orderId":"123","orderType":"limit","side":"buy","size":"10","filledSize":"2","state":"partially_filled"}]}"#);
    for path in [
        "orders-pending",
        "orders-tpsl-pending",
        "orders-algo-pending",
    ] {
        h.reply(path, r#"{"code":"0","data":[]}"#);
    }
    let order = h.e.store().order("123").unwrap();
    assert_eq!(order.filled, 0.004);
    assert_eq!(order.remaining, 0.006);
    assert_eq!(order.extra.as_ref().unwrap().remaining_native, Some(6.0));
}

#[test]
fn regressive_snapshot_cannot_reinsert_an_order_removed_by_reconciliation() {
    let mut h = Harness::new();
    h.open_private();
    h.seed();
    h.ws(&order_event("123", "4", "partially_filled"));
    h.handle(10_000.0, Event::TimerFired { timer: h.tick });
    h.collect();
    for path in [
        "orders-pending",
        "orders-tpsl-pending",
        "orders-algo-pending",
    ] {
        h.reply(path, r#"{"code":"0","data":[]}"#);
    }
    assert!(h.e.store().orders().is_empty());
    h.reconnect_private();
    h.ws(r#"{"event":"login","code":"0","msg":""}"#);
    h.reply("orders-pending",r#"{"code":"0","data":[{"instId":"BTC-USDT","orderCategory":"normal","orderId":"123","orderType":"limit","side":"buy","size":"10","filledSize":"2","state":"partially_filled","tpTriggerPrice":"65000"}]}"#);
    for path in [
        "orders-pending",
        "orders-tpsl-pending",
        "orders-algo-pending",
    ] {
        h.reply(path, r#"{"code":"0","data":[]}"#);
    }
    assert!(h.e.store().orders().is_empty());
    h.ws(&order_event("123", "2", "partially_filled"));
    assert!(h.e.store().orders().is_empty());
}
// BAD-USDT is skipped as malformed (zero leverage cap); ETH-USD is deliberately
// filtered (inverse); MISSING-USDT is not listed at all.
const PARTIAL_INSTRUMENTS: &str = r#"{"code":"0","data":[{"instId":"BTC-USDT","instType":"SWAP","contractType":"linear","baseCurrency":"BTC","quoteCurrency":"USDT","state":"live","contractValue":"0.001","minSize":"0.1","lotSize":"0.1","tickSize":"0.1","maxLimitSize":"1000","maxMarketSize":"500","maxLeverage":"150"},{"instId":"BAD-USDT","instType":"SWAP","contractType":"linear","baseCurrency":"BAD","quoteCurrency":"USDT","state":"live","contractValue":"1","minSize":"1","lotSize":"1","tickSize":"0.01","maxLimitSize":"1000","maxMarketSize":"500","maxLeverage":"0"},{"instId":"ETH-USD","instType":"SWAP","contractType":"inverse","baseCurrency":"ETH","quoteCurrency":"USD","state":"live","contractValue":"1","minSize":"1","lotSize":"1","tickSize":"0.01","maxLimitSize":"1000","maxMarketSize":"500","maxLeverage":"50"}]}"#;
const BALANCES: &str = r#"{"code":"0","data":[{"currency":"USDT","balance":"1010","available":"1000","frozen":"10"}]}"#;
const WORKING: &str = r#"{"instId":"BTC-USDT","instType":"SWAP","orderCategory":"normal","orderId":"working","orderType":"limit","side":"buy","size":"1","price":"60000","state":"live"}"#;

#[test]
fn owned_position_on_malformed_market_rejects_scope_but_other_missing_rows_are_skipped() {
    for (inst, quantity, kind, rejected) in [
        ("BAD-USDT", "4", "SWAP", true),
        ("BAD-USDT", "0", "SWAP", false),
        ("BAD-USDT", "4", "SPOT", false),
        ("ETH-USD", "4", "SWAP", false),
        ("MISSING-USDT", "4", "SWAP", false),
    ] {
        let mut h = Harness::with_instruments(PARTIAL_INSTRUMENTS);
        h.seed();
        let previous = h.e.store().positions().to_vec();
        let balance = h.e.store().balance().clone();
        h.handle(10_000., Event::TimerFired { timer: h.tick });
        h.collect();
        let known = POSITION.replace("\"positions\":\"4\"", "\"positions\":\"2\"");
        h.reply("account/positions", &format!(r#"{{"code":"0","data":[{known},{{"instId":"{inst}","instType":"{kind}","positions":"{quantity}"}}]}}"#));
        if rejected {
            assert_eq!(h.e.store().positions(), previous);
            assert_eq!(*h.e.store().balance(), balance);
            assert!(!h.pending.iter().any(|r| r.url.contains("asset/balances")));
            assert!(h.actions.iter().any(|a| matches!(a, Action::Notice(safe_cex_engine::Notice::Event(event)) if event.message.contains("owned position has unavailable market metadata"))));
        } else {
            h.reply("balances", BALANCES);
            assert_eq!(h.e.store().positions().len(), 1, "{inst} {kind} {quantity}");
            assert_eq!(h.e.store().positions()[0].contracts, 0.002);
        }
    }
}
#[test]
fn owned_position_and_order_on_filtered_market_are_skipped_and_the_account_loads() {
    let mut h = Harness::with_instruments(PARTIAL_INSTRUMENTS);
    h.modes();
    let filtered = POSITION
        .replace("BTC-USDT", "ETH-USD")
        .replace(
            "\"maintenanceMargin\":\"0.72\"",
            "\"maintenanceMargin\":\"1.28\"",
        )
        .replace("\"unrealizedPnl\":\"0.5\"", "\"unrealizedPnl\":\"2\"");
    h.reply(
        "account/positions",
        &format!(r#"{{"code":"0","data":[{POSITION},{filtered}]}}"#),
    );
    h.reply("balances", BALANCES);
    let filtered_order = WORKING
        .replace("BTC-USDT", "ETH-USD")
        .replace("\"working\"", "\"external\"");
    h.reply(
        "orders-pending",
        &format!(r#"{{"code":"0","data":[{WORKING},{filtered_order}]}}"#),
    );
    // The skipped row still advances the page cursor.
    let next = h.take("orders-pending");
    assert!(next.url.contains("after=external"));
    h.respond(next, r#"{"code":"0","data":[]}"#);
    h.reply("orders-tpsl-pending", r#"{"code":"0","data":[]}"#);
    h.reply("orders-algo-pending", r#"{"code":"0","data":[]}"#);
    let store = h.e.store();
    let loaded = store.loaded();
    assert!(loaded.positions && loaded.balance && loaded.orders);
    assert_eq!(store.positions().len(), 1);
    assert_eq!(store.positions()[0].symbol, "BTCUSDT");
    // Account totals still count the native row outside the catalogue.
    assert_eq!(store.balance().used, 2.0);
    assert_eq!(store.balance().upnl, 2.5);
    assert_eq!(store.orders().len(), 1);
    assert_eq!(store.orders()[0].id, "working");
    for kind in ["position", "order"] {
        let needle = format!("Skipping BloFin {kind} on uncatalogued market ETH-USD");
        assert!(
            h.actions.iter().any(|a| matches!(a, Action::Notice(safe_cex_engine::Notice::Event(event)) if event.message.contains(&needle))),
            "{kind}"
        );
    }
}
#[test]
fn malformed_market_initial_position_does_not_claim_empty_account_loaded() {
    let mut h = Harness::with_instruments(PARTIAL_INSTRUMENTS);
    h.modes();
    h.reply(
        "account/positions",
        r#"{"code":"0","data":[{"instId":"BAD-USDT","positions":"2"}]}"#,
    );
    assert!(!h.e.store().loaded().positions);
    assert!(!h.e.store().loaded().balance);
}
#[test]
fn working_order_on_malformed_market_rejects_authoritative_order_scope() {
    let mut h = Harness::with_instruments(PARTIAL_INSTRUMENTS);
    h.seed();
    h.ws(r#"{"arg":{"channel":"orders"},"data":[{"instId":"BTC-USDT","orderCategory":"normal","orderId":"original","orderType":"limit","side":"buy","size":"1","price":"60000","state":"live"}]}"#);
    let previous = h.e.store().orders().to_vec();
    h.handle(10_000., Event::TimerFired { timer: h.tick });
    h.collect();
    h.reply("orders-pending", r#"{"code":"0","data":[{"instId":"BAD-USDT","instType":"SWAP","orderId":"external","size":"1","state":"live"}]}"#);
    assert_eq!(h.e.store().orders(), previous);
    assert!(h.actions.iter().any(|a| matches!(a, Action::Notice(safe_cex_engine::Notice::Event(event)) if event.message.contains("working order has unavailable market metadata"))));
}
#[test]
fn partial_catalogue_commits_then_rereads_without_a_second_private_start() {
    let mut h = Harness::with_instruments(PARTIAL_INSTRUMENTS);
    assert!(h.e.store().market_by_id("BAD-USDT").is_none());
    let retry = h
        .actions
        .iter()
        .find_map(|a| match a {
            Action::SetTimer { timer, at_ms } if jittered(*at_ms, 1000.0) => Some(*timer),
            _ => None,
        })
        .expect("partial catalogue retry");
    h.seed();
    h.actions.clear();
    h.handle(1000., Event::TimerFired { timer: retry });
    h.collect_at(1000.);
    h.reply(
        "instruments",
        &PARTIAL_INSTRUMENTS.replace("\"maxLeverage\":\"0\"", "\"maxLeverage\":\"20\""),
    );
    assert!(
        h.e.store().market_by_id("BAD-USDT").is_some(),
        "repaired market"
    );
    assert!(h.e.store().market_by_id("BTC-USDT").is_some());
    assert!(
        h.pending.is_empty(),
        "no ticker reseed or private restart: {:?}",
        h.pending
    );
    assert!(
        !h.actions
            .iter()
            .any(|a| matches!(a, Action::WsConnect { .. }))
            && new_timer(&h.actions).is_none(),
        "{:?}",
        h.actions
    );
    assert!(h.e.store().loaded().positions);
}

// Drive the actual account loop through slow/fast updates, a parked stale callback,
// and a resumed read. Other timers are deliberately not fired.
fn policy_poll_read<V: safe_cex_engine::Venue>(
    engine: &mut safe_cex_engine::Engine<V>,
    now: f64,
    endpoint: &str,
) -> (f64, Vec<safe_cex_engine::HttpRequest>) {
    use safe_cex_engine::{Action, Event};
    engine.drain_actions().for_each(drop);
    engine.handle(
        now,
        Event::PollScaleChanged {
            scale: 60_000.0 / POLL_MS,
        },
    );
    let slow: Vec<_> = engine
        .drain_actions()
        .filter_map(|a| match a {
            Action::SetTimer { timer, at_ms } => Some((timer, at_ms)),
            Action::Http(_) | Action::ManagedHttp(_) => {
                panic!("policy updates must not issue account reads")
            }
            _ => None,
        })
        .collect();
    assert_eq!(slow.len(), 1, "exactly one recurring account poll");
    assert_eq!(slow[0].1, now + 60_000.0);
    engine.handle(
        now + 1.0,
        Event::PollScaleChanged {
            scale: 1_500.0 / POLL_MS,
        },
    );
    let fast: Vec<_> = engine
        .drain_actions()
        .filter_map(|a| match a {
            Action::SetTimer { timer, at_ms } => Some((timer, at_ms)),
            _ => None,
        })
        .collect();
    assert_eq!(fast.len(), 1);
    assert_eq!(fast[0].1, now + 1_501.0);
    engine.handle(
        now + 2.0,
        Event::PollScaleChanged {
            scale: f64::INFINITY,
        },
    );
    let paused: Vec<_> = engine.drain_actions().collect();
    assert!(
        paused
            .iter()
            .any(|a| matches!(a, Action::ClearTimer { timer } if *timer == fast[0].0))
    );
    assert!(!paused.iter().any(|a| matches!(a, Action::SetTimer { .. })));
    engine.handle(now + 1_501.0, Event::TimerFired { timer: fast[0].0 });
    assert!(
        !engine
            .drain_actions()
            .any(|a| matches!(a, Action::Http(_) | Action::ManagedHttp(_)))
    );
    engine.handle(
        now + 90_000.0,
        Event::PollScaleChanged {
            scale: 1_500.0 / POLL_MS,
        },
    );
    let resumed: Vec<_> = engine
        .drain_actions()
        .filter_map(|a| match a {
            Action::SetTimer { timer, at_ms } => Some((timer, at_ms)),
            _ => None,
        })
        .collect();
    assert_eq!(resumed.len(), 1);
    assert_eq!(resumed[0].1, now + 91_500.0);
    engine.handle(
        now + 91_500.0,
        Event::TimerFired {
            timer: resumed[0].0,
        },
    );
    let reads: Vec<_> = safe_cex_engine::test_support::prepared_actions(engine, now + 91_500.0)
        .into_iter()
        .filter_map(|a| match a {
            Action::Http(request) => Some(request),
            _ => None,
        })
        .collect();
    assert!(
        reads.iter().any(|r| r.url.contains(endpoint)),
        "actual resumed account HTTP: {reads:?}"
    );
    let completed_at = now + 91_501.0;
    engine.handle(
        completed_at,
        Event::PollScaleChanged {
            scale: f64::INFINITY,
        },
    );
    assert!(
        !engine
            .drain_actions()
            .any(|a| matches!(a, Action::SetTimer { .. }))
    );
    (completed_at, reads)
}

fn policy_poll_after_completion<V: safe_cex_engine::Venue>(
    engine: &mut safe_cex_engine::Engine<V>,
    now: f64,
) {
    use safe_cex_engine::{Action, Event};
    // A response may schedule an ordinary repair/deadline, but the parked poll
    // itself must still be registered and adopt this newest policy.
    engine.drain_actions().for_each(drop);
    engine.handle(
        now,
        Event::PollScaleChanged {
            scale: 30_000.0 / POLL_MS,
        },
    );
    let times: Vec<_> = engine
        .drain_actions()
        .filter_map(|a| match a {
            Action::SetTimer { at_ms, .. } => Some(at_ms),
            _ => None,
        })
        .collect();
    assert_eq!(times, vec![now + 30_000.0]);
}

#[test]
fn recurring_account_poll_obeys_live_policy_and_completion() {
    let mut h = Harness::new();
    h.seed();
    let engine = &mut h.e;
    let (now, mut reads) = policy_poll_read(engine, 0.0, "account/positions");
    for _ in 0..12 {
        if reads.is_empty() {
            break;
        }
        for r in reads {
            let body = if r.url.contains("balances") {
                r#"{"code":"0","data":[{"currency":"USDT","balance":"1010","available":"1000","frozen":"10"}]}"#
            } else {
                r#"{"code":"0","data":[]}"#
            };
            engine.handle(
                now,
                safe_cex_engine::Event::HttpResponse {
                    request: r.id,
                    response: safe_cex_engine::Response {
                        status: 200,
                        headers: "",
                        body,
                    },
                },
            );
        }
        reads = engine
            .drain_actions()
            .filter_map(|a| match a {
                safe_cex_engine::Action::Http(r) => Some(r),
                _ => None,
            })
            .collect();
    }
    assert!(reads.is_empty(), "account cycle must complete");
    policy_poll_after_completion(engine, now);
}

#[test]
fn failure_poll_floor_survives_fast_policy_and_pause_resume() {
    let mut h = Harness::new();
    h.seed();
    let engine = &mut h.e;
    let now = 0.0;
    engine.drain_actions().for_each(drop);
    engine.handle(
        now,
        Event::PollScaleChanged {
            scale: 1_500.0 / POLL_MS,
        },
    );
    let timer = engine
        .drain_actions()
        .find_map(|a| match a {
            Action::SetTimer { timer, at_ms } if at_ms == now + 1_500.0 => Some(timer),
            _ => None,
        })
        .expect("fast account poll");
    engine.handle(now + 1_500.0, Event::TimerFired { timer });
    let output = safe_cex_engine::test_support::prepared_actions(engine, now + 1_500.0);
    let reads: Vec<_> = output
        .iter()
        .filter_map(|a| match a {
            Action::Http(r) => Some(r.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(reads.len(), 2, "balance and positions fail authentication");
    // Keep any next periodic timer for a loop that rearms before HTTP completes.
    for r in reads {
        engine.handle(
            now + 1_500.0,
            Event::HttpResponse {
                request: r.id,
                response: safe_cex_engine::Response {
                    status: 401,
                    headers: "",
                    body: r#"{"code":"152401","msg":"invalid key"}"#,
                },
            },
        );
    }
    // BloFin determines its next auth backoff on the following poll tick.
    let next = output
        .iter()
        .find_map(|a| match a {
            Action::SetTimer { timer, at_ms } if *at_ms == now + 3_000.0 => Some(*timer),
            _ => None,
        })
        .expect("next account tick");
    engine.handle(now + 3_000.0, Event::TimerFired { timer: next });
    engine.drain_actions().for_each(drop);
    // The jittered failure floor is fixed once and must survive every policy change.
    let mut floor = None;
    for (offset, interval_ms) in [(1.0, 1_000.0), (2.0, f64::INFINITY), (3.0, 1_200.0)] {
        engine.handle(
            now + 3_000.0 + offset,
            Event::PollScaleChanged {
                scale: interval_ms / POLL_MS,
            },
        );
        let times: Vec<_> = engine
            .drain_actions()
            .filter_map(|a| match a {
                Action::SetTimer { at_ms, .. } => Some(at_ms),
                _ => None,
            })
            .collect();
        if interval_ms.is_infinite() {
            assert!(times.is_empty());
        } else {
            let at = *times.first().expect("one rearmed poll");
            assert_eq!(times, vec![at]);
            let delay = at - (now + 3_000.0);
            assert!(
                (0.75 * 40_000.0..=40_000.0).contains(&delay),
                "jittered failure backoff {delay}"
            );
            assert_eq!(*floor.get_or_insert(at), at);
        }
    }
}

#[test]
fn pre_session_order_replay_seeds_execution_baseline_without_emitting_history() {
    let mut h = Harness::new_at(1000.0);
    h.open_private();
    h.seed();
    let event = |quantity, time| {
        order_event("123", quantity, "partially_filled").replace(
            "\"state\":",
            &format!("\"updateTime\":\"{time}\",\"state\":"),
        )
    };
    h.ws(&event("4", 900));
    assert!(executions(h.e.take_frame(1001.0).unwrap()).is_empty());
    h.ws(&event("6", 1001));
    h.ws(&event("6", 1001));
    assert_eq!(
        executions(h.e.take_frame(1002.0).unwrap()),
        [(100.0, 0.002)]
    );
    assert_eq!(h.e.store().order("123").unwrap().filled, 0.006);
}

#[test]
fn startup_rest_partial_seeds_history_but_later_rest_cannot_consume_stream_fills() {
    const START: f64 = 1_700_000_000_000.0;
    let mut h = Harness::new_at(START);
    h.open_private();
    h.modes();
    h.reply("account/positions", r#"{"code":"0","data":[]}"#);
    h.reply(
        "balances",
        r#"{"code":"0","data":[{"currency":"USDT","balance":"1000","available":"1000","frozen":"0"}]}"#,
    );
    let snapshot = |qty, average| {
        format!(
            r#"{{"code":"0","data":[{{"instId":"BTC-USDT","orderCategory":"normal","orderId":"123","orderType":"limit","side":"buy","size":"10","price":"100","filledSize":"{qty}","averagePrice":"{average}","state":"partially_filled"}}]}}"#
        )
    };
    h.reply("orders-pending", &snapshot(4, 100));
    h.reply("orders-pending", r#"{"code":"0","data":[]}"#);
    h.reply("orders-tpsl-pending", r#"{"code":"0","data":[]}"#);
    h.reply("orders-algo-pending", r#"{"code":"0","data":[]}"#);
    assert!(executions(h.e.take_frame(START).unwrap()).is_empty());
    let event = |qty, average, updated| {
        format!(
            r#"{{"arg":{{"channel":"orders"}},"data":[{{"instId":"BTC-USDT","orderCategory":"normal","orderId":"123","orderType":"limit","side":"buy","size":"10","price":"100","filledSize":"{qty}","averagePrice":"{average}","state":"partially_filled","updateTime":"{updated}"}}]}}"#
        )
    };
    let first = event(6, 120, START + 1.0);
    h.handle(
        START + 2.0,
        Event::WsMessage {
            socket: h.private,
            text: &first,
        },
    );
    h.collect();
    assert_eq!(
        executions(h.e.take_frame(START + 2.0).unwrap()),
        [(160.0, 0.002)]
    );

    h.handle(START + 10_000.0, Event::TimerFired { timer: h.tick });
    h.collect();
    h.reply("orders-pending", &snapshot(8, 130));
    h.reply("orders-pending", r#"{"code":"0","data":[]}"#);
    h.reply("orders-tpsl-pending", r#"{"code":"0","data":[]}"#);
    h.reply("orders-algo-pending", r#"{"code":"0","data":[]}"#);
    assert_eq!(h.e.store().order("123").unwrap().filled, 0.008);
    let late = event(8, 130, START + 11_000.0);
    for _ in 0..2 {
        h.handle(
            START + 12_000.0,
            Event::WsMessage {
                socket: h.private,
                text: &late,
            },
        );
        h.collect();
    }
    assert_eq!(
        executions(h.e.take_frame(START + 12_000.0).unwrap()),
        [(160.0, 0.002)]
    );
}

// Startup reporting waits for a complete REST execution baseline. Order-state
// revisions may reject that snapshot without invalidating its cumulative proof.
fn startup_reply_at(h: &mut Harness, path: &str, body: &str, now: f64) {
    let request = h.take(path);
    h.handle(
        now,
        Event::HttpResponse {
            request: request.id,
            response: safe_cex_engine::Response {
                status: 200,
                headers: "",
                body,
            },
        },
    );
    h.collect();
}
fn startup_execution(
    id: &str,
    qty: u32,
    average: u32,
    created: f64,
    updated: f64,
    state: &str,
) -> String {
    format!(
        r#"{{"arg":{{"channel":"orders"}},"data":[{{"instId":"BTC-USDT","orderCategory":"normal","orderId":"{id}","orderType":"limit","side":"buy","size":"10","price":"100","filledSize":"{qty}","averagePrice":"{average}","state":"{state}","createTime":"{created}","updateTime":"{updated}"}}]}}"#
    )
}
fn startup_orders(qty: u32, average: u32) -> String {
    format!(
        r#"{{"code":"0","data":[{{"instId":"BTC-USDT","orderCategory":"normal","orderId":"123","orderType":"limit","side":"buy","size":"10","price":"100","filledSize":"{qty}","averagePrice":"{average}","state":"partially_filled"}}]}}"#
    )
}
fn finish_startup_orders(h: &mut Harness, now: f64) {
    for path in [
        "orders-pending",
        "orders-tpsl-pending",
        "orders-algo-pending",
    ] {
        startup_reply_at(h, path, r#"{"code":"0","data":[]}"#, now);
    }
}
#[test]
fn startup_ws_before_rest_emits_only_the_proven_suffix_at_its_execution_price() {
    const START: f64 = 1_700_000_000_000.0;
    for terminal in [false, true] {
        let mut h = Harness::new_at(START);
        h.open_private();
        h.modes();
        let first = startup_execution(
            "123",
            6,
            120,
            START - 100.0,
            START + 1.0,
            if terminal {
                "filled"
            } else {
                "partially_filled"
            },
        );
        h.handle(
            START + 2.0,
            Event::WsMessage {
                socket: h.private,
                text: &first,
            },
        );
        h.collect();
        assert!(executions(h.e.take_frame(START + 2.0).unwrap()).is_empty());
        startup_reply_at(
            &mut h,
            "orders-pending",
            &startup_orders(4, 100),
            START + 3.0,
        );
        finish_startup_orders(&mut h, START + 4.0);
        assert_eq!(
            executions(h.e.take_frame(START + 4.0).unwrap()),
            [(160.0, 0.002)]
        );
        h.handle(
            START + 5.0,
            Event::WsMessage {
                socket: h.private,
                text: &first,
            },
        );
        h.collect();
        assert!(
            h.e.take_frame(START + 5.0)
                .is_none_or(|f| executions(f).is_empty())
        );
    }
}
#[test]
fn startup_rest_already_covering_live_progress_establishes_a_quiet_reporting_baseline() {
    const START: f64 = 1_700_000_000_000.0;
    let mut h = Harness::new_at(START);
    h.open_private();
    h.modes();
    let first = startup_execution(
        "123",
        6,
        120,
        START - 100.0,
        START + 1.0,
        "partially_filled",
    );
    h.handle(
        START + 2.0,
        Event::WsMessage {
            socket: h.private,
            text: &first,
        },
    );
    h.collect();
    assert!(executions(h.e.take_frame(START + 2.0).unwrap()).is_empty());
    startup_reply_at(
        &mut h,
        "orders-pending",
        &startup_orders(6, 120),
        START + 3.0,
    );
    finish_startup_orders(&mut h, START + 4.0);
    assert!(
        h.e.take_frame(START + 4.0)
            .is_none_or(|f| executions(f).is_empty())
    );
    let live = startup_execution(
        "123",
        8,
        130,
        START - 100.0,
        START + 5.0,
        "partially_filled",
    );
    h.handle(
        START + 6.0,
        Event::WsMessage {
            socket: h.private,
            text: &live,
        },
    );
    h.collect();
    assert_eq!(
        executions(h.e.take_frame(START + 6.0).unwrap()),
        [(160.0, 0.002)]
    );
}
#[test]
fn startup_unknown_terminal_prefix_is_quiet_but_proven_new_filled_order_is_live() {
    const START: f64 = 1_700_000_000_000.0;
    let mut h = Harness::new_at(START);
    h.open_private();
    h.modes();
    let old = startup_execution("old", 6, 120, START - 100.0, START + 1.0, "filled");
    h.handle(
        START + 2.0,
        Event::WsMessage {
            socket: h.private,
            text: &old,
        },
    );
    h.collect();
    assert!(executions(h.e.take_frame(START + 2.0).unwrap()).is_empty());
    let new = startup_execution("new", 2, 160, START + 1.0, START + 2.0, "filled");
    h.handle(
        START + 3.0,
        Event::WsMessage {
            socket: h.private,
            text: &new,
        },
    );
    h.collect();
    assert_eq!(
        executions(h.e.take_frame(START + 3.0).unwrap()),
        [(160.0, 0.002)]
    );
    finish_startup_orders(&mut h, START + 4.0);
    assert!(
        h.e.take_frame(START + 4.0)
            .is_none_or(|f| executions(f).is_empty())
    );
    for text in [&old, &new] {
        h.handle(
            START + 5.0,
            Event::WsMessage {
                socket: h.private,
                text,
            },
        );
        h.collect();
    }
    assert!(
        h.e.take_frame(START + 5.0)
            .is_none_or(|f| executions(f).is_empty())
    );
}

#[test]
fn failed_startup_page_cannot_release_early_executions_or_seed_a_partial_census() {
    const START: f64 = 1_700_000_000_000.0;
    let mut h = Harness::new_at(START);
    h.open_private();
    h.modes();
    let first = startup_execution(
        "123",
        6,
        120,
        START - 100.0,
        START + 1.0,
        "partially_filled",
    );
    h.handle(
        START + 2.0,
        Event::WsMessage {
            socket: h.private,
            text: &first,
        },
    );
    h.collect();
    assert!(executions(h.e.take_frame(START + 2.0).unwrap()).is_empty());
    startup_reply_at(
        &mut h,
        "orders-pending",
        &startup_orders(4, 100),
        START + 3.0,
    );
    startup_reply_at(
        &mut h,
        "orders-pending",
        r#"{"code":"500","data":[]}"#,
        START + 4.0,
    );
    assert!(
        h.e.take_frame(START + 4.0)
            .is_none_or(|f| executions(f).is_empty())
    );
    let timer = h
        .actions
        .iter()
        .find_map(|a| match a {
            Action::SetTimer { timer, at_ms } if *at_ms == START + 1004.0 => Some(*timer),
            _ => None,
        })
        .unwrap();
    h.handle(START + 1004.0, Event::TimerFired { timer });
    h.collect();
    startup_reply_at(
        &mut h,
        "orders-pending",
        &startup_orders(4, 100),
        START + 1005.0,
    );
    finish_startup_orders(&mut h, START + 1006.0);
    assert_eq!(
        executions(h.e.take_frame(START + 1006.0).unwrap()),
        [(160.0, 0.002)]
    );
}
#[test]
fn startup_missing_quote_basis_does_not_invent_a_suffix_price() {
    const START: f64 = 1_700_000_000_000.0;
    let mut h = Harness::new_at(START);
    h.open_private();
    h.modes();
    let first = startup_execution(
        "123",
        6,
        120,
        START - 100.0,
        START + 1.0,
        "partially_filled",
    );
    h.handle(
        START + 2.0,
        Event::WsMessage {
            socket: h.private,
            text: &first,
        },
    );
    h.collect();
    assert!(executions(h.e.take_frame(START + 2.0).unwrap()).is_empty());
    startup_reply_at(&mut h, "orders-pending", &startup_orders(4, 0), START + 3.0);
    finish_startup_orders(&mut h, START + 4.0);
    assert_eq!(
        executions(h.e.take_frame(START + 4.0).unwrap()),
        [(0.0, 0.002)],
        "neither the order's average nor the whole value over the new part"
    );
    let live = startup_execution(
        "123",
        8,
        130,
        START - 100.0,
        START + 5.0,
        "partially_filled",
    );
    h.handle(
        START + 6.0,
        Event::WsMessage {
            socket: h.private,
            text: &live,
        },
    );
    h.collect();
    assert_eq!(
        executions(h.e.take_frame(START + 6.0).unwrap()),
        [(160.0, 0.002)]
    );
}
#[test]
fn startup_multiple_buffered_executions_keep_their_individual_suffix_prices() {
    const START: f64 = 1_700_000_000_000.0;
    let mut h = Harness::new_at(START);
    h.open_private();
    h.modes();
    for (qty, avg, time) in [(6, 120, START + 1.0), (8, 130, START + 2.0)] {
        let event = startup_execution("123", qty, avg, START - 100.0, time, "partially_filled");
        h.handle(
            time,
            Event::WsMessage {
                socket: h.private,
                text: &event,
            },
        );
        h.collect();
    }
    assert!(executions(h.e.take_frame(START + 2.0).unwrap()).is_empty());
    startup_reply_at(
        &mut h,
        "orders-pending",
        &startup_orders(4, 100),
        START + 3.0,
    );
    finish_startup_orders(&mut h, START + 4.0);
    assert_eq!(
        executions(h.e.take_frame(START + 4.0).unwrap()),
        [(160.0, 0.002), (160.0, 0.002)]
    );
}
#[test]
fn startup_bounded_tracker_never_replays_an_evicted_unknown_prefix() {
    const START: f64 = 1_700_000_000_000.0;
    let mut h = Harness::new_at(START);
    h.modes();
    for id in 0..502 {
        let event = startup_execution(
            &id.to_string(),
            6,
            120,
            START - 100.0,
            START + 1.0,
            "filled",
        );
        h.handle(
            START + 2.0,
            Event::WsMessage {
                socket: h.private,
                text: &event,
            },
        );
        h.collect();
    }
    assert!(executions(h.e.take_frame(START + 2.0).unwrap()).is_empty());
    finish_startup_orders(&mut h, START + 3.0);
    assert!(
        h.e.take_frame(START + 3.0)
            .is_none_or(|f| executions(f).is_empty())
    );
}

#[test]
fn delayed_unknown_startup_terminal_seeds_once_then_post_ready_suffix_is_live() {
    const START: f64 = 1_700_000_000_000.0;
    let mut h = Harness::new_at(START);
    h.open_private();
    h.modes();
    finish_startup_orders(&mut h, START + 10.0);
    h.e.take_frame(START + 10.0);
    let late = startup_execution(
        "123",
        6,
        120,
        START - 100.0,
        START + 1.0,
        "partially_filled",
    );
    h.handle(
        START + 11.0,
        Event::WsMessage {
            socket: h.private,
            text: &late,
        },
    );
    h.collect();
    assert!(
        h.e.take_frame(START + 11.0)
            .is_none_or(|f| executions(f).is_empty())
    );
    let live = startup_execution(
        "123",
        8,
        130,
        START - 100.0,
        START + 12.0,
        "partially_filled",
    );
    h.handle(
        START + 13.0,
        Event::WsMessage {
            socket: h.private,
            text: &live,
        },
    );
    h.collect();
    assert_eq!(
        executions(h.e.take_frame(START + 13.0).unwrap()),
        [(160.0, 0.002)]
    );
}
#[test]
fn proven_new_order_reporting_survives_rest_ahead_during_startup() {
    const START: f64 = 1_700_000_000_000.0;
    let mut h = Harness::new_at(START);
    h.open_private();
    h.modes();
    let first = startup_execution("123", 2, 100, START + 1.0, START + 2.0, "partially_filled");
    h.handle(
        START + 3.0,
        Event::WsMessage {
            socket: h.private,
            text: &first,
        },
    );
    h.collect();
    assert_eq!(
        executions(h.e.take_frame(START + 3.0).unwrap()),
        [(100.0, 0.002)]
    );
    startup_reply_at(
        &mut h,
        "orders-pending",
        &startup_orders(4, 110),
        START + 4.0,
    );
    finish_startup_orders(&mut h, START + 5.0);
    assert!(
        h.e.take_frame(START + 5.0)
            .is_none_or(|f| executions(f).is_empty())
    );
    let live = startup_execution("123", 4, 110, START + 1.0, START + 6.0, "partially_filled");
    h.handle(
        START + 7.0,
        Event::WsMessage {
            socket: h.private,
            text: &live,
        },
    );
    h.collect();
    assert_eq!(
        executions(h.e.take_frame(START + 7.0).unwrap()),
        [(120.0, 0.002)]
    );
}

#[test]
fn first_old_order_after_empty_startup_census_never_assumes_a_zero_prefix() {
    const START: f64 = 1_700_000_000_000.0;
    for state in ["partially_filled", "filled"] {
        let mut h = Harness::new_at(START);
        h.open_private();
        h.modes();
        finish_startup_orders(&mut h, START + 10.0);
        h.e.take_frame(START + 10.0);
        let late = startup_execution("123", 6, 120, START - 100.0, START + 12.0, state);
        h.handle(
            START + 13.0,
            Event::WsMessage {
                socket: h.private,
                text: &late,
            },
        );
        h.collect();
        assert!(
            h.e.take_frame(START + 13.0)
                .is_none_or(|f| executions(f).is_empty())
        );
        assert!(h.actions.iter().any(|a|matches!(a,Action::Notice(safe_cex_engine::Notice::Event(event)) if event.level == safe_cex_engine::Level::Error && event.message.contains("execution prefix unavailable"))));
        h.handle(
            START + 14.0,
            Event::WsMessage {
                socket: h.private,
                text: &late,
            },
        );
        h.collect();
        assert!(
            h.e.take_frame(START + 14.0)
                .is_none_or(|f| executions(f).is_empty())
        );
        if state == "partially_filled" {
            let live = startup_execution("123", 8, 130, START - 100.0, START + 15.0, state);
            h.handle(
                START + 16.0,
                Event::WsMessage {
                    socket: h.private,
                    text: &live,
                },
            );
            h.collect();
            assert_eq!(
                executions(h.e.take_frame(START + 16.0).unwrap()),
                [(160.0, 0.002)]
            );
        }
    }
}

#[test]
fn a_fill_after_a_missing_quote_is_not_known_and_the_next_is_exact() {
    const START: f64 = 1_700_000_000_000.0;
    let mut h = Harness::new_at(START);
    h.open_private();
    h.modes();
    startup_reply_at(&mut h, "orders-pending", &startup_orders(4, 0), START + 1.0);
    finish_startup_orders(&mut h, START + 2.0);
    h.e.take_frame(START + 2.0);
    let gap = startup_execution(
        "123",
        6,
        120,
        START - 100.0,
        START + 3.0,
        "partially_filled",
    );
    h.handle(
        START + 4.0,
        Event::WsMessage {
            socket: h.private,
            text: &gap,
        },
    );
    h.collect();
    // Four filled before at an unknown value, which the average covers too.
    assert_eq!(
        executions(h.e.take_frame(START + 4.0).unwrap()),
        [(0.0, 0.002)]
    );
    h.handle(
        START + 5.0,
        Event::WsMessage {
            socket: h.private,
            text: &gap,
        },
    );
    h.collect();
    assert!(
        h.e.take_frame(START + 5.0)
            .is_none_or(|f| executions(f).is_empty())
    );
    let live = startup_execution(
        "123",
        8,
        130,
        START - 100.0,
        START + 6.0,
        "partially_filled",
    );
    for now in [START + 7.0, START + 8.0] {
        h.handle(
            now,
            Event::WsMessage {
                socket: h.private,
                text: &live,
            },
        );
        h.collect();
    }
    assert_eq!(
        executions(h.e.take_frame(START + 8.0).unwrap()),
        [(160.0, 0.002)]
    );
}

#[test]
fn missing_or_zero_creation_time_does_not_prove_an_unknown_order_is_new() {
    const START: f64 = 1_700_000_000_000.0;
    for omitted in [false, true] {
        let mut h = Harness::new_at(START);
        h.open_private();
        h.modes();
        finish_startup_orders(&mut h, START + 1.0);
        h.e.take_frame(START + 1.0);
        let mut event = startup_execution("123", 6, 120, 0.0, START + 2.0, "filled");
        if omitted {
            event = event.replace("\"createTime\":\"0\",", "");
        }
        h.handle(
            START + 3.0,
            Event::WsMessage {
                socket: h.private,
                text: &event,
            },
        );
        h.collect();
        assert!(
            h.e.take_frame(START + 3.0)
                .is_none_or(|f| executions(f).is_empty())
        );
        assert!(h.actions.iter().any(|a|matches!(a,Action::Notice(safe_cex_engine::Notice::Event(event)) if event.level == safe_cex_engine::Level::Error && event.message.contains("execution prefix unavailable"))));
    }
}
#[test]
fn explicit_unfilled_socket_order_proves_zero_prefix_without_creation_time() {
    const START: f64 = 1_700_000_000_000.0;
    let mut h = Harness::new_at(START);
    h.open_private();
    h.modes();
    finish_startup_orders(&mut h, START + 1.0);
    h.e.take_frame(START + 1.0);
    let unfilled = startup_execution("123", 0, 0, 0.0, START + 2.0, "live");
    h.handle(
        START + 3.0,
        Event::WsMessage {
            socket: h.private,
            text: &unfilled,
        },
    );
    h.collect();
    let live = startup_execution("123", 2, 160, 0.0, START + 4.0, "filled");
    h.handle(
        START + 5.0,
        Event::WsMessage {
            socket: h.private,
            text: &live,
        },
    );
    h.collect();
    assert_eq!(
        executions(h.e.take_frame(START + 5.0).unwrap()),
        [(160.0, 0.002)]
    );
}

#[test]
fn a_live_fill_its_quote_cannot_price_is_still_announced_once() {
    const START: f64 = 1_700_000_000_000.0;
    for (known_average, invalid_average) in [(100, 0), (100, 50), (150, 100)] {
        let mut h = Harness::new_at(START);
        h.open_private();
        h.modes();
        startup_reply_at(
            &mut h,
            "orders-pending",
            &startup_orders(4, known_average),
            START + 1.0,
        );
        finish_startup_orders(&mut h, START + 2.0);
        h.e.take_frame(START + 2.0);
        h.actions.clear();
        let invalid = startup_execution(
            "123",
            6,
            invalid_average,
            START - 100.0,
            START + 3.0,
            "partially_filled",
        );
        h.handle(
            START + 4.0,
            Event::WsMessage {
                socket: h.private,
                text: &invalid,
            },
        );
        h.collect();
        // It filled, so it is announced; an average below the earlier fills is no price.
        assert_eq!(
            executions(h.e.take_frame(START + 4.0).unwrap()),
            [(0.0, 0.002)]
        );
        // The row again, an amend at the same filled size, and an order read at it.
        let amended = invalid.replace(r#""price":"100""#, r#""price":"101""#);
        for repeat in [&invalid, &amended] {
            h.handle(
                START + 4.5,
                Event::WsMessage {
                    socket: h.private,
                    text: repeat,
                },
            );
            h.collect();
        }
        h.handle(START + 10_000.0, Event::TimerFired { timer: h.tick });
        h.collect();
        h.reply("orders-pending", &startup_orders(6, invalid_average));
        for path in [
            "orders-pending",
            "orders-tpsl-pending",
            "orders-algo-pending",
        ] {
            h.reply(path, r#"{"code":"0","data":[]}"#);
        }
        assert!(
            h.e.take_frame(START + 10_000.0)
                .is_none_or(|frame| executions(frame).is_empty())
        );
        assert!(h.actions.iter().any(|action| matches!(action, Action::Notice(safe_cex_engine::Notice::Event(event)) if event.level == safe_cex_engine::Level::Error && event.message.contains("execution price unavailable for order 123"))), "invalid average {invalid_average} must visibly reject the current quote and preserve the proven basis");
        let seed = startup_execution(
            "123",
            8,
            130,
            START - 100.0,
            START + 10_005.0,
            "partially_filled",
        );
        h.handle(
            START + 10_006.0,
            Event::WsMessage {
                socket: h.private,
                text: &seed,
            },
        );
        h.collect();
        assert_eq!(
            executions(h.e.take_frame(START + 10_006.0).unwrap()),
            [(0.0, 0.002)],
            "no repeat makes the refused or missing total a start to subtract from"
        );
        let suffix = startup_execution("123", 10, 140, START - 100.0, START + 10_007.0, "filled");
        for now in [START + 10_008.0, START + 10_009.0] {
            h.handle(
                now,
                Event::WsMessage {
                    socket: h.private,
                    text: &suffix,
                },
            );
            h.collect();
        }
        assert_eq!(
            executions(h.e.take_frame(START + 10_009.0).unwrap()),
            [(180.0, 0.002)]
        );
    }
}

#[test]
fn decreasing_quote_cannot_price_the_next_execution_from_the_rejected_value() {
    const START: f64 = 1_700_000_000_000.0;
    let mut h = Harness::new_at(START);
    h.open_private();
    h.modes();
    startup_reply_at(
        &mut h,
        "orders-pending",
        &startup_orders(4, 100),
        START + 1.0,
    );
    finish_startup_orders(&mut h, START + 2.0);
    h.e.take_frame(START + 2.0);
    for (qty, average, offset) in [(6, 50, 3.0), (8, 130, 5.0)] {
        let event = startup_execution(
            "123",
            qty,
            average,
            START - 100.0,
            START + offset,
            "partially_filled",
        );
        h.handle(
            START + offset + 1.0,
            Event::WsMessage {
                socket: h.private,
                text: &event,
            },
        );
        h.collect();
    }
    let fills =
        h.e.take_frame(START + 6.0)
            .map(executions)
            .unwrap_or_default();
    assert_eq!(
        fills,
        [(0.0, 0.002), (0.0, 0.002)],
        "both are announced, and neither is priced from the total that went down"
    );
}

fn unknown_startup_quote_recovery(evict: bool) {
    const START: f64 = 1_700_000_000_000.0;
    for (known_average, invalid_average) in [(100, 50), (150, 100)] {
        let mut h = Harness::new_at(START);
        h.open_private();
        h.modes();
        for (qty, average, offset) in [(4, known_average, 1.0), (6, invalid_average, 2.0)] {
            let event =
                startup_execution("123", qty, average, START - 100.0, START + offset, "filled");
            h.handle(
                START + offset + 1.0,
                Event::WsMessage {
                    socket: h.private,
                    text: &event,
                },
            );
            h.collect();
        }
        if evict {
            // Duplicate another ID to evict both target observations without
            // expiring the target from the independent 500-order tracker.
            let noise = startup_execution("noise", 1, 1, START - 100.0, START + 3.0, "filled");
            for index in 0..501 {
                h.handle(
                    START + 4.0 + f64::from(index),
                    Event::WsMessage {
                        socket: h.private,
                        text: &noise,
                    },
                );
                h.collect();
            }
        }
        finish_startup_orders(&mut h, START + 1000.0);
        assert!(
            h.e.take_frame(START + 1000.0)
                .is_none_or(|frame| executions(frame).is_empty())
        );
        let live = startup_execution("123", 8, 130, START - 100.0, START + 1001.0, "filled");
        for now in [START + 1002.0, START + 1003.0] {
            h.handle(
                now,
                Event::WsMessage {
                    socket: h.private,
                    text: &live,
                },
            );
            h.collect();
        }
        let fills =
            h.e.take_frame(START + 1003.0)
                .map(executions)
                .unwrap_or_default();
        assert_eq!(
            fills,
            [(260.0 - f64::from(known_average), 0.004)],
            "startup/eviction must retain the last proven cumulative quote (evict={evict})"
        );
        assert!(h.actions.iter().any(|action| matches!(action, Action::Notice(safe_cex_engine::Notice::Event(event)) if event.level == safe_cex_engine::Level::Error && event.message.contains("execution price unavailable for order 123"))));
    }
}
#[test]
fn startup_unknown_quote_cannot_decrease_through_an_empty_census() {
    unknown_startup_quote_recovery(false);
}
#[test]
fn startup_unknown_quote_cannot_decrease_through_bounded_queue_eviction() {
    unknown_startup_quote_recovery(true);
}

#[test]
fn unpriceable_pre_session_quote_advances_only_the_quiet_historical_quantity_floor() {
    const START: f64 = 1_700_000_000_000.0;
    for (known_average, invalid_average) in [(100, 0), (100, 50), (150, 100)] {
        let mut h = Harness::new_at(START);
        h.open_private();
        h.modes();
        startup_reply_at(
            &mut h,
            "orders-pending",
            &startup_orders(4, known_average),
            START + 1.0,
        );
        finish_startup_orders(&mut h, START + 2.0);
        h.e.take_frame(START + 2.0);
        h.actions.clear();
        let old = startup_execution(
            "123",
            6,
            invalid_average,
            START - 100.0,
            START - 1.0,
            "partially_filled",
        );
        h.handle(
            START + 3.0,
            Event::WsMessage {
                socket: h.private,
                text: &old,
            },
        );
        h.collect();
        assert!(
            h.e.take_frame(START + 3.0)
                .is_none_or(|frame| executions(frame).is_empty())
        );
        assert!(!h.actions.iter().any(|action| matches!(
            action,
            Action::Notice(safe_cex_engine::Notice::Event(event)) if event.level == safe_cex_engine::Level::Error
        )));
        let live = startup_execution(
            "123",
            8,
            130,
            START - 100.0,
            START + 4.0,
            "partially_filled",
        );
        h.handle(
            START + 5.0,
            Event::WsMessage {
                socket: h.private,
                text: &live,
            },
        );
        h.collect();
        assert_eq!(
            executions(h.e.take_frame(START + 5.0).unwrap()),
            [(0.0, 0.002)],
            "only 6..8 is new: historical quantity 4..6 is never announced as live"
        );
        let suffix = startup_execution("123", 10, 140, START - 100.0, START + 6.0, "filled");
        for now in [START + 7.0, START + 8.0] {
            h.handle(
                now,
                Event::WsMessage {
                    socket: h.private,
                    text: &suffix,
                },
            );
            h.collect();
        }
        assert_eq!(
            executions(h.e.take_frame(START + 8.0).unwrap()),
            [(180.0, 0.002)]
        );
    }
}

#[test]
fn websocket_login_timestamp_is_an_integer_matching_signed_bytes() {
    use base64::Engine as _;
    use safe_cex_crypto::{Encoding, hmac_sha256};
    let mut h = Harness::new_at(1_700_000_000_123.875);
    h.handle(1_700_000_000_123.875, Event::WsOpened { socket: h.private });
    h.collect();
    let login = h
        .actions
        .iter()
        .find_map(|action| match action {
            Action::WsSend { text, .. } if text.contains("\"op\":\"login\"") => Some(text),
            _ => None,
        })
        .unwrap();
    let login: serde_json::Value = serde_json::from_str(login).unwrap();
    let args = &login["args"][0];
    let timestamp = args["timestamp"]
        .as_u64()
        .expect("timestamp must serialize as a JSON integer");
    assert_eq!(timestamp, 1_700_000_000_123);
    let signed = format!(
        "/users/self/verifyGET{timestamp}{}",
        args["nonce"].as_str().unwrap()
    );
    let expected = base64::engine::general_purpose::STANDARD.encode(hmac_sha256(
        b"secret",
        signed.as_bytes(),
        Encoding::Hex,
    ));
    assert_eq!(args["sign"], expected);
}

#[test]
fn null_filled_size_cannot_close_a_known_order_and_valid_siblings_continue() {
    let mut h = Harness::new();
    h.open_private();
    h.seed();
    h.ws(&order_event("123", "0", "live"));
    let bad = r#"{"instId":"BTC-USDT","orderCategory":"normal","orderId":"123","orderType":"limit","side":"buy","size":"10","price":"60000","filledSize":null,"averagePrice":"100","state":"filled"}"#;
    let sibling = r#"{"instId":"BTC-USDT","orderCategory":"normal","orderId":"456","orderType":"limit","side":"buy","size":"10","price":"60000","filledSize":"0","averagePrice":"0","state":"live"}"#;
    h.ws(&format!(
        r#"{{"arg":{{"channel":"orders"}},"data":[{bad},{sibling}]}}"#
    ));
    assert_eq!(
        h.e.store().order("123").unwrap().status,
        safe_cex_engine::model::OrderStatus::Open
    );
    assert!(h.e.store().order("456").is_some());
    assert!(h.actions.iter().any(|action| matches!(action,
        Action::Notice(safe_cex_engine::Notice::Event(event))
            if event.message.contains("Malformed BloFin order row"))));
}
fn new_timer(actions: &[Action]) -> Option<(safe_cex_engine::TimerId, f64)> {
    actions.iter().enumerate().find_map(|(index, action)| match action {
        Action::SetTimer { timer, at_ms }
            if !actions[index + 1..].iter().any(|action| matches!(action, Action::ClearTimer { timer: cleared } if cleared == timer)) => Some((*timer, *at_ms)),
        _ => None,
    })
}
#[test]
fn refresh_that_omits_a_held_market_keeps_it_with_its_position_and_order() {
    let mut h = Harness::with_instruments(PARTIAL_INSTRUMENTS);
    h.open_private();
    let (retry, at) = new_timer(&h.actions)
        .filter(|(_, at)| jittered(*at, 1000.0))
        .expect("partial catalogue retry");
    h.seed();
    h.ws(&format!(
        r#"{{"arg":{{"channel":"orders"}},"data":[{WORKING}]}}"#
    ));
    assert!(h.e.store().order("working").is_some());
    let listed = h.e.store().market_by_id("BTC-USDT").cloned().unwrap();
    h.handle(at, Event::TimerFired { timer: retry });
    h.collect_at(at);
    // BTC-USDT drops out of the list while BAD-USDT stays malformed.
    h.reply(
        "instruments",
        &PARTIAL_INSTRUMENTS.replacen("BTC-USDT", "SOL-USDT", 1),
    );
    assert_eq!(h.e.store().market_by_id("BTC-USDT"), Some(&listed));
    assert!(h.e.store().market_by_id("SOL-USDT").is_some());
    h.handle(10_000., Event::TimerFired { timer: h.tick });
    h.collect();
    h.reply(
        "account/positions",
        &format!(r#"{{"code":"0","data":[{POSITION}]}}"#),
    );
    h.reply("balances", BALANCES);
    h.reply(
        "orders-pending",
        &format!(r#"{{"code":"0","data":[{WORKING}]}}"#),
    );
    while h.pending.iter().any(|r| r.url.contains("orders-pending")) {
        h.reply("orders-pending", r#"{"code":"0","data":[]}"#);
    }
    h.reply("orders-tpsl-pending", r#"{"code":"0","data":[]}"#);
    h.reply("orders-algo-pending", r#"{"code":"0","data":[]}"#);
    let store = h.e.store();
    assert!(store.loaded().positions && store.loaded().balance && store.loaded().orders);
    assert_eq!(store.positions().len(), 1);
    assert_eq!(store.positions()[0].symbol, "BTCUSDT");
    assert!(store.order("working").is_some());
}
#[test]
fn persistently_malformed_catalogue_stops_rereading_after_five_refreshes() {
    let mut h = Harness::with_instruments(PARTIAL_INSTRUMENTS);
    let mut retry = new_timer(&h.actions).filter(|(_, at)| jittered(*at, 1000.0));
    let mut rereads = 0;
    while let Some((timer, at)) = retry.take() {
        h.handle(at, Event::TimerFired { timer });
        h.collect_at(at);
        h.actions.clear();
        h.reply("instruments", PARTIAL_INSTRUMENTS);
        rereads += 1;
        retry = new_timer(&h.actions);
        assert!(rereads <= 5, "re-read is bounded");
    }
    assert_eq!(rereads, 5);
    assert!(h.actions.iter().any(|a| matches!(a, Action::Notice(safe_cex_engine::Notice::Event(event)) if event.message.contains("stops re-reading"))));
}

/// Retry delays are jittered into `[0.75, 1.0] * nominal`.
fn jittered(actual: f64, nominal: f64) -> bool {
    (0.75 * nominal..=nominal).contains(&actual)
}

#[test]
fn auth_failure_ticks_are_jittered_while_healthy_ticks_keep_their_cadence() {
    let mut h = Harness::new();
    h.seed();
    // Unanswered, so no follow-up read's window lands after the next tick's timer.
    h.scripts_usdc = true;
    let mut now = 10_000.0;
    let mut tick = h.tick;
    let fire = |h: &mut Harness, timer, now: f64| {
        h.actions.clear();
        h.handle(now, Event::TimerFired { timer });
        h.collect();
        // The next tick is armed after its reads, whose own 20s windows come first.
        h.actions
            .iter()
            .rev()
            .find_map(|a| match a {
                Action::SetTimer { timer, at_ms } if *at_ms - now >= 7_500.0 => {
                    Some((*timer, *at_ms - now))
                }
                _ => None,
            })
            .expect("next tick")
    };
    let (next, delay) = fire(&mut h, tick, now);
    assert_eq!(delay, 10_000.0, "healthy polling cadence is exact");
    h.reply(
        "orders-pending",
        r#"{"code":"152401","msg":"Access key does not exist","data":[]}"#,
    );
    let mut delays = Vec::new();
    (tick, now) = (next, now + delay);
    for _ in 0..6 {
        let (next, delay) = fire(&mut h, tick, now);
        delays.push(delay);
        (tick, now) = (next, now + delay);
    }
    assert!(delays.iter().all(|d| jittered(*d, 20_000.0)), "{delays:?}");
    assert!(delays.iter().any(|d| *d < 20_000.0), "{delays:?}");
}

/// Fires the account poll at `at`, answers its reads, and returns their logs.
fn poll(h: &mut Harness, at: f64, positions: &str, orders: &str) -> Vec<String> {
    poll_lists(h, at, positions, orders, "")
}

/// `poll`, with `tpsl` as the first TP/SL list page.
fn poll_lists(h: &mut Harness, at: f64, positions: &str, orders: &str, tpsl: &str) -> Vec<String> {
    h.actions.clear();
    h.handle(at, Event::TimerFired { timer: h.tick });
    h.collect();
    h.tick = h
        .actions
        .iter()
        .rev()
        .find_map(|a| match a {
            Action::SetTimer { timer, at_ms } if *at_ms == at + 10_000.0 => Some(*timer),
            _ => None,
        })
        .expect("next poll");
    h.reply(
        "account/positions",
        &format!(r#"{{"code":"0","data":[{positions}]}}"#),
    );
    if h.pending.iter().any(|r| r.url.contains("balances")) {
        h.reply(
            "balances",
            r#"{"code":"0","data":[{"currency":"USDT","balance":"1010","available":"1000","frozen":"10"}]}"#,
        );
    }
    h.reply(
        "orders-pending",
        &format!(r#"{{"code":"0","data":[{orders}]}}"#),
    );
    if h.pending.iter().any(|r| r.url.contains("orders-pending")) {
        h.reply("orders-pending", r#"{"code":"0","data":[]}"#);
    }
    if !tpsl.is_empty() {
        h.reply(
            "orders-tpsl-pending",
            &format!(r#"{{"code":"0","data":[{tpsl}]}}"#),
        );
    }
    for path in ["orders-tpsl-pending", "orders-algo-pending"] {
        if h.pending.iter().any(|r| r.url.contains(path)) {
            h.reply(path, r#"{"code":"0","data":[]}"#);
        }
    }
    h.actions
        .iter()
        .filter_map(|a| match a {
            Action::Notice(safe_cex_engine::Notice::Event(event)) => Some(event.message.clone()),
            _ => None,
        })
        .collect()
}

#[test]
fn one_malformed_rest_row_keeps_its_stored_copy_while_valid_peers_commit() {
    let instruments = INSTRUMENT.replace(
        "]}",
        &format!(
            ",{}]}}",
            INSTRUMENT[INSTRUMENT.find("[{").unwrap() + 1..INSTRUMENT.rfind("}]").unwrap() + 1]
                .replace("BTC", "ETH")
        ),
    );
    let mut h = Harness::with_instruments(&instruments);
    h.seed();
    let eth = POSITION.replace("BTC-USDT", "ETH-USDT");
    let order = |id: &str, price: &str| {
        format!(
            r#"{{"instId":"BTC-USDT","orderCategory":"normal","orderId":"{id}","side":"buy","size":"1","price":"{price}","state":"live"}}"#
        )
    };
    poll(
        &mut h,
        10_000.0,
        &format!("{POSITION},{eth}"),
        &format!("{},{}", order("a", "60000"), order("b", "61000")),
    );
    let stored_position = h.e.store().position("ETHUSDT").unwrap().clone();
    let stored_order = h.e.store().order("b").unwrap().clone();
    let balance = h.e.store().balance().clone();

    let btc = POSITION.replace("\"positions\":\"4\"", "\"positions\":\"5\"");
    let bad_eth = eth.replace("\"positions\":\"4\"", "\"positions\":null");
    let bad_order = order("b", "61000").replace("\"size\":\"1\"", "\"filledSize\":null");
    for round in 0..2 {
        let logs = poll(
            &mut h,
            20_000.0 + 10_000.0 * f64::from(round),
            &format!("{btc},{bad_eth}"),
            &format!("{},{bad_order}", order("a", "60001")),
        );
        let store = h.e.store();
        assert_eq!(store.position("BTCUSDT").unwrap().contracts, 0.005);
        assert_eq!(store.position("ETHUSDT"), Some(&stored_position));
        assert_eq!(store.order("a").unwrap().price, 60001.0);
        assert_eq!(store.order("b"), Some(&stored_order));
        // Used margin and UPnL sum the rows: the balance waits for a clean read.
        assert_eq!(*store.balance(), balance);
        let skips: Vec<_> = logs.iter().filter(|l| l.contains("skipped")).collect();
        let expected: &[&str] = if round == 0 {
            &[
                "BloFin skipped malformed position row ETH-USDT",
                "BloFin skipped malformed order row b",
            ]
        } else {
            &[]
        };
        assert_eq!(skips, expected, "{logs:?}");
        assert!(!logs.iter().any(|l| l.contains("null") || l.contains('{')));
    }

    poll(&mut h, 40_000.0, &btc, &order("a", "60001"));
    let store = h.e.store();
    assert!(store.position("ETHUSDT").is_none());
    assert_eq!(store.positions().len(), 1);
    assert!(store.order("b").is_none());
    assert_eq!(store.orders().len(), 1);
}

#[test]
fn kept_attached_tpsl_leg_is_not_duplicated_by_its_parent() {
    let mut h = Harness::new();
    h.seed();
    let parent = r#"{"instId":"BTC-USDT","orderCategory":"normal","orderId":"X","orderType":"limit","side":"buy","size":"1","price":"60000","state":"live","attachAlgoOrders":[{"tpTriggerPrice":"65000","tpOrderPrice":"-1"}]}"#;
    let tpsl = r#"{"instId":"BTC-USDT","tpslId":"T1","orderId":"X","side":"buy","size":"1","tpTriggerPrice":"65000","tpOrderPrice":"-1","state":"live"}"#;
    let legs = |h: &Harness| {
        let mut ids: Vec<_> =
            h.e.store()
                .orders()
                .iter()
                .filter(|o| o.kind == safe_cex_engine::model::OrderType::TakeProfit)
                .map(|o| o.id.clone())
                .collect();
        ids.sort();
        ids
    };
    poll_lists(&mut h, 10_000.0, POSITION, parent, tpsl);
    assert_eq!(legs(&h), ["T1__take_profit"]);
    let leg = h.e.store().order("T1__take_profit").unwrap();
    assert_eq!(leg.parent_id.as_deref(), Some("X"));
    assert_eq!(leg.extra.as_ref().and_then(|extra| extra.stop_scope), None);
    let bad = tpsl.replace("\"size\":\"1\"", "\"filledSize\":null");
    let logs = poll_lists(&mut h, 20_000.0, POSITION, parent, &bad);
    assert!(
        logs.iter()
            .any(|l| l == "BloFin skipped malformed order row T1"),
        "{logs:?}"
    );
    assert_eq!(legs(&h), ["T1__take_profit"]);
    poll_lists(&mut h, 30_000.0, POSITION, parent, "");
    assert_eq!(legs(&h), ["X__take_profit"]);
}

#[test]
fn row_report_order_aliases_rearm_on_decode_even_when_the_read_cannot_commit() {
    let mut h = Harness::new();
    h.seed();
    let bad = ["order-alias", "tpsl-alias", "algo-alias"]
        .map(|id| format!(r#"{{"instId":"BTC-USDT","orderId":"{id}","filledSize":null}}"#))
        .join(",");
    let skips = |logs: Vec<String>| {
        logs.into_iter()
            .filter(|message| message.starts_with("BloFin skipped malformed order row"))
            .collect::<Vec<_>>()
    };
    let expected = ["order-alias", "tpsl-alias", "algo-alias"]
        .map(|id| format!("BloFin skipped malformed order row {id}"));
    assert_eq!(skips(poll(&mut h, 10_000.0, POSITION, &bad)), expected);
    assert!(skips(poll(&mut h, 20_000.0, POSITION, &bad)).is_empty());

    // Decoding rearms all aliases before market mapping. The unidentified next
    // row fails this read, preventing the clean accepted-read clear as a shortcut.
    let decoded = r#"{"instId":"FILTERED-USD","orderId":"order-alias","tpslId":"tpsl-alias","algoId":"algo-alias","side":"buy","size":"1","price":"100","state":"live"}"#;
    poll(
        &mut h,
        30_000.0,
        POSITION,
        &format!("{decoded},{{\"filledSize\":null}}"),
    );
    assert_eq!(skips(poll(&mut h, 40_000.0, POSITION, &bad)), expected);
    assert!(h.e.store().orders().is_empty());
}

#[test]
fn row_report_position_decode_rearms_before_a_held_snapshot_and_keeps_empty_identity() {
    let mut h = Harness::new();
    h.seed();
    let bad = POSITION.replace("\"positions\":\"4\"", "\"positions\":null");
    let messages = |logs: Vec<String>| {
        logs.into_iter()
            .filter(|message| message.starts_with("BloFin skipped malformed position row"))
            .collect::<Vec<_>>()
    };
    assert_eq!(
        messages(poll(&mut h, 10_000.0, &bad, "")),
        ["BloFin skipped malformed position row BTC-USDT"]
    );
    assert!(messages(poll(&mut h, 20_000.0, &bad, "")).is_empty());
    let held = format!("{POSITION},{{\"positions\":null}}");
    assert_eq!(
        messages(poll(&mut h, 30_000.0, &held, "")),
        ["BloFin skipped malformed position row without an instrument"]
    );
    assert_eq!(
        messages(poll(&mut h, 40_000.0, &bad, "")),
        ["BloFin skipped malformed position row BTC-USDT"]
    );
    assert_eq!(h.e.store().position("BTCUSDT").unwrap().contracts, 0.004);
}

#[test]
fn row_report_position_decode_rearms_only_its_key_before_a_later_failed_row() {
    let mut h = Harness::with_instruments(PARTIAL_INSTRUMENTS);
    h.seed();
    let bad = POSITION.replace("\"positions\":\"4\"", "\"positions\":null");
    let anonymous = r#"{"positions":null}"#;
    let messages = |logs: Vec<String>| {
        logs.into_iter()
            .filter(|message| message.starts_with("BloFin skipped malformed position row"))
            .collect::<Vec<_>>()
    };
    assert_eq!(
        messages(poll(&mut h, 10_000.0, &format!("{bad},{anonymous}"), "")).len(),
        2
    );
    // This malformed-catalogue row fails the whole read after decoding BTC.
    // No balance/commit clear can explain rearming BTC or erase anonymous memory.
    let failed = format!(r#"{POSITION},{{"instId":"BAD-USDT","positions":null}},{anonymous}"#);
    assert!(messages(poll(&mut h, 20_000.0, &failed, "")).is_empty());
    assert_eq!(
        messages(poll(&mut h, 30_000.0, &format!("{bad},{anonymous}"), "")),
        ["BloFin skipped malformed position row BTC-USDT"]
    );
}

#[test]
fn row_report_once_does_not_upgrade_after_the_retained_position_is_removed() {
    let mut h = Harness::new();
    h.open_private();
    h.seed();
    let bad = POSITION.replace("\"positions\":\"4\"", "\"positions\":null");
    poll(&mut h, 10_000.0, &bad, "");
    let reports: Vec<_> = h
        .actions
        .iter()
        .filter_map(|action| match action {
            Action::Notice(safe_cex_engine::Notice::Event(event))
                if event.message == "BloFin skipped malformed position row BTC-USDT" =>
            {
                Some(event.level)
            }
            _ => None,
        })
        .collect();
    assert_eq!(reports, [safe_cex_engine::Level::Warn]);
    h.ws(r#"{"arg":{"channel":"positions"},"data":[]}"#);
    assert!(h.e.store().positions().is_empty());
    let logs = poll(&mut h, 20_000.0, &bad, "");
    assert!(
        !logs
            .iter()
            .any(|message| message == "BloFin skipped malformed position row BTC-USDT"),
        "native Once remains quiet even when the next skip would be Error"
    );
}

fn prefix_overflow_event(quantity: &str, average: &str) -> String {
    order_event("prefix-overflow", quantity, "partially_filled").replace(
        "\"averagePrice\":\"100\"",
        &format!("\"averagePrice\":\"{average}\""),
    )
}

fn known_live_prefix_for_price_overflow() -> Harness {
    let mut h = Harness::new();
    h.open_private();
    h.seed();
    h.e.take_frame(0.0);
    h.ws(&prefix_overflow_event("1", "1"));
    assert_eq!(executions(h.e.take_frame(1.0).unwrap()), [(1.0, 0.001)]);
    h
}

#[test]
fn incremental_price_overflow_never_reaches_the_announced_fill() {
    let mut h = known_live_prefix_for_price_overflow();
    // The cumulative quote is finite (1.5e308), but /0.5 overflows.
    h.ws(&prefix_overflow_event("1.5", "1e308"));
    let fills = h.e.take_frame(1.0).map(executions).unwrap_or_default();
    assert_eq!(fills, [(0.0, 0.0005)], "it filled, and nothing prices it");
}

#[test]
fn a_correction_after_an_incremental_price_overflow_announces_nothing_again() {
    let mut h = known_live_prefix_for_price_overflow();
    h.ws(&prefix_overflow_event("1.5", "1e308"));
    h.e.take_frame(1.0);
    let corrected = prefix_overflow_event("1.5", "100");
    h.ws(&corrected);
    h.ws(&corrected);
    let fills = h.e.take_frame(1.0).map(executions).unwrap_or_default();
    assert_eq!(fills, [], "the same quantity was already announced");
    for (quantity, average) in [("2", "110"), ("2.5", "120")] {
        h.ws(&prefix_overflow_event(quantity, average));
    }
    assert_eq!(
        executions(h.e.take_frame(1.0).unwrap()),
        [(0.0, 0.0005), (160.0, 0.0005)],
        "not known until two totals fit again, then their difference"
    );
}

#[test]
fn a_pre_tp_sl_order_shows_like_a_normal_one() {
    let mut h = Harness::new();
    h.open_private();
    h.seed();
    h.ws(r#"{"arg":{"channel":"orders"},"data":[{"instId":"BTC-USDT","orderCategory":"pre_tp_sl","orderId":"123","orderType":"limit","side":"buy","size":"1","price":"60000","filledSize":"0","state":"live"}]}"#);
    assert!(h.e.store().order("123").is_some());
}

#[test]
fn refused_startup_read_seeds_only_real_execution_suffixes() {
    const START: f64 = 1_700_000_000_000.;
    let mut h = Harness::new_at(START);
    h.open_private();
    h.modes();
    for (qty, avg, time) in [(6, 120, START + 1.), (8, 130, START + 2.)] {
        let text = startup_execution("123", qty, avg, START - 100., time, "partially_filled");
        h.handle(
            time,
            Event::WsMessage {
                socket: h.private,
                text: &text,
            },
        );
        h.collect();
    }
    assert!(executions(h.e.take_frame(START + 2.).unwrap()).is_empty());
    startup_reply_at(
        &mut h,
        "orders-pending",
        &startup_orders(4, 100),
        START + 3.,
    );
    finish_startup_orders(&mut h, START + 4.);
    assert_eq!(
        executions(h.e.take_frame(START + 4.).unwrap()),
        [(160., 0.002), (160., 0.002)]
    );
    assert_eq!(h.e.store().order("123").unwrap().filled, 0.008);
    let frame = h.e.snapshot_frame(START + 4.).to_vec();
    let cover = safe_cex_engine::wire::sections(&frame)
        .find(|(k, _)| *k == safe_cex_engine::wire::section::ORDERS_READ)
        .map(|(_, p)| f64::from_le_bytes(p[8..16].try_into().unwrap()));
    assert!(
        cover.is_none_or(|v| v.is_nan()),
        "refused startup rows prove no cover: {cover:?}"
    );
    let text = startup_execution("123", 8, 130, START - 100., START + 2., "partially_filled");
    h.handle(
        START + 5.,
        Event::WsMessage {
            socket: h.private,
            text: &text,
        },
    );
    h.collect();
    assert!(
        h.e.take_frame(START + 5.)
            .map(executions)
            .unwrap_or_default()
            .is_empty()
    );
}

/// A reduce-only row on a flat account; BloFin accepts it, then cancels it without a reason.
fn reduce_only_event(id: &str, state: &str, created: u64, updated: u64) -> String {
    format!(
        r#"{{"arg":{{"channel":"orders"}},"data":[{{"instId":"BTC-USDT","orderCategory":"normal","orderId":"{id}","orderType":"limit","side":"sell","size":"200","price":"60200","reduceOnly":"true","createTime":"{created}","updateTime":"{updated}","filledSize":"0","averagePrice":"0","state":"{state}"}}]}}"#
    )
}

fn flat_harness() -> Harness {
    let mut h = Harness::new();
    h.open_private();
    h.modes();
    h.reply("account/positions", r#"{"code":"0","data":[]}"#);
    h.reply(
        "balances",
        r#"{"code":"0","data":[{"currency":"USDT","balance":"11012","available":"11012","frozen":"0"}]}"#,
    );
    for path in [
        "orders-pending",
        "orders-tpsl-pending",
        "orders-algo-pending",
    ] {
        h.reply(path, r#"{"code":"0","data":[]}"#);
    }
    h.actions.clear();
    h
}

fn rejections(h: &mut Harness) -> Vec<String> {
    std::mem::take(&mut h.actions)
        .into_iter()
        .filter_map(|a| match a {
            Action::Notice(safe_cex_engine::Notice::Event(event))
                if event.code == "order.rejected" =>
            {
                let reason = ("exchangeCancel", "reduceOnly".into());
                assert!(event.fields.contains(&reason), "{event:?}");
                Some(event.message)
            }
            _ => None,
        })
        .collect()
}

fn blofin_cancelled(id: &str) -> String {
    format!(
        "BloFin cancelled the reduce-only sell BTCUSDT order (ID {id}) seconds after accepting it. \
         Reduce-only orders are cancelled when there is no position to reduce."
    )
}

/// BloFin's cancel names no cause, so none is ever stored.
fn reason(h: &Harness, id: &str) -> Option<safe_cex_engine::model::RejectReason> {
    h.e.store()
        .order(id)
        .and_then(|order| order.extra.as_ref().and_then(|extra| extra.reject_reason))
}

fn assert_quiet_cancel(h: &mut Harness, id: &str) {
    use safe_cex_engine::model::OrderStatus;
    assert_eq!(
        h.e.store().order(id).unwrap().status,
        OrderStatus::Canceled,
        "{id}"
    );
    assert_eq!(reason(h, id), None, "{id}");
    assert!(rejections(h).is_empty(), "{id}");
}

// Debbi, 2026-11-30: two reduce-only sells appeared and vanished with no message.
#[test]
fn a_reduce_only_order_cancelled_on_arrival_is_announced_once_without_a_cause() {
    use safe_cex_engine::model::OrderStatus;
    let mut h = flat_harness();
    h.ws(&reduce_only_event("601", "live", 1_000, 1_000));
    h.ws(&reduce_only_event("601", "canceled", 1_000, 1_040));
    assert_eq!(
        h.e.store().order("601").unwrap().status,
        OrderStatus::Canceled
    );
    assert_eq!(reason(&h, "601"), None);
    assert_eq!(rejections(&mut h), [blofin_cancelled("601")]);
    h.ws(&reduce_only_event("601", "canceled", 1_000, 1_080));
    assert!(
        rejections(&mut h).is_empty(),
        "a repeated terminal frame must not announce again"
    );
}

// Two reduce-only sells cancelled together read as two messages, not one repeated (Debbi had two).
#[test]
fn two_reduce_only_cancels_on_one_symbol_are_announced_apart() {
    let mut h = flat_harness();
    h.ws(&reduce_only_event("612", "live", 1_000, 1_000));
    h.ws(&reduce_only_event("613", "live", 1_000, 1_000));
    h.ws(&reduce_only_event("612", "canceled", 1_000, 1_040));
    h.ws(&reduce_only_event("613", "canceled", 1_000, 1_040));
    assert_eq!(
        rejections(&mut h),
        [blofin_cancelled("612"), blofin_cancelled("613")]
    );
}

// The terminal set keeps 500 ids; a cancel replayed after it forgot this one finds the stored
// order already cancelled and stays quiet.
#[test]
fn a_cancel_replayed_after_its_id_left_the_terminal_set_stays_quiet() {
    let mut h = flat_harness();
    h.ws(&reduce_only_event("614", "live", 1_000, 1_000));
    h.ws(&reduce_only_event("614", "canceled", 1_000, 1_040));
    assert_eq!(rejections(&mut h), [blofin_cancelled("614")]);
    for i in 0..501 {
        let id = format!("9{i:04}");
        h.ws(&reduce_only_event(&id, "filled", 1_000, 1_000).replace(
            r#""filledSize":"0","averagePrice":"0""#,
            r#""filledSize":"200","averagePrice":"60200""#,
        ));
    }
    h.actions.clear();
    h.ws(&reduce_only_event("614", "canceled", 1_000, 1_040));
    assert_quiet_cancel(&mut h, "614");
}

// A cancel for an order this account never saw live announces nothing.
#[test]
fn a_reduce_only_cancel_for_an_unseen_order_stays_quiet() {
    let mut h = flat_harness();
    h.ws(&reduce_only_event("615", "canceled", 1_000, 1_040));
    assert!(rejections(&mut h).is_empty());
}

// The notice states only that BloFin cancelled it, so a close cancelled moments after its
// position closed is announced too: accurate, though not a refusal (accepted, TEAL 2026-11-30).
#[test]
fn a_close_cancelled_moments_after_its_position_closed_is_announced_without_a_cause() {
    let mut h = flat_harness();
    h.ws(&format!(
        r#"{{"arg":{{"channel":"positions"}},"data":[{POSITION}]}}"#
    ));
    h.ws(&reduce_only_event("602", "live", 1_000, 1_000));
    h.ws(r#"{"arg":{"channel":"positions"},"data":[]}"#);
    h.ws(&reduce_only_event("602", "canceled", 1_000, 1_040));
    assert_eq!(reason(&h, "602"), None);
    assert_eq!(rejections(&mut h), [blofin_cancelled("602")]);
}

// A close order outliving its position long after it rested is housekeeping: no notice.
#[test]
fn a_reduce_only_order_cancelled_long_after_it_rested_stays_quiet() {
    let mut h = flat_harness();
    h.ws(&reduce_only_event("603", "live", 1_000, 1_000));
    h.ws(&reduce_only_event("603", "canceled", 1_000, 3_600_000));
    assert_quiet_cancel(&mut h, "603");
}

// The trader's own cancel is not BloFin cancelling it.
#[test]
fn a_reduce_only_order_the_user_cancels_on_arrival_stays_quiet() {
    let mut h = flat_harness();
    h.ws(&reduce_only_event("604", "live", 1_000, 1_000));
    h.ws(&reduce_only_event("604", "canceled", 1_000, 1_040).replace(
        r#""state":"canceled""#,
        r#""state":"canceled","cancelSource":"user_canceled""#,
    ));
    assert_quiet_cancel(&mut h, "604");
}

// Missing or reversed times cannot place the cancel inside the window.
#[test]
fn a_reduce_only_cancel_without_ordered_times_stays_quiet() {
    let mut h = flat_harness();
    h.ws(&reduce_only_event("605", "live", 1_000, 1_000));
    h.ws(&reduce_only_event("605", "canceled", 1_000, 1_000).replace(r#","updateTime":"1000""#, ""));
    assert_quiet_cancel(&mut h, "605");
    h.ws(&reduce_only_event("606", "live", 2_000, 2_000));
    h.ws(&reduce_only_event("606", "canceled", 2_000, 1_000));
    assert_quiet_cancel(&mut h, "606");
    h.ws(&reduce_only_event("607", "live", 0, 0));
    h.ws(&reduce_only_event("607", "canceled", 0, 0)
        .replace(r#","createTime":"0","updateTime":"0""#, ""));
    assert_quiet_cancel(&mut h, "607");
}

// Only an explicit zero fill, with no fill seen before, counts as unfilled.
#[test]
fn a_reduce_only_cancel_without_proof_of_no_fill_stays_quiet() {
    let mut h = flat_harness();
    h.ws(&reduce_only_event("608", "live", 1_000, 1_000));
    h.ws(&reduce_only_event("608", "canceled", 1_000, 1_040).replace(r#""filledSize":"0","#, ""));
    assert_quiet_cancel(&mut h, "608");
    h.ws(&reduce_only_event("609", "live", 1_000, 1_000));
    h.ws(
        &reduce_only_event("609", "partially_filled", 1_000, 1_020).replace(
            r#""filledSize":"0","averagePrice":"0""#,
            r#""filledSize":"50","averagePrice":"60200""#,
        ),
    );
    h.ws(&reduce_only_event("609", "canceled", 1_000, 1_040).replace(r#""filledSize":"0","#, ""));
    assert!(rejections(&mut h).is_empty());
    assert_eq!(reason(&h, "609"), None);
}

// A fill reported without a price leaves no execution baseline, but the stored order still
// shows it filled; a stale zero-fill cancel after it must not announce.
#[test]
fn a_reduce_only_cancel_after_an_unpriced_fill_stays_quiet() {
    let mut h = flat_harness();
    h.ws(&reduce_only_event("610", "live", 1_000, 1_000));
    h.ws(&reduce_only_event("610", "partially_filled", 1_000, 1_020)
        .replace(r#""filledSize":"0""#, r#""filledSize":"50""#));
    assert!(h.e.store().order("610").unwrap().filled > 0.0);
    h.ws(&reduce_only_event("610", "canceled", 1_000, 1_040));
    assert!(rejections(&mut h).is_empty());
    assert_eq!(reason(&h, "610"), None);
}

// An ordinary order cancelled quickly says nothing.
#[test]
fn a_quick_cancel_of_an_ordinary_order_stays_quiet() {
    let mut h = flat_harness();
    let ordinary = |state| {
        reduce_only_event(
            "611",
            state,
            1_000,
            if state == "live" { 1_000 } else { 1_040 },
        )
        .replace(r#""reduceOnly":"true""#, r#""reduceOnly":"false""#)
    };
    h.ws(&ordinary("live"));
    h.ws(&ordinary("canceled"));
    assert_quiet_cancel(&mut h, "611");
}

#[test]
fn authoritative_position_size_must_be_readable_before_certifying_flat() {
    for size in [Some("bad"), None, Some("0")] {
        let mut h = Harness::new();
        h.modes();
        let row = match size {
            Some(size) => {
                POSITION.replace("\"positions\":\"4\"", &format!("\"positions\":\"{size}\""))
            }
            None => POSITION.replace("\"positions\":\"4\",", ""),
        };
        h.reply(
            "account/positions",
            &format!(r#"{{"code":"0","data":[{row}]}}"#),
        );
        if h.pending
            .iter()
            .any(|request| request.url.contains("balances"))
        {
            h.reply("balances", r#"{"code":"0","data":[{"currency":"USDT","balance":"1010","available":"1000","frozen":"10"}]}"#);
        }
        assert_eq!(
            h.e.store().positions_complete(),
            size == Some("0"),
            "{size:?}"
        );
    }
}

/// Each order decision the engine reported: its code, order id and message.
fn order_decisions(actions: Vec<Action>) -> Vec<(&'static str, String, String)> {
    use safe_cex_engine::log::{Value, code};
    actions
        .into_iter()
        .filter_map(|action| match action {
            Action::Notice(safe_cex_engine::Notice::Event(event))
                if matches!(event.code, code::ORDER_ACCEPTED | code::ORDER_REJECTED) =>
            {
                let id = event.fields.iter().find_map(|(name, value)| match value {
                    Value::Str(id) if *name == "orderId" => Some(id.to_string()),
                    _ => None,
                });
                Some((
                    event.code,
                    id.unwrap_or_default(),
                    event.message.to_string(),
                ))
            }
            _ => None,
        })
        .collect()
}

#[test]
fn every_order_decision_names_the_placed_order() {
    let accepted = |id: &str| {
        (
            "order.accepted",
            id.to_string(),
            "Order accepted".to_string(),
        )
    };
    let post_only = |id: &str, state: &str, source: &str| {
        reduce_only_event(id, state, 1_000, 1_040)
            .replace("\"reduceOnly\":\"true\"", "\"reduceOnly\":\"false\"")
            .replace("\"orderType\":\"limit\"", "\"orderType\":\"post_only\"")
            .replace(
                "\"averagePrice\"",
                &format!("\"cancelSource\":\"{source}\",\"averagePrice\""),
            )
    };
    let mut h = flat_harness();
    let mut decisions = |text: &str| {
        h.ws(text);
        order_decisions(std::mem::take(&mut h.actions))
    };
    assert_eq!(
        decisions(&reduce_only_event("701", "live", 1_000, 1_000)),
        [accepted("701")]
    );
    assert_eq!(
        decisions(&reduce_only_event("701", "canceled", 1_000, 1_040)),
        [("order.rejected", "701".to_string(), blofin_cancelled("701"))]
    );
    assert_eq!(decisions(&post_only("702", "live", "")), [accepted("702")]);
    let refused = decisions(&post_only("702", "canceled", "system_canceled"));
    assert_eq!(
        (refused[0].0, refused[0].1.as_str()),
        ("order.rejected", "702")
    );
    assert!(
        refused[0]
            .2
            .ends_with(safe_cex_engine::error::POST_ONLY_REFUSED)
    );
    assert_eq!(decisions(&post_only("703", "live", "")), [accepted("703")]);
    assert_eq!(
        decisions(&post_only("703", "canceled", "user_canceled")),
        []
    );
    // A TP/SL order is stored per leg, and placed under its own id.
    let tpsl = r#"{"arg":{"channel":"orders-algo"},"data":[{"instId":"BTC-USDT","tpslId":"704","orderType":"conditional","side":"sell","size":"-1","tpTriggerPrice":"70000","slTriggerPrice":"50000","reduceOnly":"true","state":"live","createTime":"1000","updateTime":"1000"}]}"#;
    assert_eq!(decisions(tpsl), [accepted("704")]);
}

/// TEAL-1504: `order_failed` is a trigger BloFin refused as it fired; any other end is not.
#[test]
fn a_trigger_that_fails_as_it_fires_is_marked_as_refused() {
    use safe_cex_engine::model::OrderSide;
    use safe_cex_engine::refused_trigger::{RefusedTrigger, TriggerRefusal, Triggered};
    // A failed trigger entry as recorded 2027-01-01, with made-up values. No failed TP/SL row is recorded:
    // those are the recorded live row with the same state.
    let trigger = r#"{"instType":"SWAP","instId":"BTC-USDT","algoId":"801","clientOrderId":"mine","size":"4","orderType":"trigger","side":"SIDE","positionSide":"POS","positionId":"","marginMode":"cross","state":"STATE","leverage":"1","createTime":"1000","updateTime":"1000","actualSize":null,"reduceOnly":"REDUCE","triggerPrice":"59000","triggerPriceType":"last","orderPrice":"-1","attachAlgoOrders":null}"#;
    let tpsl = r#"{"instType":"SWAP","instId":"BTC-USDT","tpslId":"801","algoId":"801","clientOrderId":"mine","positionId":"","sourceOrderId":"","size":null,"orderType":"conditional","side":"SIDE","positionSide":"POS","marginMode":"cross","leverage":"10","state":"STATE","tpTriggerPrice":TP,"tpTriggerPriceType":null,"tpOrderPrice":null,"slTriggerPrice":SL,"slTriggerPriceType":null,"slOrderPrice":"-1","triggerPrice":null,"triggerPriceType":"last","orderPrice":null,"actualSize":"","actualSide":"FIRED","reduceOnly":"REDUCE","cancelType":"not_canceled","amendResult":null,"createTime":"1000","updateTime":"1000"}"#;
    let tpsl = |sl: &str, tp: &str, fired: &str| {
        tpsl.replace("SL,", &format!("{sl},"))
            .replace("TP,", &format!("{tp},"))
            .replace("FIRED", fired)
    };
    let (sl, tp, none) = (r#""50000""#, r#""70000""#, "null");
    let (stop, target, pair) = (Triggered::StopLoss, Triggered::TakeProfit, Triggered::Pair);
    for (row, side, position, reduce, expected) in [
        // The recorded case: an entry, so no position lost its stop.
        (trigger.to_owned(), "buy", "long", "false", None),
        (trigger.to_owned(), "buy", "net", "false", None),
        // A closing trigger order may be a stop or a target.
        (trigger.to_owned(), "sell", "net", "true", Some(pair)),
        (trigger.to_owned(), "sell", "long", "false", Some(pair)),
        (tpsl(sl, none, ""), "sell", "net", "true", Some(stop)),
        (tpsl(none, tp, ""), "sell", "long", "true", Some(target)),
        (tpsl(sl, tp, ""), "sell", "net", "true", Some(pair)),
        (tpsl(sl, tp, "sl"), "sell", "net", "true", Some(stop)),
        (tpsl(sl, tp, "tp"), "sell", "net", "true", Some(target)),
    ] {
        let mut h = flat_harness();
        let mut told = |state: &str| {
            let row = row
                .replace("SIDE", side)
                .replace("POS", position)
                .replace("REDUCE", reduce)
                .replace("STATE", state);
            h.ws(&format!(
                r#"{{"action":"update","arg":{{"channel":"orders-algo"}},"data":[{row}]}}"#
            ));
            std::mem::take(&mut h.actions)
                .into_iter()
                .filter_map(|action| match action {
                    Action::Notice(safe_cex_engine::Notice::Event(event))
                        if event.code == "order.rejected" =>
                    {
                        Some(event)
                    }
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        assert!(told("live").is_empty());
        let notices = told("order_failed");
        assert_eq!(notices.len(), 1, "{row}");
        assert!(told("order_failed").is_empty(), "told once: {row}");
        assert!(notices[0].fields.contains(&("fired", true.into())));
        assert!(notices[0].message.starts_with("BloFin refused your "));
        let marked = RefusedTrigger::read(&notices[0]);
        assert_eq!(marked.as_ref().map(|m| m.triggered), expected, "{row}");
        if let Some(marked) = marked {
            assert_eq!(marked.refusal, TriggerRefusal::Other);
            assert_eq!(marked.side, OrderSide::Sell);
            assert_eq!(&*marked.order_id, "801");
            assert_eq!(marked.client_order_id.as_deref(), Some("mine"));
        }
    }
}

/// Recorded 2027-01-01: a closing stop that fires without a position ends as a system cancel.
#[test]
fn a_trigger_that_is_cancelled_is_not_marked_as_refused() {
    use safe_cex_engine::refused_trigger::RefusedTrigger;
    for source in ["system_canceled", "user_canceled", ""] {
        let mut h = flat_harness();
        for state in ["live", "canceled"] {
            h.ws(&format!(
                r#"{{"arg":{{"channel":"orders-algo"}},"data":[{{"instType":"SWAP","instId":"BTC-USDT","tpslId":"802","algoId":"802","size":"4","orderType":"conditional","side":"sell","positionSide":"net","state":"{state}","slTriggerPrice":"50000","slOrderPrice":"-1","actualSide":"","reduceOnly":"true","cancelType":"{source}","cancelSource":"{source}","filledSize":"0","createTime":"1000","updateTime":"1000"}}]}}"#
            ));
        }
        assert!(
            !std::mem::take(&mut h.actions).iter().any(|action| matches!(
                action,
                Action::Notice(safe_cex_engine::Notice::Event(event))
                    if RefusedTrigger::read(event).is_some()
            ))
        );
    }
}

const FLAT: &str = r#"{"code":"0","data":[]}"#;

const LOST: &str = r#"{"arg":{"channel":"positions"},"action":1,"data":[]}"#;

/// Fires the re-read a lost position update arms, `delay` from now.
fn fire_reread(h: &mut Harness, delay: f64) {
    let due = h.now + delay;
    let timer = (h.actions.iter())
        .find_map(|action| match action {
            Action::SetTimer { timer, at_ms } if *at_ms == due => Some(*timer),
            _ => None,
        })
        .unwrap_or_else(|| panic!("read again after {delay}"));
    h.actions.clear();
    h.handle(due, Event::TimerFired { timer });
    h.collect();
}

/// TEAL-1296: a position message the SDK cannot read whole is an update it lost.
#[test]
fn a_position_push_that_cannot_be_read_has_the_list_read_again() {
    for lost in [
        r#"{"arg":{"channel":"positions"},"action":1,"data":[]}"#,
        r#"{"arg":{"channel":"positions"},"data":{}}"#,
        r#"{"arg":{"channel":"positions"},"data":[{"instId":"BTC-USDT","positions":{}}]}"#,
        r#"{"arg":{"channel":"positions"},"data":[{"positions":{}}]}"#,
    ] {
        let mut h = Harness::new();
        h.open_private();
        h.seed();
        assert!(h.e.store().positions_complete());
        h.actions.clear();
        h.ws(lost);
        assert!(!h.e.store().positions_complete(), "{lost}");
        fire_reread(&mut h, 500.0);
        h.reply("account/positions", FLAT);
        h.reply("balances", BALANCES);
        assert!(h.e.store().positions().is_empty() && h.e.store().positions_complete());
    }
}

/// TEAL-1296: the read already out cannot answer for the lost update, so another follows it.
#[test]
fn a_position_update_lost_while_a_read_is_out_is_read_after_it() {
    let mut h = Harness::new();
    h.open_private();
    h.seed();
    h.actions.clear();
    h.ws(LOST);
    fire_reread(&mut h, 500.0);
    let older = h.take("account/positions");
    h.ws(LOST);
    fire_reread(&mut h, 1_000.0);
    assert!(
        !h.pending
            .iter()
            .any(|r| r.url.contains("account/positions")),
        "one read at a time"
    );
    h.respond(older, FLAT);
    h.reply("balances", BALANCES);
    assert!(!h.e.store().positions_complete() && !h.e.store().positions().is_empty());
    let soon = h.now + 500.0;
    assert!(
        !(h.actions.iter()).any(|a| matches!(a, Action::SetTimer { at_ms, .. } if *at_ms == soon)),
        "only the lost update's own growing wait"
    );
    fire_reread(&mut h, 1_000.0);
    h.reply("account/positions", FLAT);
    h.reply("balances", BALANCES);
    assert!(h.e.store().positions().is_empty() && h.e.store().positions_complete());
    h.actions.clear();
    h.ws(r#"{"arg":{"channel":"positions"},"data":[]}"#);
    assert!(
        !(h.actions.iter()).any(|a| matches!(a, Action::SetTimer { .. })),
        "a push that was read asks for nothing"
    );
}

/// TEAL-1296: accounts share an address and its rate limit, so pushes that keep failing are read
/// after ever longer, up to the regular 10 s, until one can be read.
#[test]
fn position_pushes_that_keep_failing_are_read_after_ever_longer() {
    let mut h = Harness::new();
    h.open_private();
    h.seed();
    for delays in [
        &[
            500.0, 1_000.0, 2_000.0, 4_000.0, 8_000.0, 10_000.0, 10_000.0,
        ][..],
        &[500.0, 1_000.0],
    ] {
        for delay in delays {
            h.actions.clear();
            h.ws(LOST);
            h.ws(LOST);
            fire_reread(&mut h, *delay);
            h.reply("account/positions", FLAT);
            h.reply("balances", BALANCES);
            assert!(h.e.store().positions_complete());
        }
        h.ws(r#"{"arg":{"channel":"positions"},"data":[]}"#);
    }
}
