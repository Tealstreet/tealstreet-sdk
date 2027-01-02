//! Documented spot metadata, balances and spot asset ID payloads.
//! https://hyperliquid.gitbook.io/hyperliquid-docs/for-developers/api/info-endpoint/spot
mod support;
use safe_cex_engine::model::*;
use safe_cex_engine::{
    Action, Command, Engine, Event, HttpRequest, Notice, PublicFeedPolicy, Query, SocketChannel,
    SocketId, Venue,
};
use safe_cex_venue_hyperliquid::{Hyperliquid, Options};
use support::Plain;
use support::prepared_now;
/// Native cadence of the venue's recurring account poll; policy scales it.
const POLL_MS: f64 = 10_000.0;

const META: &str = r#"[{"tokens":[{"name":"USDC","index":0,"szDecimals":8},{"name":"PURR","index":1,"szDecimals":0},{"name":"HFUN","index":2,"szDecimals":2}],"universe":[{"name":"PURR/USDC","tokens":[1,0],"index":0},{"name":"@1","tokens":[2,0],"index":1}]},[{"coin":"@1","midPx":"0.00093722","markPx":"0.00094","prevDayPx":"0.0009","dayNtlVlm":"937.22"},{"coin":"PURR/USDC","midPx":"0.209265","markPx":"0.14","prevDayPx":"0.20432","dayNtlVlm":"8906.0"}]]"#;
fn ready(private: bool) -> (Engine<Hyperliquid>, SocketId) {
    ready_with_policy(private, PublicFeedPolicy::Direct)
}
fn ready_with_policy(private: bool, policy: PublicFeedPolicy) -> (Engine<Hyperliquid>, SocketId) {
    let mut e = support::private_engine(
        Options {
            public_data_only: !private,
            key: Some("0x14791697260e4c9a71f18484c9f997b308e59325".into()),
            application_id: Some("0x14791697260e4c9a71f18484c9f997b308e59325".into()),
            ..Options::default()
        },
        "0x0123456789012345678901234567890123456789012345678901234567890123".into(),
        true,
    );
    e.set_public_feed_policy(policy).unwrap();
    e.start(1000.0);
    let r = take_http(&mut e);
    assert_eq!(support::kind(&r), "spotMetaAndAssetCtxs");
    support::reply(&mut e, &r, 200, META);
    let mut socket = None;
    for a in e.drain_plain().collect::<Vec<_>>() {
        match a {
            Action::WsConnect {
                socket: s,
                channel,
                url,
                ..
            } => {
                // The hosts send it through a port that leads to the perps' host, which serves this name too.
                assert_eq!(url, "wss://api.hyperliquid.xyz/ws");
                assert_eq!(
                    channel,
                    Some(if private {
                        SocketChannel::Private
                    } else {
                        SocketChannel::Public
                    })
                );
                socket = Some(s);
            }
            Action::Http(r) if support::kind(&r) == "frontendOpenOrders" => {
                support::reply(&mut e, &r, 200, "[]");
            }
            Action::Http(r) => {
                assert_eq!(support::kind(&r), "spotClearinghouseState");
                support::reply(
                    &mut e,
                    &r,
                    200,
                    r#"{"balances":[{"coin":"USDC","token":0,"hold":"2","total":"14.625485"},{"coin":"PURR","token":1,"hold":"10","total":"2000"}]}"#,
                );
            }
            _ => {}
        }
    }
    let s = socket.unwrap();
    e.handle(1000.0, Event::WsOpened { socket: s });
    (e, s)
}
fn take_http(e: &mut Engine<Hyperliquid>) -> HttpRequest {
    e.drain_plain()
        .find_map(|a| {
            if let Action::Http(r) = a {
                Some(r)
            } else {
                None
            }
        })
        .unwrap()
}
/// A cancel-then-replace amend sizes the order and nothing else: a spot order never
/// needs the builder approval, so no approval is read (TEAL-950).
fn size_only(e: &mut Engine<Hyperliquid>) {
    let reads: Vec<_> = e
        .drain_plain()
        .filter_map(|a| match a {
            Action::Http(r) => Some(r),
            _ => None,
        })
        .collect();
    let kinds: Vec<_> = reads.iter().map(support::kind).collect();
    assert_eq!(kinds, ["orderStatus"]);
    support::answer_order_status(e, &reads[0]);
}
fn take_prepared_http(e: &mut Engine<Hyperliquid>, now: f64) -> HttpRequest {
    safe_cex_engine::test_support::prepared_actions(e, now)
        .into_iter()
        .find_map(|action| match action {
            Action::Http(request) => Some(request),
            _ => None,
        })
        .expect("prepared native candle HTTP")
}
#[test]
fn metadata_joins_by_coin_and_uses_token_size_precision() {
    let (e, _) = ready(false);
    let m = e.store().market("HFUN/USDC").unwrap();
    assert_eq!(m.id, "@1");
    assert_eq!(m.is_spot, Some(true));
    assert_eq!(m.precision.amount, 0.01);
    assert_eq!(m.precision.price, 0.000001);
    assert!(!m.reduce_only_market);
    let t = e.store().ticker("HFUN/USDC").unwrap();
    assert!((t.volume - 1_000_000.0).abs() < 1e-6);
    assert!(e.store().positions().is_empty());
    assert!(
        e.store()
            .positions()
            .iter()
            .all(|p| p.contracts == 0.0 && p.leverage == 1.0 && p.side == PositionSide::Short)
    );
}
#[test]
fn spot_subscriptions_exclude_perpetual_channels() {
    let (mut e, _) = ready(true);
    let messages = e
        .drain_plain()
        .filter_map(|a| {
            if let Action::WsSend { text, .. } = a {
                Some(text)
            } else {
                None
            }
        })
        .collect::<Vec<_>>();
    let mut types = messages
        .iter()
        .map(|message| {
            serde_json::from_str::<serde_json::Value>(message).unwrap()["subscription"]["type"]
                .as_str()
                .unwrap()
                .to_owned()
        })
        .collect::<Vec<_>>();
    types.sort();
    assert_eq!(
        types,
        [
            "allMids",
            "notification",
            "spotState",
            "userFills",
            "userNonFundingLedgerUpdates"
        ]
    );
    for excluded in ["fastAssetCtxs", "clearinghouseState", "activeAssetData"] {
        assert!(!messages.iter().any(|s| s.contains(excluded)));
    }
}
#[test]
fn balances_keep_native_currency_units_and_mark_notional() {
    let (mut e, s) = ready(true);
    assert!((e.store().balance().total - (14.625485 + 280.0)).abs() < 1e-9);
    assert_eq!(
        e.store().currency_balances().unwrap()[1].balance.total,
        2000.0
    );
    support::message(
        &mut e,
        s,
        2000.0,
        r#"{"channel":"spotState","data":{"spotState":{"balances":[{"coin":"USDC","hold":"3","total":"20"}]}}}"#,
    );
    assert_eq!(e.store().balance().free, 17.0);
    assert_eq!(e.store().coin_balances().unwrap()[0].amount, 20.0);
}
#[test]
fn late_rest_balance_does_not_overwrite_newer_websocket() {
    let (mut e, s) = ready(true);
    support::message(
        &mut e,
        s,
        12_000.0,
        r#"{"channel":"userNonFundingLedgerUpdates","data":{}}"#,
    );
    let request = take_http(&mut e);
    support::message(
        &mut e,
        s,
        2000.0,
        r#"{"channel":"spotState","data":{"spotState":{"balances":[{"coin":"USDC","hold":"3","total":"20"}]}}}"#,
    );
    support::reply(
        &mut e,
        &request,
        200,
        r#"{"balances":[{"coin":"USDC","hold":"0","total":"1"}]}"#,
    );
    assert_eq!(e.store().balance().total, 20.0);
}
fn order(symbol: &str) -> PlaceOrderOpts {
    serde_json::from_str(&format!(r#"{{"symbol":"{symbol}","type":"limit","side":"buy","price":0.00093722,"amount":6208,"clientOrderId":"0x00000000000000000000000000000001"}}"#)).unwrap()
}
#[test]
fn spot_receipt_keeps_canonical_symbol_and_actual_shifted_asset_cloid() {
    let (mut e, _) = ready(true);
    e.drain_plain().for_each(drop);
    e.handle(
        2000.,
        Event::Command(Command::PlaceOrders {
            command: 91,
            orders: vec![order("HFUN/USDC")],
        }),
    );
    let actions = e.drain_plain().collect::<Vec<_>>();
    let (at, receipts) = actions
        .iter()
        .enumerate()
        .find_map(|(i, action)| match action {
            Action::Notice(Notice::CommandProgress {
                command: 91,
                receipts,
            }) => Some((i, receipts)),
            _ => None,
        })
        .unwrap();
    let (write_at, request) = actions
        .iter()
        .enumerate()
        .find_map(|(i, action)| match action {
            Action::Http(request) if request.url.ends_with("/exchange") => Some((i, request)),
            _ => None,
        })
        .unwrap();
    let payload: serde_json::Value =
        serde_json::from_str(request.body.as_deref().unwrap()).unwrap();
    assert!(at < write_at);
    assert_eq!(payload["action"]["orders"][0]["a"], 10001);
    assert_eq!(receipts.len(), 1);
    assert_eq!(receipts[0].symbol, "HFUN/USDC");
    assert_eq!(receipts[0].kind, OrderIdentityKind::ClientOrderId);
    assert_eq!(
        receipts[0].identity,
        payload["action"]["orders"][0]["c"].as_str().unwrap()
    );
}
#[test]
fn signed_spot_order_uses_shifted_asset_and_eight_decimal_cap() {
    let (mut e, _) = ready(true);
    e.drain_plain().for_each(drop);
    e.handle(
        2000.0,
        Event::Command(Command::PlaceOrders {
            command: 9,
            orders: vec![order("HFUN/USDC")],
        }),
    );
    let r = take_http(&mut e);
    let payload: serde_json::Value = serde_json::from_str(r.body.as_deref().unwrap()).unwrap();
    let w = &payload["action"]["orders"][0];
    assert_eq!(w["a"], 10001);
    assert_eq!(w["p"], "0.000937");
    assert_eq!(w["r"], false);
    // TEAL-950: a spot order never needs the approval, and the standalone spot venue
    // never confirms one, so its buy goes out without the builder rather than refused.
    assert!(payload["action"].get("builder").is_none(), "{payload}");
    assert!(
        payload["signature"]["r"]
            .as_str()
            .unwrap()
            .starts_with("0x")
    );
}
#[test]
fn standalone_spot_triggers_are_rejected_before_write() {
    let (mut e, _) = ready(true);
    e.drain_plain().for_each(drop);
    let mut o = order("HFUN/USDC");
    o.kind = OrderType::StopLoss;
    e.handle(
        2000.0,
        Event::Command(Command::PlaceOrders {
            command: 10,
            orders: vec![o],
        }),
    );
    assert!(!e.drain_plain().any(|a| matches!(a, Action::Http(_))));
}

#[test]
fn documented_contexts_without_coin_follow_metadata_order() {
    let mut e = safe_cex_engine::test_support::seeded_engine(Hyperliquid::new_spot(Options {
        public_data_only: true,
        ..Options::default()
    }));
    e.start(1000.0);
    let r = take_http(&mut e);
    support::reply(
        &mut e,
        &r,
        200,
        r#"[{"tokens":[{"name":"USDC","index":0,"szDecimals":8},{"name":"PURR","index":1,"szDecimals":0}],"universe":[{"name":"PURR/USDC","tokens":[1,0],"index":0}]},[{"dayNtlVlm":"8906.0","markPx":"0.14","midPx":"0.209265","prevDayPx":"0.20432"}]]"#,
    );
    assert_eq!(e.store().markets()[0].symbol, "PURR/USDC");
    assert_eq!(e.store().tickers()[0].last, 0.209265);
}
#[test]
fn spot_books_subscribe_all_tiers_and_append_only_worse_levels() {
    let (mut e, s) = ready(false);
    e.drain_plain().for_each(drop);
    e.handle(
        2000.0,
        Event::Command(Command::SubscribeOrderBook {
            symbol: "PURR/USDC".into(),
        }),
    );
    let subscriptions = e
        .drain_plain()
        .filter(|a| matches!(a, Action::WsSend { .. }))
        .count();
    assert_eq!(subscriptions, 6, "five depth tiers and the pair's trades");
    support::message(
        &mut e,
        s,
        2100.0,
        r#"{"channel":"l2Book","data":{"coin":"PURR/USDC","time":2100,"levels":[[{"px":"0.2","sz":"2"},{"px":"0.19999","sz":"3"}],[{"px":"0.21","sz":"4"},{"px":"0.21001","sz":"5"}]]}}"#,
    );
    support::message(
        &mut e,
        s,
        2200.0,
        r#"{"channel":"l2Book","data":{"coin":"PURR/USDC","time":2200,"levels":[[{"px":"0.2","sz":"20"},{"px":"0.1999","sz":"30"}],[{"px":"0.21","sz":"40"},{"px":"0.2101","sz":"50"}]]}}"#,
    );
    let book = e
        .venue()
        .books()
        .find(|(s, _)| *s == "PURR/USDC")
        .unwrap()
        .1;
    assert_eq!(book.bids().len(), 3);
    assert_eq!(book.asks().len(), 3);
}
#[test]
fn malformed_balance_preserves_the_complete_previous_snapshot() {
    let (mut e, s) = ready(true);
    let before = e.store().balance().clone();
    support::message(
        &mut e,
        s,
        2000.0,
        r#"{"channel":"spotState","data":{"spotState":{"balances":[{"coin":"USDC","hold":"0","total":"100"},{"coin":"PURR","hold":"0","total":"NaN"}]}}}"#,
    );
    assert_eq!(*e.store().balance(), before);
    assert_eq!(e.store().currency_balances().unwrap().len(), 2);
}
#[test]
fn spot_currency_valuation_resolves_native_token_id_aliases() {
    let (mut e, s) = ready(true);
    support::message(
        &mut e,
        s,
        2000.0,
        r#"{"channel":"spotState","data":{"spotState":{"balances":[{"coin":"UPURR","token":1,"hold":"1","total":"10"}]}}}"#,
    );
    assert!((e.store().balance().total - 1.4).abs() < 1e-12);
    assert_eq!(e.store().currency_balances().unwrap()[0].currency, "UPURR");
}

#[test]
fn spot_limit_brackets_preserve_caller_cloid_and_never_reduce_only() {
    let (mut e, _) = ready(true);
    e.drain_plain().for_each(drop);
    // AGT-120: a reduce-only order may not carry legs (the engine refuses it), so the legs
    // ride on an opening entry here; spot wires are still never reduce-only.
    let mut o = order("HFUN/USDC");
    o.stop_loss = Some(0.0008);
    o.take_profit = Some(0.0012);
    o.time_in_force = Some(TimeInForce::PostOnly);
    e.handle(
        3000.0,
        Event::Command(Command::PlaceOrders {
            command: 1,
            orders: vec![o],
        }),
    );
    let r = take_http(&mut e);
    let p: serde_json::Value = serde_json::from_str(r.body.as_ref().unwrap()).unwrap();
    let wires = p["action"]["orders"].as_array().unwrap();
    assert_eq!(p["action"]["grouping"], "normalTpsl");
    assert_eq!(wires.len(), 3);
    assert!(wires.iter().all(|w| w["r"] == false));
    assert_eq!(wires[0]["c"], "0x00000000000000000000000000000001");
    assert_ne!(wires[1]["c"], wires[2]["c"]);
    assert_eq!(wires[0]["t"]["limit"]["tif"], "Alo");
    // A reduce-only spot sell (no legs) is sent, never as reduce-only.
    let (mut e, _) = ready(true);
    e.drain_plain().for_each(drop);
    let mut o = order("HFUN/USDC");
    o.side = OrderSide::Sell;
    o.reduce_only = Some(true);
    e.handle(
        3000.0,
        Event::Command(Command::PlaceOrders {
            command: 2,
            orders: vec![o],
        }),
    );
    let r = take_http(&mut e);
    let p: serde_json::Value = serde_json::from_str(r.body.as_ref().unwrap()).unwrap();
    assert_eq!(p["action"]["grouping"], "na");
    assert_eq!(p["action"]["orders"][0]["r"], false);
}
#[test]
fn a_reduce_only_or_close_spot_buy_is_refused_unsent() {
    for close in [false, true] {
        let (mut e, _) = ready(true);
        e.drain_plain().for_each(drop);
        let mut o = order("HFUN/USDC");
        o.reduce_only = Some(!close);
        o.close = Some(close);
        e.handle(
            3000.0,
            Event::Command(Command::PlaceOrders {
                command: 3,
                orders: vec![o],
            }),
        );
        let actions = e.drain_plain().collect::<Vec<_>>();
        assert!(!actions.iter().any(|a| matches!(a, Action::Http(_))));
        assert!(actions.iter().any(|a| matches!(a, Action::Notice(Notice::CommandFailed { command: 3, error })
            if error.outcome == Some(safe_cex_engine::Outcome::NotSent) && error.message.contains("on a Spot buy"))));
    }
}
// AGT-117: a spot market entry's legs were dropped and the entry placed. They now group with it
// like a limit entry's, and the venue refuses the whole group: probed live 2026-11-21 on HYPE/USDC
// (resting limit and marketable entries alike), one error row and nothing filled or resting.
#[test]
fn spot_market_bracket_is_sent_whole_and_the_venue_refusal_is_not_partial() {
    let (mut e, _) = ready(true);
    e.drain_plain().for_each(drop);
    let mut o = order("HFUN/USDC");
    o.kind = OrderType::Market;
    o.price = None;
    o.stop_loss = Some(0.0008);
    o.take_profit = Some(0.0012);
    e.handle(
        3000.0,
        Event::Command(Command::PlaceOrders {
            command: 2,
            orders: vec![o],
        }),
    );
    let r = take_http(&mut e);
    let p: serde_json::Value = serde_json::from_str(r.body.as_ref().unwrap()).unwrap();
    let wires = p["action"]["orders"].as_array().unwrap();
    assert_eq!(p["action"]["grouping"], "normalTpsl");
    assert_eq!(wires.len(), 3);
    assert!(wires.iter().all(|w| w["r"] == false));
    assert!(wires[1..].iter().all(|w| w["p"] == wires[0]["p"]));
    support::reply(
        &mut e,
        &r,
        200,
        r#"{"status":"ok","response":{"type":"order","data":{"statuses":[{"error":"Placing trigger orders is not enabled on spot trading yet."}]}}}"#,
    );
    let actions = prepared_now(&mut e);
    let actions = support::advance_packet_timers(&mut e, actions, 20_000.);
    let failures: Vec<_> = actions
        .iter()
        .filter_map(|a| match a {
            Action::Notice(Notice::CommandFailed { command: 2, error }) => Some(error),
            _ => None,
        })
        .collect();
    assert_eq!(failures.len(), 1, "{actions:?}");
    assert_eq!(
        failures[0].outcome,
        Some(safe_cex_engine::Outcome::Rejected)
    );
    assert!(failures[0].partial.is_none(), "{:?}", failures[0]);
    assert!(
        failures[0]
            .message
            .contains("Placing trigger orders is not enabled on spot trading yet."),
        "{:?}",
        failures[0]
    );
}
#[test]
fn spot_zero_bracket_prices_disable_only_the_requested_child() {
    for (stop, take, children) in [
        (0.0, 0.0, Vec::<&str>::new()),
        (0.0, 0.3, vec!["tp"]),
        (0.18, 0.0, vec!["sl"]),
    ] {
        let (mut e, _) = ready(true);
        e.drain_plain().for_each(drop);
        let mut o = order("PURR/USDC");
        o.stop_loss = Some(stop);
        o.take_profit = Some(take);
        e.handle(
            3000.0,
            Event::Command(Command::PlaceOrders {
                command: 1,
                orders: vec![o],
            }),
        );
        let r = take_http(&mut e);
        let p: serde_json::Value = serde_json::from_str(r.body.as_ref().unwrap()).unwrap();
        let wires = p["action"]["orders"].as_array().unwrap();
        assert_eq!(wires.len(), 1 + children.len());
        assert_eq!(
            p["action"]["grouping"],
            if children.is_empty() {
                "na"
            } else {
                "normalTpsl"
            }
        );
        for (wire, kind) in wires.iter().skip(1).zip(children) {
            assert_eq!(wire["t"]["trigger"]["tpsl"], kind);
            assert!(
                wire["t"]["trigger"]["triggerPx"]
                    .as_str()
                    .unwrap()
                    .parse::<f64>()
                    .unwrap()
                    > 0.0
            );
        }
    }
}
#[test]
fn spot_invalid_bracket_prices_still_reject_the_batch_before_writes() {
    for trigger in [-0.1, f64::NAN, f64::INFINITY] {
        let (mut e, _) = ready(true);
        e.drain_plain().for_each(drop);
        let mut bad = order("PURR/USDC");
        bad.stop_loss = Some(trigger);
        e.handle(
            3000.0,
            Event::Command(Command::PlaceOrders {
                command: 1,
                orders: vec![order("PURR/USDC"), bad],
            }),
        );
        let actions = e.drain_plain().collect::<Vec<_>>();
        assert!(!actions.iter().any(|a| matches!(a, Action::Http(_))));
        assert!(
            actions
                .iter()
                .any(|a| matches!(a, Action::Notice(Notice::CommandFailed { .. })))
        );
    }
}
#[test]
fn spot_market_order_uses_last_mid_with_five_percent_ioc_envelope() {
    let (mut e, _) = ready(true);
    e.drain_plain().for_each(drop);
    let mut o = order("PURR/USDC");
    o.kind = OrderType::Market;
    o.amount = 10.0;
    o.price = None;
    e.handle(
        3000.0,
        Event::Command(Command::PlaceOrders {
            command: 1,
            orders: vec![o],
        }),
    );
    let r = take_http(&mut e);
    let p: serde_json::Value = serde_json::from_str(r.body.as_ref().unwrap()).unwrap();
    assert_eq!(p["action"]["orders"][0]["p"], "0.21973");
    assert_eq!(p["action"]["orders"][0]["t"]["limit"]["tif"], "Ioc");
    // TEAL-1057: a book with nothing inside the cap refuses it; it never rests.
    support::reply(
        &mut e,
        &r,
        200,
        r#"{"status":"ok","response":{"type":"order","data":{"statuses":[{"error":"Order could not immediately match against any resting orders. asset=10000"}]}}}"#,
    );
    let failed = e.drain_plain().find_map(|a| match a {
        Action::Notice(Notice::CommandFailed { error, .. }) => Some(error.message.clone()),
        _ => None,
    });
    assert!(
        failed
            .unwrap()
            .starts_with("Your market order was not filled")
    );
    assert!(e.store().orders().is_empty());
}
#[test]
fn spot_history_matches_inherited_empty_capabilities_without_private_reads() {
    let (mut e, _) = ready(true);
    e.drain_plain().for_each(drop);
    for query in [
        Query::Fills {
            symbol: None,
            order_id: None,
            from_ms: None,
            to_ms: None,
            limit: None,
        },
        Query::OrderHistory {
            symbol: None,
            from_ms: None,
            to_ms: None,
            limit: None,
        },
        Query::Income {
            symbol: None,
            kind: None,
            from_ms: None,
            to_ms: None,
            limit: None,
        },
    ] {
        e.handle(3000.0, Event::Command(Command::Query { command: 1, query }));
        let a = e.drain_plain().collect::<Vec<_>>();
        assert!(!a.iter().any(|a| matches!(a, Action::Http(_))));
        assert!(
            a.iter()
                .any(|a| matches!(a,Action::Notice(Notice::CommandDone{result:s,..})if s=="[]"))
        );
    }
}
#[test]
fn spot_fixed_settings_do_not_issue_perpetual_leverage_actions() {
    let (mut e, _) = ready(true);
    e.drain_plain().for_each(drop);
    for command in [
        Command::SetLeverage {
            command: 1,
            symbol: "PURR/USDC".into(),
            leverage: 2.0,
            side: None,
        },
        Command::SetMarginType {
            command: 1,
            symbol: "PURR/USDC".into(),
            isolated: true,
        },
    ] {
        e.handle(3000.0, Event::Command(command));
        let a = e.drain_plain().collect::<Vec<_>>();
        assert!(!a.iter().any(|a| matches!(a, Action::Http(_))));
        assert!(
            a.iter()
                .any(|a| matches!(a, Action::Notice(Notice::CommandFailed { .. })))
        );
    }
    assert_eq!(e.store().setting("PURR/USDC").unwrap().leverage, 1.0);
}
#[test]
fn spot_candles_use_native_at_coin_and_documented_rest_shape() {
    let (mut e, _) = ready(false);
    e.drain_plain().for_each(drop);
    e.handle(
        10_000.0,
        Event::Command(Command::FetchCandles {
            command: 1,
            symbol: "HFUN/USDC".into(),
            interval: safe_cex_engine::model::Interval::M1,
            limit: Some(5),
            from_ms: None,
            to_ms: Some(10_000.0),
        }),
    );
    let r = take_prepared_http(&mut e, 10_000.);
    let p: serde_json::Value = serde_json::from_str(r.body.as_ref().unwrap()).unwrap();
    assert_eq!(p["req"]["coin"], "@1");
    assert_eq!(p["type"], "candleSnapshot");
    support::reply(
        &mut e,
        &r,
        200,
        r#"[{"t":1000,"o":"1","h":"2","l":"0.5","c":"1.5","v":"10"}]"#,
    );
    assert!(
        e.drain_plain().any(
            |a| matches!(a,Action::Notice(Notice::CommandDone{result:s,..})if s.contains("1.5"))
        )
    );
}
fn acknowledge(e: &mut Engine<Hyperliquid>, r: &HttpRequest, now: f64, body: &str) {
    e.handle(
        now,
        Event::HttpResponse {
            request: r.id,
            response: safe_cex_engine::Response {
                status: 200,
                headers: "",
                body,
            },
        },
    );
}
fn placed() -> (Engine<Hyperliquid>, SocketId) {
    let (mut e, s) = ready(true);
    e.drain_plain().for_each(drop);
    e.handle(
        3000.0,
        Event::Command(Command::PlaceOrders {
            command: 1,
            orders: vec![order("HFUN/USDC")],
        }),
    );
    let r = take_http(&mut e);
    acknowledge(
        &mut e,
        &r,
        3001.0,
        r#"{"status":"ok","response":{"type":"order","data":{"statuses":[{"resting":{"oid":101}}]}}}"#,
    );
    e.drain_plain().for_each(drop);
    (e, s)
}
/// An account saved with its signing key alone: an edit asks who it is before the start's own question is
/// answered. Whichever answer comes first starts the account, and it starts once (TEAL-1553).
#[test]
fn an_account_starts_once_whichever_answer_says_who_it_is() {
    const USER: &str = r#"{"role":"user"}"#;
    for edit_first in [true, false] {
        let mut e = support::private_engine(
            Options {
                key: Some(TEST_WALLET.into()),
                ..Options::default()
            },
            TEST_SECRET.into(),
            true,
        );
        e.start(1000.0);
        let meta = take_http(&mut e);
        support::reply(&mut e, &meta, 200, META);
        let asked = take_http(&mut e);
        assert_eq!(support::kind(&asked), "userRole");
        e.handle(
            1001.0,
            Event::Command(Command::PlaceOrders {
                command: 1,
                orders: vec![order("HFUN/USDC")],
            }),
        );
        let place = take_http(&mut e);
        assert!(place.url.ends_with("/exchange"), "{}", place.url);
        acknowledge(
            &mut e,
            &place,
            1002.0,
            r#"{"status":"ok","response":{"type":"order","data":{"statuses":[{"resting":{"oid":101}}]}}}"#,
        );
        e.drain_plain().for_each(drop);
        e.handle(
            1003.0,
            Event::Command(Command::AmendOrder {
                command: 2,
                id: "101".into(),
                price: Some(0.002),
                amount: None,
            }),
        );
        let edit = take_http(&mut e);
        assert_eq!(support::kind(&edit), "userRole");
        let (first, second) = if edit_first {
            (edit, asked)
        } else {
            (asked, edit)
        };
        let reads = |e: &mut Engine<Hyperliquid>| {
            let kinds: Vec<_> = (support::prepared_now(e).iter())
                .filter_map(|a| match a {
                    Action::Http(r) if r.url.ends_with("/info") => Some(support::kind(r)),
                    _ => None,
                })
                .collect();
            let count = |kind: &str| kinds.iter().filter(|k| *k == kind).count();
            (count("spotClearinghouseState"), count("frontendOpenOrders"))
        };
        support::reply(&mut e, &first, 200, USER);
        assert_eq!(reads(&mut e), (1, 1), "edit first: {edit_first}");
        support::reply(&mut e, &second, 200, USER);
        assert_eq!(reads(&mut e), (0, 0), "edit first: {edit_first}");
    }
}
fn cancel_named(e: &mut Engine<Hyperliquid>, id: &str, symbol: &str, own_orders: bool) {
    e.handle(
        5000.0,
        Event::Command(Command::CancelOrdersWithSymbols {
            command: 2,
            orders: vec![safe_cex_engine::model::CancelOrderRef {
                id: id.into(),
                symbol: symbol.into(),
            }],
            own_orders,
        }),
    );
}
/// An algo's own order the store has lost is still cancelled by its id and symbol.
#[test]
fn an_order_the_store_has_lost_is_cancelled_by_its_id_and_symbol() {
    let (mut e, _) = placed();
    let symbol = e.store().order("101").unwrap().symbol.clone();
    e.store_mut().remove_orders(&["101"]);
    cancel_named(&mut e, "101", &symbol, true);
    let r = take_http(&mut e);
    let p: serde_json::Value = serde_json::from_str(r.body.as_ref().unwrap()).unwrap();
    assert_eq!(p["action"]["cancels"][0]["a"], 10001);
    assert_eq!(p["action"]["cancels"][0]["o"], 101);
}
/// Only an algo naming its own order proves the symbol (TEAL-25). Any other caller
/// could name the wrong one, and "never placed" there reads as cancelled while the
/// order rests on its real asset, so a rowless id is refused before sending.
#[test]
fn a_rowless_id_another_caller_names_is_refused_unsent() {
    let (mut e, _) = placed();
    let symbol = e.store().order("101").unwrap().symbol.clone();
    e.store_mut().remove_orders(&["101"]);
    cancel_named(&mut e, "101", &symbol, false);
    let output: Vec<_> = e.drain_plain().collect();
    assert!(
        !output.iter().any(|a| matches!(a, Action::Http(_))),
        "{output:?}"
    );
    let error = output
        .iter()
        .find_map(|a| match a {
            Action::Notice(Notice::CommandFailed { command: 2, error }) => Some(error),
            _ => None,
        })
        .expect("a refusal");
    assert!(
        error
            .message
            .contains("Order 101 isn’t among your open orders"),
        "{}",
        error.message
    );
    assert_eq!(error.outcome, Some(safe_cex_engine::Outcome::NotSent));
}
/// A listed row's own asset routes its cancel, whoever names it.
#[test]
fn a_named_cancel_of_a_listed_row_goes_by_that_row() {
    for own_orders in [true, false] {
        let (mut e, _) = placed();
        cancel_named(&mut e, "101", "BTC", own_orders);
        let r = take_http(&mut e);
        let p: serde_json::Value = serde_json::from_str(r.body.as_ref().unwrap()).unwrap();
        assert_eq!(p["action"]["cancels"][0]["asset"], 10001, "{own_orders}");
        let cloid = e.store().order("101").unwrap().client_order_id.clone();
        assert!(cloid.is_some());
        assert_eq!(
            p["action"]["cancels"][0]["cloid"].as_str(),
            cloid.as_deref()
        );
    }
}

#[test]
fn cancel_uses_the_same_shifted_native_asset_id_and_removes_acknowledged_order() {
    let (mut e, _) = placed();
    assert!(e.store().order("101").is_some());
    e.handle(
        5000.0,
        Event::Command(Command::CancelOrders {
            command: 2,
            ids: vec!["101".into()],
        }),
    );
    let r = take_http(&mut e);
    let p: serde_json::Value = serde_json::from_str(r.body.as_ref().unwrap()).unwrap();
    assert_eq!(p["action"]["type"], "cancelByCloid");
    assert_eq!(p["action"]["cancels"][0]["asset"], 10001);
    let cloid = e.store().order("101").unwrap().client_order_id.clone();
    assert!(cloid.is_some());
    assert_eq!(
        p["action"]["cancels"][0]["cloid"].as_str(),
        cloid.as_deref()
    );
    acknowledge(
        &mut e,
        &r,
        5001.0,
        r#"{"status":"ok","response":{"type":"cancel","data":{"statuses":["success"]}}}"#,
    );
    assert!(e.store().order("101").is_none());
}
#[test]
fn amend_waits_for_cancel_then_places_with_new_client_id() {
    let (mut e, _) = placed();
    e.handle(
        5000.0,
        Event::Command(Command::AmendOrder {
            command: 2,
            id: "101".into(),
            price: Some(0.002),
            amount: Some(6000.0),
        }),
    );
    size_only(&mut e);
    let r = take_http(&mut e);
    acknowledge(
        &mut e,
        &r,
        5001.0,
        r#"{"status":"ok","response":{"type":"cancel","data":{"statuses":["success"]}}}"#,
    );
    let actions = support::prepared_now(&mut e);
    let actions = support::advance_packet_timers(&mut e, actions, 5500.0);
    let r = actions
        .into_iter()
        .find_map(|a| match a {
            Action::Http(r) if r.url.ends_with("/exchange") => Some(r),
            _ => None,
        })
        .unwrap();
    let p: serde_json::Value = serde_json::from_str(r.body.as_ref().unwrap()).unwrap();
    let w = &p["action"]["orders"][0];
    assert_eq!(w["a"], 10001);
    assert_eq!(w["s"], "6000");
    assert_eq!(w["p"], "0.002");
    assert_ne!(w["c"], "0x00000000000000000000000000000001");
}
/// A spot fill seen while the cancel is in flight shrinks the replacement (TEAL-1185).
#[test]
fn a_partial_fill_during_an_amend_cancel_places_only_what_is_left() {
    support::answer_final_by_hand();
    let (mut e, s) = placed();
    let size = e.store().order("101").unwrap().amount;
    e.handle(
        5000.0,
        Event::Command(Command::AmendOrder {
            command: 2,
            id: "101".into(),
            price: Some(0.002),
            amount: None,
        }),
    );
    size_only(&mut e);
    let r = take_http(&mut e);
    let fill = r#"{"channel":"userFills","data":{"isSnapshot":false,"fills":[{"coin":"@1","side":"B","px":"0.000937","sz":"1","time":5001,"tid":9,"oid":101}]}}"#;
    support::message(&mut e, s, 5001.0, fill);
    acknowledge(
        &mut e,
        &r,
        5002.0,
        r#"{"status":"ok","response":{"type":"cancel","data":{"statuses":["success"]}}}"#,
    );
    let read = take_http(&mut e);
    support::answer_final(&mut e, &read, "canceled", size, size - 1.);
    let actions = support::prepared_now(&mut e);
    let actions = support::advance_packet_timers(&mut e, actions, 5500.0);
    let r = actions
        .into_iter()
        .find_map(|a| match a {
            Action::Http(r) if r.url.ends_with("/exchange") => Some(r),
            _ => None,
        })
        .expect("what is left is placed");
    let p: serde_json::Value = serde_json::from_str(r.body.as_ref().unwrap()).unwrap();
    assert_eq!(p["action"]["orders"][0]["s"], (size - 1.).to_string());
}
#[test]
fn fill_during_amend_cancel_stops_the_replacement_and_deduplicates_executions() {
    support::answer_final_by_hand();
    let (mut e, s) = placed();
    e.handle(
        5000.0,
        Event::Command(Command::AmendOrder {
            command: 2,
            id: "101".into(),
            price: Some(0.002),
            amount: None,
        }),
    );
    size_only(&mut e);
    let r = take_http(&mut e);
    let fill = r#"{"channel":"userFills","data":{"isSnapshot":false,"fills":[{"coin":"@1","side":"B","px":"0.000937","sz":"1","time":5001,"tid":9,"oid":101}]}}"#;
    support::message(&mut e, s, 5001.0, fill);
    support::message(&mut e, s, 5001.0, fill);
    let frame = e.take_frame(5001.0).unwrap();
    let mut offset = 16;
    let mut fills = 0;
    while offset + 8 <= frame.len() {
        let kind = u16::from_le_bytes(frame[offset..offset + 2].try_into().unwrap());
        let size = u32::from_le_bytes(frame[offset + 4..offset + 8].try_into().unwrap()) as usize;
        if kind == 11 {
            fills = u32::from_le_bytes(frame[offset + 8..offset + 12].try_into().unwrap());
        }
        offset += 8 + size;
    }
    assert_eq!(fills, 1);
    acknowledge(
        &mut e,
        &r,
        5002.0,
        r#"{"status":"ok","response":{"type":"cancel","data":{"statuses":["success"]}}}"#,
    );
    let read = take_http(&mut e);
    support::answer_final(&mut e, &read, "filled", 10000., 0.);
    let a = e.drain_plain().collect::<Vec<_>>();
    assert!(
        !a.iter()
            .any(|a| matches!(a,Action::Http(r)if r.url.ends_with("/exchange")))
    );
    assert!(
        a.iter()
            .any(|a| matches!(a, Action::Notice(Notice::CommandFailed { command: 2, .. })))
    );
    assert!(e.store().positions().iter().all(|p| p.contracts == 0.0));
}
#[test]
fn spot_metadata_failures_keep_retrying_without_committing_partial_markets() {
    let mut e = safe_cex_engine::test_support::seeded_engine(Hyperliquid::new_spot(Options {
        public_data_only: true,
        ..Options::default()
    }));
    e.start(1000.0);
    for attempt in 0..3 {
        let r = take_http(&mut e);
        e.handle(
            1000.0,
            Event::HttpResponse {
                request: r.id,
                response: safe_cex_engine::Response {
                    status: 503,
                    headers: "",
                    body: "unavailable",
                },
            },
        );
        assert!(e.store().markets().is_empty());
        let timer = e.drain_plain().find_map(|a| {
            if let Action::SetTimer { timer, .. } = a {
                Some(timer)
            } else {
                None
            }
        });
        e.handle(
            3000.0 + f64::from(attempt) * 30000.0,
            Event::TimerFired {
                timer: timer.unwrap(),
            },
        );
    }
}

#[test]
fn fills_before_resting_ack_preserve_native_executed_quantity() {
    for (sizes, remaining) in [(vec![6208.0], 0.0), (vec![1000.0, 2000.0], 3208.0)] {
        let (mut e, s) = ready(true);
        e.drain_plain().for_each(drop);
        e.handle(
            3000.0,
            Event::Command(Command::PlaceOrders {
                command: 1,
                orders: vec![order("HFUN/USDC")],
            }),
        );
        let r = take_http(&mut e);
        for (index, size) in sizes.iter().enumerate() {
            let fill = format!(
                r#"{{"channel":"userFills","data":{{"isSnapshot":false,"fills":[{{"coin":"@1","side":"B","px":"0.000937","sz":"{size}","time":3001,"tid":{},"oid":101}}]}}}}"#,
                index + 100
            );
            support::message(&mut e, s, 3001.0, &fill);
            support::message(&mut e, s, 3001.0, &fill);
        }
        acknowledge(
            &mut e,
            &r,
            3002.0,
            r#"{"status":"ok","response":{"type":"order","data":{"statuses":[{"resting":{"oid":101}}]}}}"#,
        );
        if remaining == 0.0 {
            assert!(e.store().order("101").is_none());
        } else {
            let o = e.store().order("101").unwrap();
            assert_eq!(o.remaining, remaining);
            assert_eq!(o.filled, 3000.0);
        }
    }
}
#[test]
fn spot_book_protocol_uses_native_endpoint_and_only_documented_precision_values() {
    let mut e = safe_cex_engine::test_support::seeded_engine(Hyperliquid::new_spot(Options {
        public_data_only: true,
        ..Options::default()
    }));
    e.start(1000.0);
    let r = take_http(&mut e);
    support::reply(&mut e, &r, 200, META);
    let socket = e
        .drain_plain()
        .find_map(|a| {
            if let Action::WsConnect { socket, url, .. } = a {
                assert_eq!(url, "wss://api.hyperliquid.xyz/ws");
                Some(socket)
            } else {
                None
            }
        })
        .unwrap();
    e.handle(1000.0, Event::WsOpened { socket });
    e.drain_plain().for_each(drop);
    e.handle(
        2000.0,
        Event::Command(Command::SubscribeOrderBook {
            symbol: "PURR/USDC".into(),
        }),
    );
    let messages = e
        .drain_plain()
        .filter_map(|a| {
            if let Action::WsSend { text, .. } = a {
                Some(serde_json::from_str::<serde_json::Value>(&text).unwrap())
            } else {
                None
            }
        })
        .filter(|m| m["subscription"]["type"] == "l2Book")
        .collect::<Vec<_>>();
    assert_eq!(messages.len(), 5);
    assert_eq!(
        messages
            .iter()
            .map(|m| m["subscription"]["nSigFigs"].clone())
            .collect::<Vec<_>>(),
        vec![
            serde_json::Value::Null,
            2.into(),
            3.into(),
            4.into(),
            5.into()
        ]
    );
}

#[test]
fn positional_context_fallback_requires_a_complete_homogeneous_documented_array() {
    for mixed in [true, false] {
        let mut payload: serde_json::Value = serde_json::from_str(META).unwrap();
        if mixed {
            payload[1][1].as_object_mut().unwrap().remove("coin");
        } else {
            for ctx in payload[1].as_array_mut().unwrap() {
                ctx.as_object_mut().unwrap().remove("coin");
            }
            payload[1]
                .as_array_mut()
                .unwrap()
                .push(serde_json::json!({"midPx":"999"}));
        }
        let mut e = safe_cex_engine::test_support::seeded_engine(Hyperliquid::new_spot(Options {
            public_data_only: true,
            ..Options::default()
        }));
        e.start(1000.0);
        let r = take_http(&mut e);
        support::reply(&mut e, &r, 200, &payload.to_string());
        if mixed {
            assert_eq!(e.store().markets().len(), 1);
            assert_eq!(e.store().markets()[0].symbol, "HFUN/USDC");
            assert_eq!(e.store().tickers()[0].last, 0.00093722);
        } else {
            assert!(e.store().markets().is_empty());
        }
    }
}
const MULTI_QUOTE_META: &str = r#"[{"tokens":[{"name":"USDC","index":0,"szDecimals":8},{"name":"HYPE","index":150,"szDecimals":2},{"name":"USDT0","index":268,"szDecimals":2},{"name":"USDH","index":360,"szDecimals":2},{"name":"USDE","index":235,"szDecimals":2}],"universe":[{"name":"@207","tokens":[150,268],"index":207},{"name":"@232","tokens":[150,360],"index":232},{"name":"@255","tokens":[150,235],"index":255},{"name":"@107","tokens":[150,0],"index":107},{"name":"@200","tokens":[268,0],"index":200}]},[{"coin":"@255","midPx":"13","markPx":"13"},{"coin":"@107","midPx":"40","markPx":"40"},{"coin":"@207","midPx":"11","markPx":"11"},{"coin":"@232","midPx":"12","markPx":"12"},{"coin":"@200","midPx":"0.98","markPx":"0.98"}]]"#;
fn custom_spot(meta: &str) -> (Engine<Hyperliquid>, SocketId) {
    let mut e = support::private_engine(
        Options {
            key: Some("0x14791697260e4c9a71f18484c9f997b308e59325".into()),
            application_id: Some("0x14791697260e4c9a71f18484c9f997b308e59325".into()),
            ..Options::default()
        },
        "0x0123456789012345678901234567890123456789012345678901234567890123".into(),
        true,
    );
    e.start(1000.0);
    let r = take_http(&mut e);
    support::reply(&mut e, &r, 200, meta);
    let socket = e
        .drain_plain()
        .find_map(|a| {
            if let Action::WsConnect { socket, .. } = a {
                Some(socket)
            } else {
                None
            }
        })
        .unwrap();
    e.handle(1000.0, Event::WsOpened { socket });
    e.drain_plain().for_each(drop);
    (e, socket)
}
#[test]
fn duplicate_base_tokens_keep_each_quote_symbol_and_native_action_identity() {
    for (quote, coin, index) in [
        ("USDC", "@107", 107),
        ("USDT0", "@207", 207),
        ("USDH", "@232", 232),
        ("USDE", "@255", 255),
    ] {
        let (mut e, _) = custom_spot(MULTI_QUOTE_META);
        let symbol = format!("HYPE/{quote}");
        assert_eq!(e.store().markets().len(), 5);
        assert_eq!(e.store().market(&symbol).unwrap().id, coin);
        assert_eq!(e.store().market(&symbol).unwrap().quote, quote);
        e.handle(
            2000.0,
            Event::Command(Command::SubscribeOrderBook {
                symbol: symbol.clone(),
            }),
        );
        let messages = e
            .drain_plain()
            .filter_map(|a| {
                if let Action::WsSend { text, .. } = a {
                    Some(serde_json::from_str::<serde_json::Value>(&text).unwrap())
                } else {
                    None
                }
            })
            .filter(|m| m["subscription"]["type"] == "l2Book")
            .collect::<Vec<_>>();
        assert_eq!(messages.len(), 5);
        assert!(messages.iter().all(|m| m["subscription"]["coin"] == coin));
        e.handle(
            2000.0,
            Event::Command(Command::SubscribeCandles {
                symbol: symbol.clone(),
                interval: safe_cex_engine::model::Interval::M1,
            }),
        );
        assert!(e.drain_plain().any(|a|matches!(a,Action::WsSend{text,..}if serde_json::from_str::<serde_json::Value>(&text).unwrap()["subscription"]["coin"]==coin)));
        e.handle(
            2000.0,
            Event::Command(Command::FetchCandles {
                command: 1,
                symbol: symbol.clone(),
                interval: safe_cex_engine::model::Interval::M1,
                limit: Some(1),
                from_ms: None,
                to_ms: None,
            }),
        );
        let r = take_prepared_http(&mut e, 2000.);
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(r.body.as_ref().unwrap()).unwrap()["req"]["coin"],
            coin
        );
        let mut o = order(&symbol);
        o.price = Some(10.0);
        o.amount = 1.0;
        e.handle(
            3000.0,
            Event::Command(Command::PlaceOrders {
                command: 2,
                orders: vec![o],
            }),
        );
        let r = take_http(&mut e);
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(r.body.as_ref().unwrap()).unwrap()["action"]
                ["orders"][0]["a"],
            10_000 + index
        );
    }
}
#[test]
fn spot_mids_update_only_the_matching_native_quote_pair() {
    let (mut e, s) = custom_spot(MULTI_QUOTE_META);
    support::message(
        &mut e,
        s,
        2000.0,
        r#"{"channel":"allMids","data":{"mids":{"@107":"50","@207":"51","@232":"52","@255":"53"}}}"#,
    );
    for (quote, expected) in [
        ("USDC", 50.0),
        ("USDT0", 51.0),
        ("USDH", 52.0),
        ("USDE", 53.0),
    ] {
        assert_eq!(
            e.store().ticker(&format!("HYPE/{quote}")).unwrap().last,
            expected
        );
    }
    support::message(
        &mut e,
        s,
        2001.0,
        r#"{"channel":"allMids","data":{"mids":{"@107":"60"}}}"#,
    );
    assert_eq!(e.store().ticker("HYPE/USDC").unwrap().last, 60.0);
    assert_eq!(e.store().ticker("HYPE/USDT0").unwrap().last, 51.0);
}
#[test]
fn spot_token_valuation_prefers_usdc_and_converts_other_quotes_when_available() {
    let (mut e, s) = custom_spot(MULTI_QUOTE_META);
    let balances = r#"{"channel":"spotState","data":{"spotState":{"balances":[{"coin":"UHYPE","token":150,"total":"2","hold":"0.5"},{"coin":"USDT0","token":268,"total":"10","hold":"0"}]}}}"#;
    support::message(&mut e, s, 2000.0, balances);
    assert!((e.store().balance().total - 89.8).abs() < 1e-9);
    assert_eq!(e.store().coin_balances().unwrap()[0].notional, 80.0);
    let mut metadata: serde_json::Value = serde_json::from_str(MULTI_QUOTE_META).unwrap();
    metadata[0]["universe"]
        .as_array_mut()
        .unwrap()
        .retain(|m| m["name"] == "@207" || m["name"] == "@200");
    let (mut e, s) = custom_spot(&metadata.to_string());
    support::message(&mut e, s, 2000.0, balances);
    assert!((e.store().coin_balances().unwrap()[0].notional - 21.56).abs() < 1e-9);
    assert_eq!(e.store().currency_balances().unwrap()[0].balance.total, 2.0);
    metadata[0]["universe"].as_array_mut().unwrap()[0]["tokens"][1] = 235.into();
    let (mut e, s) = custom_spot(&metadata.to_string());
    support::message(&mut e, s, 2000.0, balances);
    assert_eq!(e.store().coin_balances().unwrap()[0].notional, 0.0);
    assert_eq!(e.store().coin_balances().unwrap()[0].amount, 2.0);
}

#[test]
fn cyclic_quote_paths_do_not_multiply_prices_or_block_independent_stable_exits() {
    let metadata = r#"[{"tokens":[{"name":"A","index":1,"szDecimals":2},{"name":"B","index":2,"szDecimals":2},{"name":"USDH","index":3,"szDecimals":2}],"universe":[{"name":"@1","tokens":[1,2],"index":1},{"name":"@2","tokens":[1,3],"index":2},{"name":"@3","tokens":[2,1],"index":3}]},[{"coin":"@1","midPx":"2"},{"coin":"@2","midPx":"3"},{"coin":"@3","midPx":"4"}]]"#;
    let balances = r#"{"channel":"spotState","data":{"spotState":{"balances":[{"coin":"A","token":1,"total":"1","hold":"0"},{"coin":"B","token":2,"total":"1","hold":"0"}]}}}"#;
    let (mut e, s) = custom_spot(metadata);
    support::message(&mut e, s, 2000.0, balances);
    let coins = e.store().coin_balances().unwrap();
    assert_eq!(coins[0].notional, 3.0);
    assert_eq!(coins[1].notional, 12.0);
    let alias_balances = balances.replace("\"coin\":\"A\"", "\"coin\":\"NATIVE_A_ALIAS\"");
    support::message(&mut e, s, 2001.0, &alias_balances);
    assert_eq!(e.store().coin_balances().unwrap()[0].notional, 3.0);
    assert_eq!(
        e.store().currency_balances().unwrap()[0].currency,
        "NATIVE_A_ALIAS"
    );
    let mut cyclic: serde_json::Value = serde_json::from_str(metadata).unwrap();
    cyclic[0]["universe"]
        .as_array_mut()
        .unwrap()
        .retain(|m| m["name"] != "@2");
    let (mut e, s) = custom_spot(&cyclic.to_string());
    support::message(&mut e, s, 2000.0, balances);
    assert_eq!(e.store().balance().total, 0.0);
    assert!(
        e.store()
            .coin_balances()
            .unwrap()
            .iter()
            .all(|coin| coin.amount == 1.0 && coin.notional == 0.0)
    );
    assert!(
        e.store()
            .currency_balances()
            .unwrap()
            .iter()
            .all(|currency| currency.balance.total == 1.0)
    );
}

const TEST_SECRET: &str = "0x0123456789012345678901234567890123456789012345678901234567890123";
const TEST_WALLET: &str = "0x14791697260e4c9a71f18484c9f997b308e59325";
#[test]
fn invalid_spot_local_credentials_reject_before_io_and_loaded_state() {
    for (secret, key) in [
        ("not-a-private-key", TEST_WALLET),
        (TEST_SECRET, "0x0000000000000000000000000000000000000001"),
        (TEST_SECRET, "invalid-wallet"),
        (" ", TEST_WALLET),
    ] {
        if secret != TEST_SECRET {
            let policy = serde_json::from_str(r#"{"primary":{"source":"scalarOnly","signingAlgorithm":"secp256k1Digest","secretEncoding":"hex"}}"#).unwrap();
            let error = safe_cex_crypto::signer::LocalSigner::from_json_with_facts(
                serde_json::json!({"primary":{"secret":secret}}).to_string(),
                policy,
                false,
            )
            .err()
            .expect("trusted scalar decode refuses before any engine I/O");
            assert_eq!(error, safe_cex_engine::signing::SignError::InvalidRequest);
            assert_eq!(error.to_string(), "Invalid signing request");
            continue;
        }
        let mut e = support::private_engine(
            Options {
                key: Some(key.into()),
                application_id: Some(TEST_WALLET.into()),
                ..Options::default()
            },
            secret.into(),
            true,
        );
        e.start(1000.0);
        let actions = e.drain_plain().collect::<Vec<_>>();
        assert!(
            actions
                .iter()
                .any(|a| matches!(a, Action::Notice(Notice::Deactivate)))
        );
        assert!(actions.iter().any(|a|matches!(a,Action::Notice(safe_cex_engine::Notice::Event(safe_cex_engine::LogEvent { level: safe_cex_engine::Level::Error, message, .. }))if message.contains("wallet address pair"))));
        assert!(
            !actions
                .iter()
                .any(|a| matches!(a, Action::Http(_) | Action::WsConnect { .. }))
        );
        assert!(!e.store().loaded().balance);
        assert!(!e.store().loaded().markets);
    }
}
#[test]
fn spot_local_signer_identity_is_separate_from_main_wallet_and_vault() {
    let mut e = support::private_engine(
        Options {
            key: Some(TEST_WALLET.to_uppercase()),
            application_id: Some("0x0000000000000000000000000000000000000002".into()),
            vault: Some("0x0000000000000000000000000000000000000003".into()),
            ..Options::default()
        },
        TEST_SECRET.into(),
        true,
    );
    e.start(1000.0);
    let request = take_http(&mut e);
    support::reply(&mut e, &request, 200, META);
    let actions = e.drain_plain().collect::<Vec<_>>();
    assert!(
        !actions
            .iter()
            .any(|a| matches!(a, Action::Notice(Notice::Deactivate)))
    );
    let r = actions
        .iter()
        .find_map(|a| {
            if let Action::Http(r) = a {
                Some(r)
            } else {
                None
            }
        })
        .unwrap();
    let read: serde_json::Value = serde_json::from_str(r.body.as_ref().unwrap()).unwrap();
    assert_eq!(read["type"], "spotClearinghouseState");
    assert_eq!(read["user"], "0x0000000000000000000000000000000000000003");
}
#[test]
fn absent_spot_local_credentials_and_explicit_public_mode_stay_public() {
    for options in [
        Options::default(),
        Options {
            key: Some(TEST_WALLET.into()),
            credentials: None,
            application_id: Some(TEST_WALLET.into()),
            ..Options::default()
        },
        Options {
            public_data_only: true,
            key: Some("bad-wallet".into()),
            credentials: None,
            application_id: Some(TEST_WALLET.into()),
            ..Options::default()
        },
    ] {
        let mut e = safe_cex_engine::test_support::seeded_engine(Hyperliquid::new_spot(options));
        e.start(1000.0);
        let r = take_http(&mut e);
        support::reply(&mut e, &r, 200, META);
        let actions = e.drain_plain().collect::<Vec<_>>();
        assert!(
            !actions
                .iter()
                .any(|a| matches!(a, Action::Notice(Notice::Deactivate) | Action::Http(_)))
        );
        assert!(actions.iter().any(|a| matches!(
            a,
            Action::WsConnect {
                channel: Some(safe_cex_engine::SocketChannel::Public),
                ..
            }
        )));
        assert!(e.store().loaded().balance);
    }
}

#[test]
fn spot_fill_frames_keep_native_order_identity_and_each_distinct_execution() {
    let (mut e, s) = ready(true);
    e.take_frame(1000.0);
    let fills = r#"{"channel":"userFills","data":{"isSnapshot":false,"fills":[{"coin":"PURR/USDC","side":"B","px":"0.2","sz":"0.5","time":2000,"tid":12345,"oid":900},{"coin":"PURR/USDC","side":"B","px":"0.2","sz":"0.25","time":2001,"tid":12346,"oid":900}]}}"#;
    support::message(&mut e, s, 2001.0, fills);
    support::message(&mut e, s, 2001.0, fills);
    let frame = e.take_frame(2001.0).unwrap();
    let read =
        |offset: usize| u32::from_le_bytes(frame[offset..offset + 4].try_into().unwrap()) as usize;
    let mut offset = 16;
    let mut fills_payload = None;
    let mut strings_payload = None;
    while offset + 8 <= frame.len() {
        let kind = u16::from_le_bytes(frame[offset..offset + 2].try_into().unwrap());
        let size = read(offset + 4);
        match kind {
            11 => fills_payload = Some(offset + 8),
            1 => strings_payload = Some(offset + 8),
            _ => {}
        }
        offset += 8 + size;
    }
    let fills = fills_payload.unwrap();
    assert_eq!(read(fills), 2);
    let strings = strings_payload.unwrap();
    let text = strings + 4 + (read(strings) + 1) * 4;
    for i in 0..2 {
        let index = read(fills + 4 + i * 4);
        let start = read(strings + 4 + index * 4);
        let end = read(strings + 8 + index * 4);
        assert_eq!(&frame[text + start..text + end], b"900");
    }
    // Three u32 columns follow count; the numeric rows begin at the next 8-byte boundary.
    let numbers = (fills + 4 + 2 * 3 * 4).next_multiple_of(8);
    assert_eq!(
        u16::from_le_bytes(frame[fills - 6..fills - 4].try_into().unwrap()),
        2
    );
    for (i, expected) in ["12345", "12346"].iter().enumerate() {
        let index = read(numbers + 2 * 20 + i * 4);
        let start = read(strings + 4 + index * 4);
        let end = read(strings + 8 + index * 4);
        assert_eq!(&frame[text + start..text + end], expected.as_bytes());
    }
    let amount = |i: usize| {
        f64::from_le_bytes(
            frame[numbers + i * 16 + 8..numbers + i * 16 + 16]
                .try_into()
                .unwrap(),
        )
    };
    assert_eq!(amount(0), 0.5);
    assert_eq!(amount(1), 0.25);
}

#[test]
fn non_direct_spot_account_socket_keeps_private_topics_ping_and_reconnect_only() {
    for policy in [PublicFeedPolicy::Disabled, PublicFeedPolicy::Shared] {
        let (mut e, socket) = ready_with_policy(true, policy);
        let actions: Vec<_> = e.drain_plain().collect();
        let assert_topics = |actions: &[Action]| {
            let mut topics: Vec<String> = actions
                .iter()
                .filter_map(|a| match a {
                    Action::WsSend { text, .. } => serde_json::from_str::<serde_json::Value>(text)
                        .ok()
                        .and_then(|v| v["subscription"]["type"].as_str().map(str::to_owned)),
                    _ => None,
                })
                .collect();
            topics.sort();
            assert_eq!(
                topics,
                [
                    "notification",
                    "spotState",
                    "userFills",
                    "userNonFundingLedgerUpdates"
                ]
            );
        };
        assert_topics(&actions);
        let mut timers: Vec<_> = actions
            .iter()
            .filter_map(|a| match a {
                Action::SetTimer { timer, at_ms } => Some((*timer, *at_ms)),
                _ => None,
            })
            .collect();
        for command in [
            Command::SubscribeOrderBook {
                symbol: "PURR/USDC".into(),
            },
            Command::SubscribeCandles {
                symbol: "PURR/USDC".into(),
                interval: safe_cex_engine::model::Interval::M1,
            },
        ] {
            e.handle(2000., Event::Command(command));
        }
        let actions: Vec<_> = e.drain_plain().collect();
        assert!(
            !actions
                .iter()
                .any(|a| matches!(a, Action::WsSend { .. } | Action::WsConnect { .. }))
        );
        timers.extend(actions.iter().filter_map(|a| match a {
            Action::SetTimer { timer, at_ms } => Some((*timer, *at_ms)),
            _ => None,
        }));
        let ticker = e.store().ticker("PURR/USDC").unwrap().clone();
        support::message(
            &mut e,
            socket,
            2100.,
            r#"{"channel":"allMids","data":{"mids":{"PURR/USDC":"999"}}}"#,
        );
        assert_eq!(e.store().ticker("PURR/USDC").unwrap(), &ticker);
        let mut pinged = false;
        while let Some(index) = timers
            .iter()
            .enumerate()
            .filter(|(_, (_, at))| *at <= 16000.)
            .min_by(|a, b| a.1.1.total_cmp(&b.1.1))
            .map(|(index, _)| index)
        {
            let (timer, at) = timers.swap_remove(index);
            e.handle(at, Event::TimerFired { timer });
            for a in e.drain_plain() {
                match a {
                    Action::SetTimer { timer, at_ms } => timers.push((timer, at_ms)),
                    Action::ClearTimer { timer } => timers.retain(|(t, _)| *t != timer),
                    Action::WsSend { text, .. } => pinged |= text == r#"{"method":"ping"}"#,
                    _ => {}
                }
            }
        }
        assert!(pinged);
        e.handle(17000., Event::WsClosed { socket, code: 1006 });
        let (reconnect, at) = e
            .drain_plain()
            .find_map(|a| match a {
                Action::SetTimer { timer, at_ms } if (17750. ..=18000.).contains(&at_ms) => {
                    Some((timer, at_ms))
                }
                _ => None,
            })
            .unwrap();
        e.handle(at, Event::TimerFired { timer: reconnect });
        let next = e
            .drain_plain()
            .find_map(|a| match a {
                Action::WsConnect {
                    socket,
                    channel: Some(SocketChannel::Private),
                    ..
                } => Some(socket),
                Action::WsConnect { .. } => panic!("spot reconnect opened a public feed"),
                _ => None,
            })
            .unwrap();
        e.handle(at, Event::WsOpened { socket: next });
        assert_topics(&e.drain_plain().collect::<Vec<_>>());
    }
}

#[test]
fn shared_spot_prices_preserve_direct_private_valuation_cadence_and_raw_holdings() {
    let state = r#"{"channel":"spotState","data":{"spotState":{"balances":[{"coin":"USDC","token":0,"hold":"3","total":"20"},{"coin":"UPURR","token":1,"hold":"1","total":"10"}]}}}"#;
    for policy in [PublicFeedPolicy::Direct, PublicFeedPolicy::Shared] {
        let (mut e, socket) = ready_with_policy(true, policy);
        e.drain_plain().for_each(drop);
        let balance = e.store().balance().clone();
        let raw = e.store().currency_balances().unwrap().to_vec();
        if policy == PublicFeedPolicy::Direct {
            support::message(
                &mut e,
                socket,
                2000.,
                r#"{"channel":"allMids","data":{"mids":{"PURR/USDC":"0.3"}}}"#,
            );
        } else {
            e.apply_public_feed(
                2000.,
                serde_json::from_str(
                    r#"{"tickers":[{"symbol":"PURR/USDC","last":0.3,"mark":0.14}]}"#,
                )
                .unwrap(),
            )
            .unwrap();
        }
        assert_eq!(
            e.store().balance(),
            &balance,
            "spot quotes do not run perpetual PnL math"
        );
        assert_eq!(e.store().currency_balances().unwrap(), raw);
        support::message(&mut e, socket, 2100., state);
        assert!((e.store().balance().total - 21.4).abs() < 1e-12);
        assert_eq!(e.store().currency_balances().unwrap()[1].balance.total, 10.);
        assert!((e.store().coin_balances().unwrap()[1].notional - 1.4).abs() < 1e-12);
        if policy == PublicFeedPolicy::Shared {
            e.apply_public_feed(
                2200.,
                serde_json::from_str(
                    r#"{"tickers":[{"symbol":"PURR/USDC","last":0.3,"mark":0.3}]}"#,
                )
                .unwrap(),
            )
            .unwrap();
            assert!((e.store().balance().total - 21.4).abs() < 1e-12);
            // Model a late local metadata quote write and let the engine restore
            // provider ownership at the next ordinary dispatch boundary.
            e.store_mut().update_ticker("PURR/USDC", |t| {
                t.mark = 999.;
                t.last = 999.;
            });
            support::message(&mut e, socket, 2300., r#"{"channel":"pong","data":{}}"#);
            assert_eq!(e.store().ticker("PURR/USDC").unwrap().mark, 0.3);
            assert!((e.store().balance().total - 21.4).abs() < 1e-12);
            support::message(&mut e, socket, 2400., state);
            assert!((e.store().balance().total - 23.).abs() < 1e-12);
            assert!((e.store().coin_balances().unwrap()[1].notional - 3.).abs() < 1e-12);
            assert_eq!(e.store().currency_balances().unwrap()[1].currency, "UPURR");
            assert_eq!(e.store().currency_balances().unwrap()[1].balance.total, 10.);
            assert_eq!(e.store().balance().upnl, 0.);
        }
    }
}

#[test]
fn periodic_account_policy_changes_preserve_inflight_reads_and_fence_stale_timers() {
    let (mut e, _) = ready(true);
    let now = 2000.;
    prepared_now(&mut e).into_iter().for_each(drop);
    e.handle(
        now,
        Event::PollScaleChanged {
            scale: f64::INFINITY,
        },
    );
    let stale: Vec<_> = prepared_now(&mut e)
        .into_iter()
        .filter_map(|a| match a {
            Action::ClearTimer { timer } => Some(timer),
            _ => None,
        })
        .collect();
    assert_eq!(stale.len(), 1, "one recurring account registration");
    let mut obsolete = stale;
    let mut current = None;
    for interval in [100_000_f64, 1_500.] {
        e.handle(
            now,
            Event::PollScaleChanged {
                scale: interval / POLL_MS,
            },
        );
        let actions: Vec<_> = prepared_now(&mut e).into_iter().collect();
        assert!(!actions.iter().any(|a| matches!(a, Action::Http(_))));
        let timers: Vec<_> = actions
            .iter()
            .filter_map(|a| match a {
                Action::SetTimer { timer, at_ms } => Some((*timer, *at_ms)),
                _ => None,
            })
            .collect();
        assert_eq!(timers.len(), 1);
        assert_eq!(timers[0].1, now + interval.max(10000.0));
        if let Some((timer, _)) = current.replace(timers[0]) {
            obsolete.push(timer);
        }
    }
    for timer in obsolete {
        e.handle(now, Event::TimerFired { timer });
        assert!(
            !prepared_now(&mut e)
                .into_iter()
                .any(|a| matches!(a, Action::Http(_)))
        );
    }
    let (timer, due) = current.unwrap();
    e.handle(due, Event::TimerFired { timer });
    let mut pending: Vec<_> = prepared_now(&mut e)
        .into_iter()
        .filter_map(|a| match a {
            Action::Http(r) => Some(r),
            _ => None,
        })
        .collect();
    assert!(
        pending
            .iter()
            .any(|r| support::kind(r) == "spotClearinghouseState"),
        "actual native account request"
    );
    // Pause while REST is in flight. Completion may finish the current read
    // chain, but must not recreate an active recurring host timer.
    e.handle(
        due,
        Event::PollScaleChanged {
            scale: f64::INFINITY,
        },
    );
    prepared_now(&mut e).into_iter().for_each(drop);
    for _ in 0..12 {
        if pending.is_empty() {
            break;
        }
        for r in std::mem::take(&mut pending) {
            let body = r#"{"balances":[{"coin":"USDC","token":0,"hold":"0","total":"1000"}]}"#;
            e.handle(
                due + 1.,
                Event::HttpResponse {
                    request: r.id,
                    response: safe_cex_engine::Response {
                        status: 200,
                        headers: "",
                        body,
                    },
                },
            );
            pending.extend(prepared_now(&mut e).into_iter().filter_map(|a| match a {
                Action::Http(r) => Some(r),
                _ => None,
            }));
        }
    }
    assert!(pending.is_empty(), "all fixture account reads complete");
    e.handle(
        due + 2.,
        Event::PollScaleChanged {
            scale: 10_000. / POLL_MS,
        },
    );
    let resumed: Vec<_> = prepared_now(&mut e)
        .into_iter()
        .filter_map(|a| match a {
            Action::SetTimer { timer, at_ms } => Some((timer, at_ms)),
            _ => None,
        })
        .collect();
    assert_eq!(
        resumed.len(),
        1,
        "completion retains one paused registration"
    );
    assert_eq!(resumed[0].1, due + 2. + 10_000_f64.max(10000.0));
}
#[test]
fn spot_open_orders_are_loaded_and_externally_canceled_orders_are_removed() {
    let mut e = support::private_engine(
        Options {
            key: Some("0x14791697260e4c9a71f18484c9f997b308e59325".into()),
            application_id: Some("0x14791697260e4c9a71f18484c9f997b308e59325".into()),
            ..Options::default()
        },
        "0x0123456789012345678901234567890123456789012345678901234567890123".into(),
        true,
    );
    e.start(1000.0);
    let r = take_http(&mut e);
    support::reply(&mut e, &r, 200, META);
    let rows = r#"[{"coin":"@1","side":"B","limitPx":"0.0009","sz":"5","oid":77,"timestamp":1000,"origSz":"5","orderType":"Limit","tif":"Gtc","reduceOnly":false,"isTrigger":false,"triggerPx":"0","isPositionTpsl":false}]"#;
    let mut sync = None;
    for a in e.drain_plain().collect::<Vec<_>>() {
        match a {
            Action::Http(r) if support::kind(&r) == "frontendOpenOrders" => {
                support::reply(&mut e, &r, 200, rows);
            }
            Action::Http(r) => support::reply(&mut e, &r, 200, r#"{"balances":[]}"#),
            Action::SetTimer {
                timer,
                at_ms: 11_000.0,
            } => sync = Some(timer),
            _ => {}
        }
    }
    let order = e.store().order("77").expect("resting spot order loaded");
    assert_eq!(order.symbol, "HFUN/USDC");
    assert_eq!(order.amount, 5.0);
    e.handle(
        11_000.0,
        Event::TimerFired {
            timer: sync.expect("spot sync timer"),
        },
    );
    let reads: Vec<_> = e
        .drain_plain()
        .filter_map(|a| match a {
            Action::Http(r) => Some(r),
            _ => None,
        })
        .collect();
    let orders = reads
        .iter()
        .find(|r| support::kind(r) == "frontendOpenOrders")
        .expect("periodic spot open-order read");
    support::reply(&mut e, orders, 200, "[]");
    assert!(
        e.store().order("77").is_none(),
        "order canceled elsewhere stayed open"
    );
}
#[test]
fn open_order_read_sent_before_a_full_fill_cannot_restore_the_order() {
    let mut e = support::private_engine(
        Options {
            key: Some("0x14791697260e4c9a71f18484c9f997b308e59325".into()),
            application_id: Some("0x14791697260e4c9a71f18484c9f997b308e59325".into()),
            ..Options::default()
        },
        "0x0123456789012345678901234567890123456789012345678901234567890123".into(),
        true,
    );
    e.start(1000.0);
    let r = take_http(&mut e);
    support::reply(&mut e, &r, 200, META);
    let rows = r#"[{"coin":"@1","side":"B","limitPx":"0.0009","sz":"5","oid":78,"timestamp":1000,"origSz":"5","orderType":"Limit","tif":"Gtc","reduceOnly":false,"isTrigger":false,"triggerPx":"0","isPositionTpsl":false}]"#;
    let (mut sync, mut socket) = (None, None);
    for a in e.drain_plain().collect::<Vec<_>>() {
        match a {
            Action::Http(r) if support::kind(&r) == "frontendOpenOrders" => {
                support::reply(&mut e, &r, 200, rows);
            }
            Action::Http(r) => support::reply(&mut e, &r, 200, r#"{"balances":[]}"#),
            Action::SetTimer {
                timer,
                at_ms: 11_000.0,
            } => sync = Some(timer),
            Action::WsConnect { socket: s, .. } => socket = Some(s),
            _ => {}
        }
    }
    let socket = socket.unwrap();
    e.handle(1000.0, Event::WsOpened { socket });
    for a in e.drain_plain().collect::<Vec<_>>() {
        match a {
            Action::Http(r) if support::kind(&r) == "frontendOpenOrders" => {
                support::reply(&mut e, &r, 200, rows);
            }
            Action::Http(r) => support::reply(&mut e, &r, 200, r#"{"balances":[]}"#),
            _ => {}
        }
    }
    assert!(e.store().order("78").is_some());
    e.handle(
        11_000.0,
        Event::TimerFired {
            timer: sync.unwrap(),
        },
    );
    let stale = e
        .drain_plain()
        .find_map(|a| match a {
            Action::Http(r) if support::kind(&r) == "frontendOpenOrders" => Some(r),
            _ => None,
        })
        .expect("periodic read in flight");
    support::message(
        &mut e,
        socket,
        11_001.0,
        r#"{"channel":"userFills","data":{"isSnapshot":false,"fills":[{"coin":"@1","side":"B","px":"0.0009","sz":"5","time":11001,"tid":31,"oid":78}]}}"#,
    );
    assert!(e.store().order("78").is_none());
    support::reply(&mut e, &stale, 200, rows);
    assert!(
        e.store().order("78").is_none(),
        "stale read restored a filled order"
    );
}

#[test]
fn a_spot_market_without_a_positive_step_is_skipped_as_malformed() {
    let mut e = safe_cex_engine::test_support::seeded_engine(Hyperliquid::new_spot(Options {
        public_data_only: true,
        ..Options::default()
    }));
    e.start(1000.0);
    let r = take_http(&mut e);
    support::reply(
        &mut e,
        &r,
        200,
        &META.replace(
            r#""name":"HFUN","index":2,"szDecimals":2"#,
            r#""name":"HFUN","index":2,"szDecimals":400"#,
        ),
    );
    assert!(e.store().market("PURR/USDC").is_some());
    assert!(e.store().market("HFUN/USDC").is_none());
}

mod owned_nonpageable {
    use super::*;
    use safe_cex_engine::{Action, ErrorKind, Event, Level, Notice, Outcome, Value, log::code};

    fn queries() -> [Query; 3] {
        [
            Query::Fills {
                symbol: None,
                order_id: None,
                from_ms: None,
                to_ms: None,
                limit: None,
            },
            Query::OrderHistory {
                symbol: None,
                from_ms: None,
                to_ms: None,
                limit: None,
            },
            Query::Income {
                symbol: None,
                kind: None,
                from_ms: None,
                to_ms: None,
                limit: None,
            },
        ]
    }
    fn incomplete(output: &[Action], command: u32) {
        let [
            Action::Notice(Notice::Event(marker)),
            Action::Notice(Notice::CommandDone {
                command: owner,
                result,
            }),
        ] = output
        else {
            panic!("one coverage marker before one result, and no I/O: {output:?}");
        };
        assert_eq!(*owner, command);
        assert_eq!(result, "[]");
        assert_eq!(marker.code, code::HISTORY_INCOMPLETE);
        assert_eq!(marker.level, Level::Warn);
        assert!(marker.message.contains("INCOMPLETE"));
        assert!(marker.message.contains("Hyperliquid spot"));
        assert!(
            matches!(marker.fields.as_slice(), [("command", Value::Num(owner)), ("reason", Value::Str(reason))] if *owner == f64::from(command) && reason == "noNativeRead")
        );
    }

    #[test]
    fn history_has_owned_incomplete_coverage_even_with_cached_orders_and_error_log_level() {
        let (mut e, _) = placed();

        prepared_now(&mut e).into_iter().for_each(drop);
        let before = e.store().orders().to_vec();
        assert!(
            !before.is_empty(),
            "live orders do not establish history completeness"
        );
        let balance = e.store().balance().clone();
        e.set_log_level(Level::Error);
        for (index, query) in queries().into_iter().enumerate() {
            let command = 100 + index as u32;
            e.handle(5000., Event::Command(Command::Query { command, query }));
            incomplete(
                &prepared_now(&mut e).into_iter().collect::<Vec<_>>(),
                command,
            );
            assert_eq!(e.store().orders(), before);
            assert_eq!(e.store().balance(), &balance);
        }
    }

    #[test]
    fn public_trade_refusal_is_typed_not_sent_with_original_text_and_no_coverage() {
        let (mut e, _) = placed();
        prepared_now(&mut e).into_iter().for_each(drop);
        e.handle(
            5000.,
            Event::Command(Command::Query {
                command: 200,
                query: Query::PublicTrades {
                    symbol: "HFUN/USDC".into(),
                    limit: Some(10),
                },
            }),
        );
        let output: Vec<_> = prepared_now(&mut e).into_iter().collect();
        let [
            Action::Notice(Notice::CommandFailed {
                command: 200,
                error,
            }),
        ] = output.as_slice()
        else {
            panic!("one refusal, no I/O or unrelated coverage: {output:?}");
        };
        assert_eq!(
            error.message,
            "Hyperliquid spot public trades query is not supported"
        );
        assert_eq!(error.kind, Some(ErrorKind::Unsupported));
        assert_eq!(error.outcome, Some(Outcome::NotSent));
    }

    #[test]
    fn lookup_miss_remains_nondefinitive_without_a_history_marker_or_io() {
        let (mut e, _) = placed();
        prepared_now(&mut e).into_iter().for_each(drop);
        e.handle(
            5000.,
            Event::Command(Command::Query {
                command: 300,
                query: Query::OrderByClientId {
                    symbol: "HFUN/USDC".into(),
                    client_order_id: "0x11111111111111111111111111111111".into(),
                },
            }),
        );
        let output: Vec<_> = prepared_now(&mut e).into_iter().collect();
        let [
            Action::Notice(Notice::CommandDone {
                command: 300,
                result,
            }),
        ] = output.as_slice()
        else {
            panic!("one explicit nondefinitive lookup, no history marker or I/O: {output:?}");
        };
        assert_eq!(result, r#"{"found":false,"definitive":false}"#);
    }
    #[test]
    fn existing_local_lookup_hit_stays_separate_from_unavailable_history() {
        let (mut e, _) = placed();
        prepared_now(&mut e).into_iter().for_each(drop);
        let cached = e.store().orders()[0].clone();
        let client_order_id = cached
            .client_order_id
            .clone()
            .expect("placement retains its client identity");
        e.handle(
            5000.,
            Event::Command(Command::Query {
                command: 400,
                query: Query::OrderByClientId {
                    symbol: cached.symbol.clone(),
                    client_order_id,
                },
            }),
        );
        let output: Vec<_> = prepared_now(&mut e).into_iter().collect();
        let [
            Action::Notice(Notice::CommandDone {
                command: 400,
                result,
            }),
        ] = output.as_slice()
        else {
            panic!(
                "cache lookup retains its own positive contract, no history marker/I/O: {output:?}"
            );
        };
        let result: serde_json::Value = serde_json::from_str(result).unwrap();
        assert_eq!(result["found"], true);
        assert_eq!(result["order"]["id"], cached.id);
        assert!(result.get("definitive").is_none());
        assert_eq!(e.store().orders(), &[cached]);
    }
}
#[test]
fn spot_native_tier_with_a_wide_top_gap_keeps_its_tier() {
    let (mut e, s) = ready(false);
    e.handle(
        2000.0,
        Event::Command(Command::SubscribeOrderBook {
            symbol: "PURR/USDC".into(),
        }),
    );
    e.drain_plain().for_each(drop);
    // Coarse tier: every price a multiple of 10 ticks.
    support::message(
        &mut e,
        s,
        2100.0,
        r#"{"channel":"l2Book","data":{"coin":"PURR/USDC","time":2100,"levels":[[{"px":"0.2","sz":"20"},{"px":"0.1999","sz":"30"},{"px":"0.1998","sz":"30"}],[{"px":"0.21","sz":"40"},{"px":"0.2101","sz":"50"},{"px":"0.2102","sz":"50"}]]}}"#,
    );
    // Native tier with a 5-tick top gap; the gap alone would read as the coarse tier.
    support::message(
        &mut e,
        s,
        2200.0,
        r#"{"channel":"l2Book","data":{"coin":"PURR/USDC","time":2200,"levels":[[{"px":"0.2","sz":"2"},{"px":"0.19995","sz":"3"},{"px":"0.19993","sz":"3"}],[{"px":"0.21","sz":"4"},{"px":"0.21005","sz":"5"},{"px":"0.21007","sz":"5"}]]}}"#,
    );
    let book = e
        .venue()
        .books()
        .find(|(s, _)| *s == "PURR/USDC")
        .unwrap()
        .1;
    // Both tiers kept: three native levels plus the two deeper coarse levels.
    assert_eq!(book.bids().len(), 5);
    assert_eq!(book.asks().len(), 5);
}

#[test]
fn a_watched_spot_pair_takes_last_from_trades_and_mid_price_from_mids() {
    let (mut e, s) = ready(false);
    e.handle(
        2000.0,
        Event::Command(Command::SubscribeOrderBook {
            symbol: "PURR/USDC".into(),
        }),
    );
    assert!(e.drain_plain().any(|a| matches!(a, Action::WsSend { text, .. }
        if text == r#"{"method":"subscribe","subscription":{"type":"trades","coin":"PURR/USDC"}}"#)));
    support::message(
        &mut e,
        s,
        2100.0,
        r#"{"channel":"trades","data":[{"coin":"PURR/USDC","side":"A","px":"0.215","sz":"10","time":2100,"hash":"0x0","tid":1}]}"#,
    );
    support::message(
        &mut e,
        s,
        2200.0,
        r#"{"channel":"allMids","data":{"mids":{"PURR/USDC":"0.22"}}}"#,
    );
    let ticker = e.store().ticker("PURR/USDC").unwrap();
    assert_eq!((ticker.last, ticker.mid_price), (0.215, Some(0.22)));
}

#[test]
fn a_trade_print_does_not_move_a_spot_market_order_price() {
    let (mut e, s) = ready(true);
    e.handle(
        2000.0,
        Event::Command(Command::SubscribeOrderBook {
            symbol: "PURR/USDC".into(),
        }),
    );
    support::message(
        &mut e,
        s,
        2100.0,
        r#"{"channel":"trades","data":[{"coin":"PURR/USDC","side":"B","px":"0.3","sz":"10","time":2100,"hash":"0x0","tid":1}]}"#,
    );
    assert_eq!(e.store().ticker("PURR/USDC").unwrap().last, 0.3);
    e.drain_plain().for_each(drop);
    let mut o = order("PURR/USDC");
    o.kind = OrderType::Market;
    o.amount = 10.0;
    o.price = None;
    e.handle(
        3000.0,
        Event::Command(Command::PlaceOrders {
            command: 1,
            orders: vec![o],
        }),
    );
    let r = take_http(&mut e);
    let p: serde_json::Value = serde_json::from_str(r.body.as_ref().unwrap()).unwrap();
    assert_eq!(
        p["action"]["orders"][0]["p"], "0.21973",
        "mid 0.209265 + 5%"
    );
}

fn spot_cancel_status_trace(status: serde_json::Value, unknown: bool) {
    let (mut e, _) = placed();
    e.handle(
        5000.,
        Event::Command(Command::AmendOrder {
            command: 2,
            id: "101".into(),
            price: Some(0.002),
            amount: Some(6000.),
        }),
    );
    size_only(&mut e);
    let cancel = take_http(&mut e);
    let body: serde_json::Value = serde_json::from_str(cancel.body.as_deref().unwrap()).unwrap();
    assert_eq!(body["action"]["type"], "cancelByCloid");
    acknowledge(&mut e, &cancel, 5001., &serde_json::json!({"status":"ok","response":{"type":"cancel","data":{"statuses":[status]}}}).to_string());
    let actions = prepared_now(&mut e);
    let actions = support::advance_packet_timers(&mut e, actions, 20_000.);
    assert!(
        !actions
            .iter()
            .any(|a| matches!(a, Action::Http(r) if r.url.ends_with("/exchange"))),
        "no replacement or retry after cancel failure"
    );
    let failures: Vec<_> = actions
        .iter()
        .filter_map(|a| match a {
            Action::Notice(Notice::CommandFailed { command: 2, error }) => Some(error),
            _ => None,
        })
        .collect();
    assert_eq!(failures.len(), 1);
    assert!(
        !actions
            .iter()
            .any(|a| matches!(a, Action::Notice(Notice::CommandDone { command: 2, .. })))
    );
    if unknown {
        assert_eq!(failures[0].outcome, Some(safe_cex_engine::Outcome::Unknown));
        let events = actions
            .iter()
            .filter_map(|action| match action {
                Action::Notice(Notice::Event(event)) => Some(event.clone()),
                _ => None,
            })
            .collect::<Vec<_>>();
        support::assert_unknown_publication(
            &serde_json::to_value(failures[0]).expect("error"),
            &events,
            2,
        );
    }
}

#[test]
fn spot_cancel_errors_stop_before_replacement_including_terminal_misses() {
    // TS hyperliquidspot.api.ts:78-95 throws; spot exchange:1205-1209 has no catch.
    // KNOWN-ISSUE: see ~/agent-reports/known-issues-for-sam.txt row: hyperliquidspot | shared-placement-validation
    for error in [
        "Cannot cancel this order",
        "Order was never placed, already canceled, or filled. asset=10001",
    ] {
        spot_cancel_status_trace(serde_json::json!({"error":error}), false);
    }
}

#[test]
fn spot_unknown_cancel_reply_keeps_fence_before_replacement() {
    // TS spot exchange:1182-1187,1205-1209 does not validate this 2xx cancellation row.
    // PARITY-EXCEPTION: stop-after-UNKNOWN (Sean/daxx, 2026-11-08); TS continues at hyperliquidspot.exchange.ts:787-790,1013-1016,1182-1187,1205-1209.
    // KNOWN-ISSUE: see ~/agent-reports/known-issues-for-sam.txt row: hyperliquidspot | shared-placement-validation
    spot_cancel_status_trace(serde_json::json!({"mystery":true}), true);
}

/// Spot plain rows share one order action since feat/hyperliquid-batched-placements, which
/// replaced the TS serial pins here: each status row settles its own order, a refused row
/// fails only itself, an unproven reply is Unknown, and nothing is resent.
fn spot_batch_status_trace(rows: serde_json::Value, expected: &[&str], partial: &[&str]) {
    let (mut e, _) = ready(true);
    e.drain_plain().for_each(drop);
    let mut first = order("HFUN/USDC");
    first.client_order_id = None;
    first.price = Some(0.002);
    first.amount = 6000.;
    let mut second = first.clone();
    second.amount = 1.;
    e.handle(
        5000.,
        Event::Command(Command::PlaceOrders {
            command: 72,
            orders: vec![first.clone(), second, first],
        }),
    );
    let mut actions = prepared_now(&mut e);
    let mut writes = Vec::new();
    let mut terminals = Vec::new();
    let mut events = Vec::new();
    let mut failure = None;
    for _ in 0..8 {
        for action in &actions {
            match action {
                Action::Http(r) if r.url.ends_with("/exchange") => {
                    let body: serde_json::Value =
                        serde_json::from_str(r.body.as_deref().unwrap()).unwrap();
                    writes.push(body["action"].clone());
                    assert_eq!(writes.len(), 1, "one batched write; no suffix or resend");
                    support::reply(&mut e, r, 200, &serde_json::json!({"status":"ok","response":{"type":"order","data":{"statuses":rows}}}).to_string());
                }
                Action::Notice(Notice::CommandDone { command: 72, .. }) => terminals.push(false),
                Action::Notice(Notice::CommandFailed { command: 72, error }) => {
                    failure = Some(serde_json::to_value(error).expect("error"));
                    terminals.push(true);
                }
                Action::Notice(Notice::Event(event)) => events.push(event.clone()),
                _ => {}
            }
        }
        let next = prepared_now(&mut e);
        actions = support::advance_packet_timers(&mut e, next, 20_000.);
    }
    assert_eq!(writes.len(), 1);
    let wire = &writes[0];
    assert_eq!(wire["type"], "order");
    assert_eq!(wire["grouping"], "na");
    let wires = wire["orders"].as_array().unwrap();
    assert_eq!(wires.len(), 3);
    for (row, size) in wires.iter().zip(["6000", "1", "6000"]) {
        assert_eq!(row["a"], 10001);
        assert_eq!(row["s"], size);
        assert_eq!(row["p"], "0.002");
    }
    let whole = expected.iter().all(|status| *status == "placed");
    assert_eq!(terminals, vec![!whole]);
    let Some(error) = failure else {
        return;
    };
    let statuses: Vec<_> = error["elements"]
        .as_array()
        .expect("journal")
        .iter()
        .map(|row| row["status"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(statuses, expected, "{error}");
    if partial.is_empty() {
        assert!(error.get("partial").is_none(), "{error}");
    } else {
        assert_eq!(error["partial"]["orderIds"], serde_json::json!(partial));
    }
    if expected.contains(&"unknown") {
        support::assert_unknown_publication(&error, &events, 72);
    }
}

#[test]
fn spot_serial_rows_pin_native_partial_sends_and_stop_after_refusal() {
    // TS spot exchange:1007-1016 posted each row serially; plain rows now share one action
    // (feat/hyperliquid-batched-placements), so a refusal fails only its own row.
    // KNOWN-ISSUE: see ~/agent-reports/known-issues-for-sam.txt row: hyperliquidspot | shared-placement-validation
    let resting = |oid: u64| serde_json::json!({"resting":{"oid":oid}});
    spot_batch_status_trace(
        serde_json::json!([resting(91), resting(92), resting(93)]),
        &["placed", "placed", "placed"],
        &[],
    );
    spot_batch_status_trace(
        serde_json::json!([resting(91), {"error":"Order must have minimum value of $10."}, resting(93)]),
        &["placed", "notSent", "placed"],
        &["91", "93"],
    );
}

#[test]
fn spot_unrecognized_or_empty_statuses_keep_unknown_fence_after_accepted_prefix() {
    // TS spot exchange:787-790,1013-1016 drops unknown/empty rows; exchanges/base.ts:1111-1114 continues.
    // PARITY-EXCEPTION: stop-after-UNKNOWN (Sean/daxx, 2026-11-08); TS continues at hyperliquidspot.exchange.ts:787-790,1013-1016,1182-1187,1205-1209.
    // KNOWN-ISSUE: see ~/agent-reports/known-issues-for-sam.txt row: hyperliquidspot | shared-placement-validation
    let resting = |oid: u64| serde_json::json!({"resting":{"oid":oid}});
    // A short or unparseable batch reply cannot be mapped to rows, so every row is Unknown.
    for rows in [
        serde_json::json!([]),
        serde_json::json!([resting(91)]),
        serde_json::json!([resting(91), {"mystery":true}, resting(93)]),
    ] {
        spot_batch_status_trace(rows, &["unknown", "unknown", "unknown"], &[]);
    }
    spot_batch_status_trace(
        serde_json::json!([resting(91), "mystery", resting(93)]),
        &["placed", "unknown", "placed"],
        &["91", "93"],
    );
}

#[test]
fn a_spot_client_id_frees_after_its_record_expires_without_any_order_frame() {
    // Standalone spot reads no orderUpdates, so no terminal frame ever releases a cloid.
    let (mut e, _) = ready(true);
    e.drain_plain().for_each(drop);
    let place = |e: &mut Engine<Hyperliquid>, at: f64, command| {
        e.handle(
            at,
            Event::Command(Command::PlaceOrders {
                command,
                orders: vec![order("HFUN/USDC")],
            }),
        );
        e.drain_plain().collect::<Vec<_>>()
    };
    let write = |actions: &[Action]| {
        actions.iter().find_map(|action| match action {
            Action::Http(request) if request.url.ends_with("/exchange") => Some(request.clone()),
            _ => None,
        })
    };
    let first = write(&place(&mut e, 2000., 91)).expect("first placement");
    support::reply(
        &mut e,
        &first,
        200,
        r#"{"status":"ok","response":{"type":"order","data":{"statuses":[{"filled":{"oid":12,"totalSz":"6208","avgPx":"0.00093722"}}]}}}"#,
    );
    e.drain_plain().for_each(drop);
    let actions = place(&mut e, 2000. + 31. * 60_000., 92);
    assert!(
        !actions.iter().any(|action| matches!(
            action,
            Action::Notice(Notice::CommandFailed { command: 92, .. })
        )),
        "{actions:?}"
    );
    assert!(write(&actions).is_some(), "{actions:?}");
}

#[test]
fn spot_native_amend_uses_fresh_finest_depth_tier_and_rejects_crossing() {
    for (price, allowed, coarse, command_at) in [
        (0.0008, true, None, 4100.),
        (0.000911, false, None, 4100.),
        (0.0008, false, Some((10_000., 0.0011)), 10_100.),
        (0.0008, false, Some((4050., 0.0008)), 4100.),
    ] {
        let (mut e, socket) = placed();
        e.store_mut()
            .update_order("101", |o| o.time_in_force = Some(TimeInForce::PostOnly));
        e.handle(
            4000.,
            Event::Command(Command::SubscribeOrderBook {
                symbol: "HFUN/USDC".into(),
            }),
        );
        prepared_now(&mut e);
        support::message(
            &mut e,
            socket,
            4001.,
            r#"{"channel":"l2Book","data":{"coin":"@1","time":4000,"levels":[[{"px":"0.000901","sz":"10000"}],[{"px":"0.000911","sz":"10000"}]]}}"#,
        );
        prepared_now(&mut e);
        if let Some((time, ask)) = coarse {
            support::message(
                &mut e,
                socket,
                time,
                &serde_json::json!({
                    "channel":"l2Book","data":{"coin":"@1","time":time,
                    "levels":[[{"px":"0.0007","sz":"10000"}],[{"px":ask.to_string(),"sz":"10000"}]]}
                })
                .to_string(),
            );
            prepared_now(&mut e);
        }
        e.handle(
            command_at,
            Event::Command(Command::AmendOrder {
                command: 2,
                id: "101".into(),
                price: Some(price),
                amount: Some(15000.),
            }),
        );
        let mut actions = prepared_now(&mut e);
        if let Some(read) = actions.iter().find_map(|a| match a {
            Action::Http(r) if support::kind(r) == "orderStatus" => Some(r.clone()),
            _ => None,
        }) {
            support::answer_order_status(&mut e, &read);
            actions.extend(prepared_now(&mut e));
        }
        if let Some(read) = actions.iter().find_map(|a| match a {
            Action::Http(r) if support::kind(r) == "l2Book" => Some(r.clone()),
            _ => None,
        }) {
            support::reply(&mut e, &read, 503, "unavailable");
            actions.extend(prepared_now(&mut e));
        }
        let sent = actions.iter().find_map(|a| match a {
            Action::Http(r) if r.url.ends_with("/exchange") => Some(r),
            _ => None,
        });
        assert_eq!(sent.is_some(), allowed, "{price}: {actions:?}");
        if let Some(request) = sent {
            let wire: serde_json::Value =
                serde_json::from_str(request.body.as_deref().unwrap()).unwrap();
            assert_eq!(wire["action"]["type"], "batchModify");
        } else {
            assert!(actions.iter().any(|a| matches!(a,Action::Notice(Notice::CommandFailed {command:2,error}) if error.outcome==Some(safe_cex_engine::Outcome::NotSent))));
        }
        assert!(e.store().order("101").is_some());
    }
}

#[test]
fn a_spot_amend_obtains_full_precision_depth_without_a_ui_book() {
    let (mut e, _) = placed();
    e.store_mut()
        .update_order("101", |o| o.time_in_force = Some(TimeInForce::PostOnly));
    e.handle(
        4100.,
        Event::Command(Command::AmendOrder {
            command: 2,
            id: "101".into(),
            price: Some(0.0008),
            amount: Some(15000.),
        }),
    );
    let actions = prepared_now(&mut e);
    let source = actions
        .iter()
        .find_map(|a| match a {
            Action::Http(r) if support::kind(r) == "orderStatus" => Some(r),
            _ => None,
        })
        .expect("sizing first");
    support::answer_order_status(&mut e, source);
    let actions = prepared_now(&mut e);
    let quote = actions
        .iter()
        .find_map(|a| match a {
            Action::Http(r) if support::kind(r) == "l2Book" => Some(r),
            _ => None,
        })
        .expect("on-demand full precision quote");
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(quote.body.as_deref().unwrap()).unwrap()["coin"],
        "@1"
    );
    support::reply(
        &mut e,
        quote,
        200,
        r#"{"coin":"@1","time":4100,"levels":[[{"px":"0.000901","sz":"10000"}],[{"px":"0.000911","sz":"10000"}]]}"#,
    );
    let actions = prepared_now(&mut e);
    assert_eq!(
        actions
            .iter()
            .filter(|a| matches!(a, Action::Http(r) if r.url.ends_with("/exchange")))
            .count(),
        1
    );
}

/// TEAL-566: a sale over a size cap counts only coins read, or streamed whole, since the gap.
#[test]
fn currency_balances_are_current_again_once_listed_after_a_reconnect() {
    const STATE: &str = r#"{"balances":[{"coin":"PURR","token":1,"hold":"10","total":"2000"}]}"#;
    let (mut e, private) = ready(true);
    safe_cex_engine::test_support::balances_are_read_again_after_a_reconnect(
        &mut e,
        1000.,
        private,
        |r| support::kind(r) == "spotClearinghouseState",
        |_| None,
        |r| (support::kind(r) == "spotClearinghouseState").then(|| STATE.into()),
    );

    let (mut e, socket) = ready(true);
    e.drain_plain().for_each(drop);
    e.handle(2000., Event::WsClosed { socket, code: 1006 });
    let (mut timers, mut next) = (vec![], None);
    while next.is_none() {
        for action in e.drain_plain().collect::<Vec<_>>() {
            match action {
                Action::SetTimer { timer, at_ms } => timers.push((at_ms, timer)),
                Action::WsConnect { socket, .. } => next = Some(socket),
                _ => {}
            }
        }
        if next.is_none() {
            timers.sort_by(|a, b| b.0.total_cmp(&a.0));
            let (at, timer) = timers.pop().unwrap();
            e.handle(at, Event::TimerFired { timer });
        }
    }
    let socket = next.unwrap();
    e.handle(9000., Event::WsOpened { socket });
    assert!(!e.store().currency_balances_current());
    let frame = format!(r#"{{"channel":"spotState","data":{{"spotState":{STATE}}}}}"#);
    support::message(&mut e, socket, 9001., &frame);
    assert!(e.store().currency_balances_current(), "streamed whole");
}

/// TEAL-1553: a hosted engine is built with its signer and without the account's key.
fn hosted(key: Option<&str>, main: Option<&str>) -> Engine<Hyperliquid> {
    let mut e = support::private_engine(
        Options {
            key: key.map(Into::into),
            application_id: main.map(Into::into),
            ..Options::default()
        },
        AGENT_SECRET.into(),
        true,
    );
    e.set_public_feed_policy(PublicFeedPolicy::Direct).unwrap();
    e.start(1000.0);
    let r = take_http(&mut e);
    assert_eq!(support::kind(&r), "spotMetaAndAssetCtxs");
    support::reply(&mut e, &r, 200, META);
    e
}
const AGENT_SECRET: &str = "0x0123456789012345678901234567890123456789012345678901234567890123";
const MAIN: &str = "0x2222222222222222222222222222222222222222";
const RESTING: &str = r#"[{"coin":"@1","oid":77,"side":"B","limitPx":"0.0008","origSz":"20000","sz":"20000","timestamp":1,"orderType":"Limit","tif":"Gtc","reduceOnly":false,"isTrigger":false,"isPositionTpsl":false,"triggerPx":"0.0","triggerCondition":"N/A","children":[],"cloid":null}]"#;

/// Answers every read until none is left; returns the bodies, and the sockets with what they carried.
fn settle(
    e: &mut Engine<Hyperliquid>,
    role: &str,
) -> (Vec<String>, Vec<Option<SocketChannel>>, String) {
    let (mut reads, mut channels, mut sent) = (Vec::new(), Vec::new(), String::new());
    for _ in 0..20 {
        let actions = e.drain_plain().collect::<Vec<_>>();
        if actions.is_empty() {
            break;
        }
        for action in actions {
            match action {
                Action::WsConnect {
                    socket, channel, ..
                } => {
                    channels.push(channel);
                    e.handle(1000.0, Event::WsOpened { socket });
                }
                Action::WsSend { text, .. } => sent.push_str(&text),
                Action::Http(r) => {
                    let body = match support::kind(&r).as_str() {
                        "frontendOpenOrders" => RESTING,
                        "spotClearinghouseState" => {
                            r#"{"balances":[{"coin":"USDC","token":0,"hold":"16","total":"50"}]}"#
                        }
                        "userRole" => role,
                        _ => "[]",
                    };
                    reads.push(r.body.clone().unwrap_or_default());
                    support::reply(e, &r, 200, body);
                }
                _ => {}
            }
        }
    }
    (reads, channels, sent)
}

#[test]
fn a_hosted_account_streams_and_shows_its_orders_without_its_key() {
    for key in [None, Some("")] {
        let mut e = hosted(key, Some(MAIN));
        assert!(!e.store().loaded().orders, "nothing was read yet");
        let (_, channels, sent) = settle(&mut e, r#"{"role":"missing"}"#);
        assert_eq!(channels, [Some(SocketChannel::Private)]);
        assert!(sent.contains("spotState") && sent.contains(MAIN), "{sent}");
        let ids: Vec<_> = e.store().orders().iter().map(|o| o.id.clone()).collect();
        assert_eq!(ids, ["77"]);
    }
}

#[test]
fn an_account_named_by_its_signer_alone_is_looked_up_first() {
    let mut e = hosted(None, None);
    let loaded = e.store().loaded();
    assert!(!loaded.orders && !loaded.positions, "not an empty account");
    let role = format!(r#"{{"role":"agent","data":{{"user":"{MAIN}"}}}}"#);
    let (reads, channels, sent) = settle(&mut e, &role);
    assert!(reads[0].contains("userRole"), "{reads:?}");
    assert_eq!(channels, [Some(SocketChannel::Private)]);
    assert!(sent.contains("spotState") && sent.contains(MAIN), "{sent}");
    assert_eq!(e.store().orders().len(), 1);
}

#[test]
fn an_account_nobody_knows_is_an_error_and_never_an_empty_one() {
    let mut e = hosted(None, None);
    let mut errors = Vec::new();
    for _ in 0..10 {
        for action in e.drain_plain().collect::<Vec<_>>() {
            match action {
                Action::Http(r) => support::reply(&mut e, &r, 200, r#"{"role":"missing"}"#),
                Action::Notice(Notice::Event(event))
                    if event.level == safe_cex_engine::Level::Error =>
                {
                    errors.push(event.message)
                }
                _ => {}
            }
        }
    }
    assert!(
        errors.iter().any(|m| m.contains("could not be resolved")),
        "{errors:?}"
    );
    let loaded = e.store().loaded();
    assert!(!loaded.orders && !loaded.positions);
}
