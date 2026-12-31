//! Cancel/replace races from the USD-M and portfolio-margin cancel-order contracts.
//! https://developers.binance.com/docs/derivatives/usds-margined-futures/trade/rest-api/Cancel-Order
//! https://developers.binance.com/docs/derivatives/portfolio-margin/trade/Cancel-UM-Order
use support::Options;
mod support;

use safe_cex_engine::error::Outcome;
use safe_cex_engine::model::OrderStatus;
use safe_cex_engine::{Command, Event, Method};
use safe_cex_venue_binance::Variant;
use support::Harness;

/// PM limits still cancel, then replace; USD-M limits modify in place (`native_modify`).
const LIMIT_CANCEL_REPLACE: [Variant; 1] = [Variant::PortfolioMargin];

fn root(variant: Variant) -> &'static str {
    if variant == Variant::PortfolioMargin {
        "/papi/v1/um"
    } else {
        "/fapi/v1"
    }
}
fn id(variant: Variant) -> &'static str {
    if variant == Variant::PortfolioMargin {
        "maker"
    } else {
        "12"
    }
}
fn socket(variant: Variant) -> &'static str {
    if variant == Variant::PortfolioMargin {
        "/pm/ws"
    } else {
        "/private/ws"
    }
}
fn ready(variant: Variant) -> Harness {
    ready_orders(variant, None)
}
fn ready_orders(variant: Variant, full_close: Option<bool>) -> Harness {
    ready_reads(
        variant,
        full_close,
        (200, "[]"),
        (200, r#"{"dualSidePosition":false}"#),
    )
}
fn ready_reads(
    variant: Variant,
    full_close: Option<bool>,
    brackets: (u16, &str),
    position_mode: (u16, &str),
) -> Harness {
    let mut h = Harness::started(Options {
        variant,
        key: Some("api-key".into()),
        secret: Some("secret".into()),
        ..Options::default()
    });
    let root = root(variant);
    h.respond("/fapi/v1/exchangeInfo", 200, support::EXCHANGE_INFO);
    h.respond(&format!("{root}/leverageBracket"), brackets.0, brackets.1);
    h.respond("/fapi/v1/ticker/24hr", 200, support::DAILY);
    h.respond("/fapi/v1/ticker/bookTicker", 200, support::BOOK_TICKERS);
    h.respond("/fapi/v1/premiumIndex", 200, support::PREMIUM);
    h.respond(
        if variant == Variant::PortfolioMargin {
            "/papi/v1/listenKey"
        } else {
            "/fapi/v1/listenKey"
        },
        200,
        r#"{"listenKey":"private-key"}"#,
    );
    h.respond(
        &format!("{root}/positionSide/dual"),
        position_mode.0,
        position_mode.1,
    );
    h.respond(
        if variant == Variant::PortfolioMargin {
            "/papi/v1/um/positionRisk"
        } else {
            "/fapi/v3/positionRisk"
        },
        200,
        r#"[{"symbol":"BTCUSDT","positionSide":"BOTH","positionAmt":"7","entryPrice":"100","markPrice":"100","unRealizedProfit":"0","leverage":"20","marginType":"cross","notional":"700","liquidationPrice":"50"}]"#,
    );
    h.respond(
        if variant == Variant::PortfolioMargin {
            "/papi/v1/um/symbolConfig"
        } else {
            "/fapi/v1/symbolConfig"
        },
        200,
        "[]",
    );
    if variant == Variant::PortfolioMargin {
        h.respond("/papi/v1/balance", 200, "[]");
    } else {
        h.respond("/fapi/v3/account", 200, r#"{"assets":[]}"#);
    }
    h.respond(&format!("{root}/openOrders"), 200, r#"[{"symbol":"BTCUSDT","orderId":12,"clientOrderId":"maker","price":"100","origQty":"7","executedQty":"2","type":"LIMIT","side":"BUY","status":"PARTIALLY_FILLED","timeInForce":"GTC"}]"#);
    h.respond(
        &format!(
            "{root}/{}",
            if variant == Variant::PortfolioMargin {
                "algo/openAlgoOrders"
            } else {
                "openAlgoOrders"
            }
        ),
        200,
        &match full_close {
            None => "[]".to_owned(),
            Some(close) if variant == Variant::PortfolioMargin => format!(r#"[{{"clientAlgoId":"stop","algoId":42,"algoStatus":"NEW","orderType":"STOP_MARKET","quantity":"{}","price":"0","side":"SELL","triggerPrice":"90","symbol":"BTCUSDT","workingType":"MARK_PRICE","closePosition":{close}}}]"#, if close { "0" } else { "7" }),
            Some(close) => format!(r#"[{{"algoId":42,"clientAlgoId":"stop","algoType":"CONDITIONAL","orderType":"STOP_MARKET","symbol":"BTCUSDT","side":"SELL","quantity":"{}","algoStatus":"NEW","triggerPrice":"90","workingType":"MARK_PRICE","closePosition":{close}}}]"#, if close {"0"} else {"7"}),
        },
    );
    let private = h.socket(socket(variant)).unwrap();
    h.event(Event::WsOpened { socket: private });
    h.answer_open_reads();
    h
}
fn amend(h: &mut Harness, variant: Variant, command: u32, amount: Option<f64>) {
    h.event(Event::Command(Command::AmendOrder {
        command,
        id: id(variant).into(),
        price: Some(101.0),
        amount,
    }));
}
fn ack(filled: u32, status: &str) -> String {
    format!(
        r#"{{"symbol":"BTCUSDT","orderId":12,"clientOrderId":"maker","origQty":"7","executedQty":"{filled}","status":"{status}"}}"#
    )
}
fn fill(h: &mut Harness, variant: Variant, filled: u32, status: &str) {
    h.message(socket(variant), &format!(r#"{{"e":"ORDER_TRADE_UPDATE","T":1000,"E":1000,"o":{{"s":"BTCUSDT","c":"maker","i":12,"S":"BUY","o":"LIMIT","f":"GTC","q":"7","p":"100","x":"TRADE","X":"{status}","l":"1","z":"{filled}","L":"100","t":{filled}}}}}"#));
}
fn quantity(url: &str) -> Option<&str> {
    url.split_once('?')?
        .1
        .split('&')
        .find_map(|field| field.strip_prefix("quantity="))
}

#[test]
fn cancel_ack_and_stream_race_replace_only_unfilled_target_quantity() {
    for variant in LIMIT_CANCEL_REPLACE {
        for (racing_fill, target, expected) in [
            (None, None, "4"),
            (Some(4), None, "3"),
            (Some(4), Some(6.0), "2"),
            (None, Some(9.0), "6"),
        ] {
            let mut h = ready(variant);
            amend(&mut h, variant, 91, target);
            let path = format!("{}/order", root(variant));
            let cancel = h.take(&path);
            assert_eq!(cancel.method, Method::Delete);
            if let Some(filled) = racing_fill {
                fill(&mut h, variant, filled, "PARTIALLY_FILLED");
            }
            h.reply(cancel.id, 200, "", &ack(3, "CANCELED"));
            let replacement = h.take(&path);
            assert_eq!(replacement.method, Method::Post);
            assert_eq!(quantity(&replacement.url), Some(expected), "{variant:?}");
        }
    }
}

#[test]
fn unknown_cancel_after_full_or_partial_fill_never_places_again() {
    for variant in [Variant::UsdM, Variant::PortfolioMargin] {
        for filled in [None, Some(4), Some(7)] {
            let mut h = ready(variant);
            amend(&mut h, variant, 91, None);
            let cancel = h.take(&format!("{}/order", root(variant)));
            if let Some(filled) = filled {
                fill(
                    &mut h,
                    variant,
                    filled,
                    if filled == 7 {
                        "FILLED"
                    } else {
                        "PARTIALLY_FILLED"
                    },
                );
            }
            h.reply(
                cancel.id,
                400,
                "",
                r#"{"code":-2011,"msg":"Unknown order sent."}"#,
            );
            assert!(h.requests.is_empty(), "{variant:?} {filled:?}");
            assert!(h.result(91).unwrap().is_err());
            let order = h.engine.store().order(id(variant)).unwrap();
            assert_eq!(
                order.status,
                if filled == Some(7) {
                    OrderStatus::Closed
                } else {
                    OrderStatus::Open
                }
            );
        }
    }
}

#[test]
fn full_fill_beats_late_cancel_and_reduced_target_cannot_overfill() {
    for variant in LIMIT_CANCEL_REPLACE {
        for (stream, ack_filled, target) in
            [(true, 2, None), (false, 7, None), (false, 3, Some(3.0))]
        {
            let mut h = ready(variant);
            amend(&mut h, variant, 91, target);
            let cancel = h.take(&format!("{}/order", root(variant)));
            if stream {
                fill(&mut h, variant, 7, "FILLED");
            }
            h.reply(
                cancel.id,
                200,
                "",
                &ack(
                    ack_filled,
                    if ack_filled == 7 {
                        "FILLED"
                    } else {
                        "CANCELED"
                    },
                ),
            );
            assert!(h.requests.is_empty(), "{variant:?}");
            assert!(h.result(91).unwrap().is_ok());
            if target.is_none() {
                assert_eq!(
                    h.engine.store().order(id(variant)).unwrap().status,
                    OrderStatus::Closed
                );
            }
        }
    }
}

#[test]
fn malformed_or_mismatched_cancellation_fences_amendment() {
    for variant in [Variant::UsdM, Variant::PortfolioMargin] {
        for body in [
            "{}".to_owned(),
            ack(2, "NEW"),
            ack(2, "CANCELED").replace("BTCUSDT", "ETHUSDT"),
            ack(2, "CANCELED").replace("12", "99"),
            ack(8, "CANCELED"),
        ] {
            let mut h = ready(variant);
            amend(&mut h, variant, 91, None);
            let request = h.take(&format!("{}/order", root(variant)));
            assert_eq!(
                request.method,
                if variant == Variant::UsdM {
                    Method::Put
                } else {
                    Method::Delete
                }
            );
            h.reply(request.id, 200, "", &body);
            if variant == Variant::UsdM {
                // EZ4 (SDK #4113): native USD-M/COIN-M Unknown permits exactly one
                // read-only order GET; USD-M uses GET /fapi/v1/order, never a write.
                let read = h.take("/fapi/v1/order?");
                assert_eq!(read.method, Method::Get);
                assert!(read.url.contains("symbol=BTCUSDT&orderId=12&"));
                assert_eq!(read.timeout_ms, Some(20_000));
                assert!(read.body.is_none());
            }
            assert!(h.only_reconcile_reads(), "{variant:?} {body}");
            assert!(h.result(91).unwrap().is_err(), "{variant:?} {body}");
            assert_eq!(h.failures[0].1.outcome, Some(Outcome::Unknown));
            let order = h.engine.store().order(id(variant)).unwrap();
            assert_eq!(order.status, OrderStatus::Open);
            assert_eq!((order.price, order.amount, order.filled), (100.0, 7.0, 2.0));
            amend(&mut h, variant, 92, None);
            assert!(h.result(92).unwrap().is_err());
            assert!(h.only_reconcile_reads(), "{variant:?} {body}");
        }
    }
}

#[test]
fn duplicate_amendment_does_not_cancel_twice() {
    for variant in [Variant::UsdM, Variant::PortfolioMargin] {
        let mut h = ready(variant);
        amend(&mut h, variant, 91, None);
        amend(&mut h, variant, 92, None);
        assert_eq!(h.requests.len(), 1);
        assert!(h.result(92).unwrap().is_err());
    }
}

fn conditional_path(variant: Variant) -> &'static str {
    if variant == Variant::PortfolioMargin {
        "/papi/v1/um/algo/order"
    } else {
        "/fapi/v1/algoOrder"
    }
}
fn conditional_id(variant: Variant) -> &'static str {
    if variant == Variant::PortfolioMargin {
        "stop"
    } else {
        "42"
    }
}
fn amend_conditional(h: &mut Harness, variant: Variant) {
    h.event(Event::Command(Command::AmendOrder {
        command: 93,
        id: conditional_id(variant).into(),
        price: Some(91.0),
        amount: None,
    }));
}

#[test]
fn conditional_amend_accepts_its_distinct_cancellation_contract_and_preserves_full_close() {
    for variant in [Variant::UsdM, Variant::PortfolioMargin] {
        for full_close in [false, true] {
            let mut h = ready_orders(variant, Some(full_close));
            amend_conditional(&mut h, variant);
            let cancel = h.take(conditional_path(variant));
            assert_eq!(cancel.method, Method::Delete);
            let ack = if variant == Variant::PortfolioMargin {
                r#"{"complete":true}"#
            } else {
                r#"{"algoId":42,"clientAlgoId":"stop","code":"200","msg":"success"}"#
            };
            h.reply(cancel.id, 200, "", ack);
            if variant == Variant::PortfolioMargin {
                h.pm_cancel_proof(42, "stop", "BTCUSDT");
            }
            let replacement = h.take(conditional_path(variant));
            assert_eq!(
                replacement.method,
                Method::Post,
                "{variant:?} full_close={full_close}"
            );
            if full_close {
                assert_eq!(quantity(&replacement.url), None);
                assert!(replacement.url.contains("closePosition=true"));
            } else {
                assert_eq!(quantity(&replacement.url), Some("7"));
            }
        }
    }
}

#[test]
fn malformed_unknown_or_mismatched_conditional_cancellation_never_replaces() {
    for variant in [Variant::UsdM, Variant::PortfolioMargin] {
        let mut bad = vec!["{}", r#"{"code":-2011,"msg":"Unknown order sent."}"#];
        if variant == Variant::PortfolioMargin {
            bad.extend([
                r#"{"symbol":"BTCUSDT","algoId":42,"clientAlgoId":"other","algoStatus":"CANCELED"}"#,
                r#"{"symbol":"BTCUSDT","algoId":42,"clientAlgoId":"stop","algoStatus":"TRIGGERED"}"#,
            ]);
        } else {
            bad.extend([
                r#"{"algoId":99,"code":200,"msg":"success"}"#,
                r#"{"algoId":42,"code":400,"msg":"failure"}"#,
            ]);
        }
        for body in bad {
            let mut h = ready_orders(variant, Some(true));
            amend_conditional(&mut h, variant);
            let cancel = h.take(conditional_path(variant));
            h.reply(cancel.id, 200, "", body);
            assert!(h.only_reconcile_reads(), "{variant:?} {body}");
            assert!(h.result(93).unwrap().is_err(), "{variant:?} {body}");
        }
    }
}

#[test]
fn pm_reused_client_id_is_not_changed_by_an_old_incarnations_cancel_ack() {
    for amend_order in [false, true] {
        for unknown in [false, true] {
            let variant = Variant::PortfolioMargin;
            let mut h = ready(variant);
            if amend_order {
                amend(&mut h, variant, 91, None);
            } else {
                h.event(Event::Command(Command::CancelOrders {
                    command: 91,
                    ids: vec!["maker".into()],
                }));
            }
            let cancel = h.take("/papi/v1/um/order");
            h.message("/pm/ws", r#"{"e":"ORDER_TRADE_UPDATE","o":{"s":"BTCUSDT","c":"maker","i":13,"S":"BUY","o":"LIMIT","f":"GTC","q":"9","p":"101","x":"NEW","X":"NEW","l":"0","z":"0","L":"0","t":0}}"#);
            let before = h.engine.store().order("maker").unwrap().clone();
            let reply = if unknown {
                r#"{"code":-2011,"msg":"Unknown order sent."}"#.to_owned()
            } else {
                ack(3, "CANCELED")
            };
            h.reply(cancel.id, if unknown { 400 } else { 200 }, "", &reply);
            assert_eq!(h.engine.store().order("maker"), Some(&before));
            if unknown && !amend_order {
                h.answer_gone(
                    "/papi/v1/um/order?",
                    "orderId=12&",
                    "BTCUSDT",
                    ("12", "maker"),
                    "CANCELED",
                );
                assert!(h.result(91).unwrap().is_ok(), "{:?}", h.result(91));
                assert_eq!(h.engine.store().order("maker"), Some(&before));
            }
            assert!(h.only_reconcile_reads());
            if amend_order || !unknown {
                assert!(h.result(91).unwrap().is_err());
            }
        }
    }
}

#[test]
fn pm_reused_strategy_id_is_not_changed_by_an_old_cancellation() {
    let variant = Variant::PortfolioMargin;
    for amend_order in [false, true] {
        for unknown in [false, true] {
            let mut h = ready_orders(variant, Some(false));
            if amend_order {
                amend_conditional(&mut h, variant);
            } else {
                h.event(Event::Command(Command::CancelOrders {
                    command: 93,
                    ids: vec!["stop".into()],
                }));
            }
            let cancel = h.take(conditional_path(variant));
            h.message("/pm/ws", r#"{"e":"CONDITIONAL_ORDER_TRADE_UPDATE","fs":"UM","so":{"s":"BTCUSDT","c":"stop","si":43,"S":"SELL","st":"STOP_MARKET","q":"9","p":"0","sp":"89","os":"NEW","R":true,"wt":"MARK_PRICE","ps":"BOTH","cp":false,"i":0}}"#);
            let before = h.engine.store().order("stop").unwrap().clone();
            h.reply(
                cancel.id,
                200,
                "",
                if unknown {
                    r#"{"code":-2011,"msg":"Unknown order sent."}"#
                } else {
                    r#"{"complete":true}"#
                },
            );
            if h.has_request("/papi/v1/um/algo/algoOrder") {
                h.pm_cancel_proof(42, "stop", "BTCUSDT");
            }
            assert_eq!(h.engine.store().order("stop"), Some(&before));
            assert!(h.only_reconcile_reads());
            if amend_order || !unknown {
                assert!(h.result(93).unwrap().is_err());
            }
        }
    }
}

#[test]
fn pm_symbol_cancel_applies_only_to_captured_native_incarnations() {
    let variant = Variant::PortfolioMargin;
    for (reuse_regular, reuse_strategy) in
        [(true, false), (false, true), (true, true), (false, false)]
    {
        for unknown in [false, true] {
            let mut h = ready_orders(variant, Some(false));
            h.event(Event::Command(Command::CancelSymbolOrders {
                command: 94,
                symbol: "BTCUSDT".into(),
            }));
            let regular = h.take("/papi/v1/um/allOpenOrders");
            let strategy = h.take("/papi/v1/um/algo/allOpenOrders");
            if reuse_regular {
                h.message("/pm/ws", r#"{"e":"ORDER_TRADE_UPDATE","o":{"s":"BTCUSDT","c":"maker","i":13,"S":"BUY","o":"LIMIT","f":"GTC","q":"9","p":"101","x":"NEW","X":"NEW","l":"0","z":"0","L":"0","t":0}}"#);
            }
            if reuse_strategy {
                h.message("/pm/ws", r#"{"e":"CONDITIONAL_ORDER_TRADE_UPDATE","fs":"UM","so":{"s":"BTCUSDT","c":"stop","si":43,"S":"SELL","st":"STOP_MARKET","q":"9","p":"0","sp":"89","os":"NEW","R":true,"wt":"MARK_PRICE","ps":"BOTH","cp":false,"i":0}}"#);
            }
            h.message("/pm/ws", r#"{"e":"ORDER_TRADE_UPDATE","o":{"s":"BTCUSDT","c":"new-client","i":99,"S":"BUY","o":"LIMIT","f":"GTC","q":"5","p":"102","x":"NEW","X":"NEW","l":"0","z":"0","L":"0","t":0}}"#);
            let new_regular = h.engine.store().order("maker").unwrap().clone();
            let new_strategy = h.engine.store().order("stop").unwrap().clone();
            let later = h.engine.store().order("new-client").unwrap().clone();
            let reply = if unknown {
                r#"{"code":-2011,"msg":"Unknown order sent."}"#
            } else {
                r#"{"code":200,"msg":"The operation of cancel all open order is done."}"#
            };
            h.reply(regular.id, if unknown { 400 } else { 200 }, "", reply);
            h.reply(strategy.id, if unknown { 400 } else { 200 }, "", reply);
            assert!(h.result(94).unwrap().is_ok());
            for (id, reused, before) in [
                ("maker", reuse_regular, new_regular),
                ("stop", reuse_strategy, new_strategy),
            ] {
                let current = h.engine.store().order(id).unwrap();
                if reused {
                    assert_eq!(current, &before, "{id} unknown={unknown}");
                } else {
                    assert_eq!(current.status, OrderStatus::Canceled);
                }
            }
            assert_eq!(h.engine.store().order("new-client"), Some(&later));
            // A later successful replica must be able to retain the new native rows.
            h.advance(10_000.0);
            let mut regular_rows = vec![
                r#"{"symbol":"BTCUSDT","orderId":99,"clientOrderId":"new-client","price":"102","origQty":"5","executedQty":"0","type":"LIMIT","side":"BUY","status":"NEW"}"#,
            ];
            if reuse_regular {
                regular_rows.push(r#"{"symbol":"BTCUSDT","orderId":13,"clientOrderId":"maker","price":"101","origQty":"9","executedQty":"0","type":"LIMIT","side":"BUY","status":"NEW"}"#);
            }
            h.respond(
                "/papi/v1/um/openOrders",
                200,
                &format!("[{}]", regular_rows.join(",")),
            );
            h.respond("/papi/v1/um/algo/openAlgoOrders", 200, if reuse_strategy {
                r#"[{"clientAlgoId":"stop","algoId":43,"algoStatus":"NEW","orderType":"STOP_MARKET","quantity":"9","price":"0","side":"SELL","triggerPrice":"89","symbol":"BTCUSDT","workingType":"MARK_PRICE"}]"#
            } else {"[]"});
            assert_eq!(
                h.engine.store().orders().len(),
                1 + usize::from(reuse_regular) + usize::from(reuse_strategy)
            );
            assert!(
                h.engine
                    .store()
                    .orders()
                    .iter()
                    .all(|order| order.status == OrderStatus::Open)
            );
        }
    }
}

#[test]
fn pm_cross_symbol_client_reuse_fences_the_captured_native_after_row_removal() {
    for bulk in [false, true] {
        let mut h = ready(Variant::PortfolioMargin);
        let mut markets = h.engine.store().markets().to_vec();
        let mut eth = markets[0].clone();
        eth.id = "ETH/USDT:USDT".into();
        eth.symbol = "ETHUSDT".into();
        eth.base = "ETH".into();
        markets.push(eth);
        h.engine.store_mut().set_markets(markets);
        fill(&mut h, Variant::PortfolioMargin, 7, "FILLED");
        // Seed both refresh keys before the repeated client gains its second
        // symbol key, so iteration order cannot accidentally rescue both cancels.
        let new = |symbol: &str, client: &str, native: u64| {
            format!(
                r#"{{"e":"ORDER_TRADE_UPDATE","o":{{"s":"{symbol}","c":"{client}","i":{native},"S":"BUY","o":"LIMIT","f":"GTC","q":"9","p":"101","x":"NEW","X":"NEW","l":"0","z":"0","L":"0","t":0}}}}"#
            )
        };
        h.message("/pm/ws", &new("BTCUSDT", "refresh", 100));
        h.message("/pm/ws", &new("ETHUSDT", "refresh", 101));
        for (round, symbol, native) in [(0, "ETHUSDT", 13), (1, "BTCUSDT", 14)] {
            h.message("/pm/ws", &new(symbol, "maker", native));
            let command = 95 + round;
            h.event(Event::Command(if bulk {
                Command::CancelSymbolOrders {
                    command,
                    symbol: symbol.into(),
                }
            } else {
                Command::CancelOrders {
                    command,
                    ids: vec!["maker".into()],
                }
            }));
            let cancel = h.take(if bulk {
                "/papi/v1/um/allOpenOrders"
            } else {
                "/papi/v1/um/order"
            });
            let conditional = bulk.then(|| h.take("/papi/v1/um/algo/allOpenOrders"));
            h.advance(10_000.0);
            h.respond("/papi/v1/um/openOrders", 200, "[]");
            h.respond("/papi/v1/um/algo/openAlgoOrders", 200, "[]");
            assert!(h.engine.store().order("maker").is_none());
            let unknown = r#"{"code":-2011,"msg":"Unknown order sent."}"#;
            h.reply(cancel.id, 400, "", unknown);
            if let Some(cancel) = conditional {
                h.reply(cancel.id, 400, "", unknown);
            }
            if !bulk {
                h.answer_gone(
                    "/papi/v1/um/order?",
                    &format!("orderId={native}&"),
                    symbol,
                    (&native.to_string(), "maker"),
                    "CANCELED",
                );
            }
            assert!(h.result(command).unwrap().is_ok());
            h.message("/pm/ws", &new(symbol, "refresh", 102 + u64::from(round)));
            h.advance(10_000.0);
            let stale = format!(
                r#"[{{"symbol":"{symbol}","orderId":{native},"clientOrderId":"maker","price":"101","origQty":"9","executedQty":"0","type":"LIMIT","side":"BUY","status":"NEW"}}]"#
            );
            h.respond("/papi/v1/um/openOrders", 200, &stale);
            h.respond("/papi/v1/um/algo/openAlgoOrders", 200, "[]");
            assert!(
                h.engine.store().order("maker").is_none(),
                "bulk={bulk} {symbol}/{native}: stale replica reopened the canceled native incarnation"
            );
        }
    }
}

#[test]
fn pm_old_symbol_cancel_success_cannot_modify_a_reused_client_row_or_amend_it() {
    for amendment in [false, true] {
        for terminal_first in [false, true] {
            let variant = Variant::PortfolioMargin;
            let mut h = ready(variant);
            if amendment {
                amend(&mut h, variant, 98, None);
            } else {
                h.event(Event::Command(Command::CancelOrders {
                    command: 98,
                    ids: vec!["maker".into()],
                }));
            }
            let cancel = h.take("/papi/v1/um/order");
            h.message("/pm/ws", r#"{"e":"ORDER_TRADE_UPDATE","o":{"s":"ETHUSDT","c":"maker","i":13,"S":"BUY","o":"LIMIT","f":"GTC","q":"9","p":"101","x":"NEW","X":"NEW","l":"0","z":"0","L":"0","t":0}}"#);
            let before = h.engine.store().order("maker").unwrap().clone();
            assert_eq!(before.symbol, "ETHUSDT");
            h.message("/pm/ws", r#"{"e":"ORDER_TRADE_UPDATE","o":{"s":"BTCUSDT","c":"maker","i":12,"S":"BUY","o":"LIMIT","f":"GTC","q":"7","p":"100","x":"NEW","X":"NEW","l":"0","z":"2","L":"0","t":0}}"#);
            assert_eq!(h.engine.store().order("maker"), Some(&before));
            if terminal_first {
                h.message("/pm/ws", r#"{"e":"ORDER_TRADE_UPDATE","o":{"s":"BTCUSDT","c":"maker","i":12,"S":"BUY","o":"LIMIT","f":"GTC","q":"7","p":"100","x":"CANCELED","X":"CANCELED","l":"0","z":"2","L":"0","t":0}}"#);
                assert_eq!(h.engine.store().order("maker"), Some(&before));
            }
            h.reply(cancel.id, 200, "", &ack(3, "CANCELED"));
            assert!(h.result(98).unwrap().is_err());
            assert_eq!(h.engine.store().order("maker"), Some(&before));
            assert!(
                !h.requests
                    .iter()
                    .any(|request| request.method == Method::Post)
            );
            // Late old-symbol execution remains deliverable, but cannot touch ETH.
            fill(&mut h, variant, 4, "PARTIALLY_FILLED");
            assert_eq!(h.engine.store().order("maker"), Some(&before));
            h.advance(10_000.0);
            h.respond("/papi/v1/um/openOrders", 200, r#"[{"symbol":"BTCUSDT","orderId":12,"clientOrderId":"maker","price":"100","origQty":"7","executedQty":"2","type":"LIMIT","side":"BUY","status":"PARTIALLY_FILLED"}]"#);
            h.respond("/papi/v1/um/algo/openAlgoOrders", 200, "[]");
            assert_eq!(
                h.engine.store().order("maker"),
                Some(&before),
                "stale old BTC snapshot displaced new ETH row"
            );
        }
    }
}

#[test]
fn pm_old_symbol_strategy_ack_and_stream_cannot_retire_the_new_symbol_row() {
    for terminal_first in [false, true] {
        let mut h = ready_orders(Variant::PortfolioMargin, Some(false));
        h.event(Event::Command(Command::CancelOrders {
            command: 99,
            ids: vec!["stop".into()],
        }));
        let cancel = h.take(conditional_path(Variant::PortfolioMargin));
        let update = |symbol: &str, native: u64, status: &str| {
            format!(
                r#"{{"e":"CONDITIONAL_ORDER_TRADE_UPDATE","fs":"UM","so":{{"s":"{symbol}","c":"stop","si":{native},"S":"SELL","st":"STOP_MARKET","q":"9","p":"0","sp":"89","os":"{status}","R":true,"wt":"MARK_PRICE","ps":"BOTH","cp":false,"i":0}}}}"#
            )
        };
        h.message("/pm/ws", &update("ETHUSDT", 43, "NEW"));
        let before = h.engine.store().order("stop").unwrap().clone();
        assert_eq!(before.symbol, "ETHUSDT");
        h.message("/pm/ws", &update("BTCUSDT", 42, "NEW"));
        assert_eq!(h.engine.store().order("stop"), Some(&before));
        if terminal_first {
            h.message("/pm/ws", &update("BTCUSDT", 42, "CANCELED"));
            assert_eq!(h.engine.store().order("stop"), Some(&before));
        }
        h.reply(cancel.id, 200, "", r#"{"complete":true}"#);
        h.pm_cancel_proof(42, "stop", "BTCUSDT");
        assert!(h.result(99).unwrap().is_err());
        h.message("/pm/ws", &update("BTCUSDT", 42, "CANCELED"));
        assert_eq!(h.engine.store().order("stop"), Some(&before));
        h.advance(10_000.0);
        h.respond("/papi/v1/um/openOrders", 200, "[]");
        h.respond("/papi/v1/um/algo/openAlgoOrders", 200, r#"[{"symbol":"BTCUSDT","algoId":42,"clientAlgoId":"stop","algoStatus":"NEW","orderType":"STOP_MARKET","quantity":"7","price":"0","side":"SELL","triggerPrice":"90"}]"#);
        assert_eq!(h.engine.store().order("stop"), Some(&before));
        h.message("/pm/ws", &update("ETHUSDT", 43, "NEW"));
        h.advance(10_000.0);
        // The list already out when that event's read fell due predates it, so one more follows.
        for _ in 0..2 {
            h.respond("/papi/v1/um/openOrders", 200, "[]");
            h.respond("/papi/v1/um/algo/openAlgoOrders", 200, r#"[{"symbol":"ETHUSDT","algoId":43,"clientAlgoId":"stop","algoStatus":"NEW","orderType":"STOP_MARKET","quantity":"9","price":"0","side":"SELL","triggerPrice":"89"}]"#);
        }
        assert_eq!(h.engine.store().orders().len(), 1);
        let current = h.engine.store().order("stop").unwrap();
        assert_eq!(
            (current.symbol.as_str(), current.status),
            ("ETHUSDT", OrderStatus::Open)
        );
    }
}

#[test]
fn pm_known_old_snapshot_before_cancel_ack_preserves_new_symbol_but_unseen_native_can_bind() {
    for stale_strategy in [false, true] {
        let mut h = ready_orders(Variant::PortfolioMargin, Some(false));
        h.event(Event::Command(Command::CancelSymbolOrders {
            command: 100,
            symbol: "BTCUSDT".into(),
        }));
        let regular = h.take("/papi/v1/um/allOpenOrders");
        let strategy = h.take("/papi/v1/um/algo/allOpenOrders");
        h.message("/pm/ws", r#"{"e":"ORDER_TRADE_UPDATE","o":{"s":"ETHUSDT","c":"maker","i":13,"S":"BUY","o":"LIMIT","f":"GTC","q":"9","p":"101","x":"NEW","X":"NEW","l":"0","z":"0","L":"0","t":0}}"#);
        h.message("/pm/ws", r#"{"e":"CONDITIONAL_ORDER_TRADE_UPDATE","fs":"UM","so":{"s":"ETHUSDT","c":"stop","si":43,"S":"SELL","st":"STOP_MARKET","q":"9","p":"0","sp":"89","os":"NEW","R":true,"wt":"MARK_PRICE","ps":"BOTH","cp":false,"i":0}}"#);
        let new_regular = h.engine.store().order("maker").unwrap().clone();
        let new_strategy = h.engine.store().order("stop").unwrap().clone();
        assert_eq!(new_regular.symbol, "ETHUSDT");
        assert_eq!(new_strategy.symbol, "ETHUSDT");
        let orders = |native: u64| {
            format!(
                r#"[{{"symbol":"BTCUSDT","orderId":{native},"clientOrderId":"maker","price":"100","origQty":"7","executedQty":"2","type":"LIMIT","side":"BUY","status":"PARTIALLY_FILLED"}}]"#
            )
        };
        let strategies = |native: u64| {
            format!(
                r#"[{{"symbol":"BTCUSDT","algoId":{native},"clientAlgoId":"stop","algoStatus":"NEW","orderType":"STOP_MARKET","quantity":"7","price":"0","side":"SELL","triggerPrice":"90"}}]"#
            )
        };
        h.advance(10_000.0);
        let old_orders = if stale_strategy {
            "[]".to_owned()
        } else {
            orders(12)
        };
        let old_strategies = if stale_strategy {
            strategies(42)
        } else {
            "[]".to_owned()
        };
        h.respond("/papi/v1/um/openOrders", 200, &old_orders);
        h.respond("/papi/v1/um/algo/openAlgoOrders", 200, &old_strategies);
        assert_eq!(h.engine.store().order("maker"), Some(&new_regular));
        assert_eq!(h.engine.store().order("stop"), Some(&new_strategy));
        // A genuinely new native generation can establish the next binding by REST.
        h.message("/pm/ws", "{}");
        h.advance(10_000.0);
        h.respond("/papi/v1/um/openOrders", 200, &orders(14));
        h.respond("/papi/v1/um/algo/openAlgoOrders", 200, &strategies(44));
        for id in ["maker", "stop"] {
            let row = h.engine.store().order(id).unwrap();
            assert_eq!(
                (row.symbol.as_str(), row.status),
                ("BTCUSDT", OrderStatus::Open)
            );
        }
        let before = h.engine.store().orders().to_vec();
        h.reply(regular.id, 200, "", r#"{"code":200,"msg":"success"}"#);
        h.reply(strategy.id, 200, "", r#"{"code":200,"msg":"success"}"#);
        assert_eq!(h.engine.store().orders(), before);
        // Both account polls retain their original clocks. The ACK is now
        // exactly at the immutable HTTP deadline, so it cannot reopen the
        // command or change the newer native incarnations.
        assert!(h.result(100).unwrap().is_err());
        assert_eq!(
            h.failures
                .iter()
                .find(|(id, _)| *id == 100)
                .unwrap()
                .1
                .outcome,
            Some(safe_cex_engine::Outcome::Unknown)
        );
    }
}

#[test]
fn usdm_stale_open_orders_snapshot_cannot_reopen_an_acked_cancel() {
    let variant = Variant::UsdM;
    let open = r#"[{"symbol":"BTCUSDT","orderId":12,"clientOrderId":"maker","price":"100","origQty":"7","executedQty":"2","type":"LIMIT","side":"BUY","status":"PARTIALLY_FILLED","timeInForce":"GTC"}]"#;
    let mut h = ready(variant);
    let refresh = r#"{"e":"ORDER_TRADE_UPDATE","o":{"s":"BTCUSDT","c":"other","i":99,"S":"BUY","o":"LIMIT","f":"GTC","q":"1","p":"90","x":"NEW","X":"NEW","l":"0","z":"0","L":"0","t":0}}"#;
    h.message(socket(variant), refresh);
    h.advance(10_000.0);
    let in_flight = h.take("/fapi/v1/openOrders");
    h.event(Event::Command(Command::CancelOrders {
        command: 97,
        ids: vec!["12".into()],
    }));
    let cancel = h.take("/fapi/v1/order");
    assert_eq!(cancel.method, Method::Delete);
    h.reply(cancel.id, 200, "", &ack(2, "CANCELED"));
    assert!(h.result(97).unwrap().is_ok());
    assert_eq!(
        h.engine.store().order("12").unwrap().status,
        OrderStatus::Canceled
    );
    h.reply(in_flight.id, 200, "", open);
    h.respond("/fapi/v1/openAlgoOrders", 200, "[]");
    assert_eq!(
        h.engine.store().order("12").unwrap().status,
        OrderStatus::Canceled,
        "in-flight snapshot reopened the canceled order"
    );
    h.message(socket(variant), refresh);
    h.advance(10_000.0);
    h.respond("/fapi/v1/openOrders", 200, open);
    h.respond("/fapi/v1/openAlgoOrders", 200, "[]");
    assert_eq!(
        h.engine.store().order("12").unwrap().status,
        OrderStatus::Canceled,
        "post-ack snapshot reopened the canceled order"
    );
}

#[test]
fn stop_limit_orders_from_the_binance_ui_refuse_amend_instead_of_becoming_stop_market() {
    // Each new trigger stays on its own side of the price, so only the venue rule decides.
    for (native, stop, moved) in [
        ("STOP", "96", 95.0),
        ("TAKE_PROFIT", "104", 105.0),
        ("STOP_MARKET", "96", 95.0),
    ] {
        let mut h = ready(Variant::UsdM);
        h.message(socket(Variant::UsdM), &format!(r#"{{"e":"ORDER_TRADE_UPDATE","T":1000,"E":1000,"o":{{"s":"BTCUSDT","c":"ui","i":77,"S":"SELL","o":"{native}","ot":"{native}","f":"GTC","q":"1","p":"95","sp":"{stop}","x":"NEW","X":"NEW","l":"0","z":"0","L":"0","t":0}}}}"#));
        assert!(h.engine.store().order("77").is_some(), "{native}");
        let before = h.requests.len();
        h.event(Event::Command(Command::AmendOrder {
            command: 31,
            id: "77".into(),
            price: Some(moved),
            amount: None,
        }));
        let refused = h.failures.iter().any(|(command, error)| {
            *command == 31 && error.kind == Some(safe_cex_engine::ErrorKind::Unsupported)
        });
        if native == "STOP_MARKET" {
            assert!(!refused, "market stops still amend");
        } else {
            assert!(refused, "{native}");
            assert_eq!(h.requests.len(), before, "no write for {native}");
        }
    }
}

const OPEN_ORDER: &str = r#"{"symbol":"BTCUSDT","orderId":12,"clientOrderId":"maker","price":"100","origQty":"7","executedQty":"2","type":"LIMIT","side":"BUY","status":"PARTIALLY_FILLED","timeInForce":"GTC"}"#;
const NEW_ORDER: &str = r#"{"symbol":"BTCUSDT","orderId":13,"clientOrderId":"other","price":"100","origQty":"1","executedQty":"0","type":"LIMIT","side":"BUY","status":"NEW","timeInForce":"GTC"}"#;

fn cancel_answered_unknown(h: &mut Harness) {
    h.event(Event::Command(Command::CancelOrders {
        command: 91,
        ids: vec!["12".into()],
    }));
    let cancel = h.take("/fapi/v1/order");
    h.reply(
        cancel.id,
        400,
        "",
        r#"{"code":-2011,"msg":"Unknown order sent."}"#,
    );
    assert_eq!(
        h.engine.store().order("12").unwrap().status,
        OrderStatus::Canceled
    );
}

fn snapshot_after_debounce(h: &mut Harness, rows: &str) {
    h.advance(10_000.0);
    h.respond("/fapi/v1/openOrders", 200, &format!("[{rows}]"));
    h.respond("/fapi/v1/openAlgoOrders", 200, "[]");
}

// (6) -2011 is no proof: a row that stays listed is live, and must not block new orders.
#[test]
fn a_live_order_answered_unknown_stops_poisoning_snapshots() {
    let mut h = ready(Variant::UsdM);
    cancel_answered_unknown(&mut h);
    let rows = format!("{OPEN_ORDER},{NEW_ORDER}");
    snapshot_after_debounce(&mut h, &rows);
    assert!(h.engine.store().order("13").is_none(), "one read may lag");
    snapshot_after_debounce(&mut h, &rows);
    assert_eq!(
        h.engine.store().order("12").unwrap().status,
        OrderStatus::Open
    );
    assert!(h.engine.store().order("13").is_some());
}

#[test]
fn an_order_really_gone_after_unknown_stays_gone() {
    let mut h = ready(Variant::UsdM);
    cancel_answered_unknown(&mut h);
    snapshot_after_debounce(&mut h, NEW_ORDER);
    assert_ne!(
        h.engine.store().order("12").map(|o| o.status),
        Some(OrderStatus::Open)
    );
    assert!(h.engine.store().order("13").is_some());
}

// (7) One failed read must not leave a hedge account sending positionSide=BOTH.
#[test]
fn a_failed_position_mode_read_is_read_again() {
    let mut h = ready_reads(
        Variant::UsdM,
        None,
        (200, "[]"),
        (500, r#"{"code":-1000,"msg":"busy"}"#),
    );
    assert!(!h.engine.store().hedged());
    for _ in 0..7 {
        h.advance(3_000.0);
    }
    h.respond(
        "/fapi/v1/positionSide/dual",
        200,
        r#"{"dualSidePosition":true}"#,
    );
    assert!(h.engine.store().hedged());
}

// (9) Until the brackets read, the market's maximum is a placeholder 1x.
#[test]
fn leverage_waits_for_a_failed_bracket_read_rather_than_clamping_to_1x() {
    let mut h = ready_reads(
        Variant::UsdM,
        None,
        (500, r#"{"code":-1000,"msg":"busy"}"#),
        (200, r#"{"dualSidePosition":false}"#),
    );
    let set = |h: &mut Harness, command| {
        h.event(Event::Command(Command::SetLeverage {
            command,
            symbol: "BTCUSDT".into(),
            leverage: 20.0,
            side: None,
        }));
    };
    set(&mut h, 95);
    assert!(!h.has_request("/fapi/v1/leverage?"), "{:?}", h.paths());
    assert!(h.result(95).unwrap().is_err());
    for _ in 0..7 {
        h.advance(3_000.0);
    }
    h.respond(
        "/fapi/v1/leverageBracket",
        200,
        r#"[{"symbol":"BTCUSDT","brackets":[{"bracket":1,"initialLeverage":125,"notionalCap":50000}]}]"#,
    );
    set(&mut h, 96);
    let request = h.take("/fapi/v1/leverage");
    assert!(request.url.contains("leverage=20"), "{}", request.url);
}

// (10) Binance may report R=false on a hedge close; the row's own side decides.
#[test]
fn amending_a_hedge_close_keeps_its_native_position_side() {
    // USD-M modifies the row in place, so its side never changes.
    let mut h = ready(Variant::UsdM);
    h.engine.store_mut().set_hedged(true);
    h.message(
        "/private/ws",
        r#"{"e":"ORDER_TRADE_UPDATE","T":1000,"E":1000,"o":{"s":"BTCUSDT","c":"close","i":44,"S":"SELL","o":"LIMIT","f":"GTC","q":"7","p":"100","x":"NEW","X":"NEW","l":"0","z":"0","L":"0","R":false,"ps":"LONG"}}"#,
    );
    assert!(!h.engine.store().order("44").unwrap().reduce_only);
    h.event(Event::Command(Command::AmendOrder {
        command: 91,
        id: "44".into(),
        price: Some(101.0),
        amount: None,
    }));
    let modify = h.take("/fapi/v1/order");
    assert_eq!(modify.method, Method::Put);
    assert!(modify.url.contains("orderId=44&"), "{}", modify.url);
    assert!(modify.url.contains("side=SELL&"), "{}", modify.url);
    assert!(!modify.url.contains("positionSide"), "{}", modify.url);
    assert!(!modify.url.contains("reduceOnly"), "{}", modify.url);

    // PM still cancels and replaces: the replacement keeps the row's own side.
    let mut h = ready(Variant::PortfolioMargin);
    h.engine.store_mut().set_hedged(true);
    h.message(
        "/pm/ws",
        r#"{"e":"ORDER_TRADE_UPDATE","T":1000,"E":1000,"o":{"s":"BTCUSDT","c":"close","i":44,"S":"SELL","o":"LIMIT","f":"GTC","q":"7","p":"100","x":"NEW","X":"NEW","l":"0","z":"0","L":"0","R":false,"ps":"LONG"}}"#,
    );
    assert!(!h.engine.store().order("close").unwrap().reduce_only);
    h.event(Event::Command(Command::AmendOrder {
        command: 91,
        id: "close".into(),
        price: Some(101.0),
        amount: None,
    }));
    let cancel = h.take("/papi/v1/um/order");
    assert_eq!(cancel.method, Method::Delete);
    h.reply(
        cancel.id,
        200,
        "",
        r#"{"symbol":"BTCUSDT","orderId":44,"clientOrderId":"close","origQty":"7","executedQty":"0","status":"CANCELED"}"#,
    );
    let replacement = h.take("/papi/v1/um/order");
    assert_eq!(replacement.method, Method::Post);
    assert!(
        replacement.url.contains("positionSide=LONG"),
        "{}",
        replacement.url
    );
}

fn order_of(amount: f64) -> safe_cex_engine::model::PlaceOrderOpts {
    serde_json::from_value(serde_json::json!({
        "symbol": "BTCUSDT", "type": "market", "side": "buy", "amount": amount
    }))
    .unwrap()
}

#[test]
// TS: packages/safe-cex/src/__tests__/reference/binance/binance.exchange.ts:1830-1844.
// The legacy rounding sent 10.6 for this order of 10.5; the lots now add up to it (TEAL-1400).
fn a_quantity_rounding_to_zero_is_refused_and_a_split_adds_up() {
    let mut h = ready(Variant::UsdM);
    let mut markets = h.engine.store().markets().to_vec();
    let at = markets.iter().position(|m| m.symbol == "BTCUSDT").unwrap();
    markets[at].precision.amount = 0.1;
    markets[at].limits.amount.min = 0.1;
    markets[at].limits.amount.max = 4.0;
    h.engine.store_mut().set_markets(markets);
    h.requests.clear();

    h.event(Event::Command(Command::PlaceOrders {
        command: 70,
        orders: vec![order_of(0.01)],
    }));
    assert!(
        !h.requests.iter().any(|r| r.method == Method::Post),
        "{:?}",
        h.requests
    );

    h.event(Event::Command(Command::PlaceOrders {
        command: 71,
        orders: vec![order_of(10.5)],
    }));
    let mut sizes = Vec::new();
    for _ in 0..6 {
        let Some(at) = h.requests.iter().position(|r| r.method == Method::Post) else {
            break;
        };
        let r = h.requests.remove(at);
        let text = format!("{} {}", r.url, r.body.clone().unwrap_or_default())
            .replace("%22", "")
            .replace("%3A", ":");
        for rest in text.split("quantity").skip(1) {
            let digits = rest.trim_start_matches(|c: char| !c.is_ascii_digit());
            let end = digits
                .find(|c: char| !c.is_ascii_digit() && c != '.')
                .unwrap_or(digits.len());
            sizes.push(digits[..end].to_owned());
        }
        h.reply(
            r.id,
            200,
            "",
            r#"[{"orderId":1},{"orderId":2},{"orderId":3},{"orderId":4}]"#,
        );
    }
    assert_eq!(sizes, ["2.7", "2.7", "2.6", "2.5"]);
    assert_eq!(
        sizes
            .iter()
            .map(|value| value.parse::<f64>().unwrap() * 10.0)
            .sum::<f64>()
            / 10.0,
        10.5
    );
    assert!(h.result(71).unwrap().is_ok());
}

#[test]
fn an_amend_below_the_value_minimum_is_refused_before_the_cancel() {
    // PM still cancels before replacing; USD-M modifies, and Binance keeps a refused modify.
    let mut h = ready(Variant::PortfolioMargin);
    let mut order = h.engine.store().order("maker").unwrap().clone();
    order.reduce_only = false;
    // Worth 0.10 at the new price.
    (order.amount, order.remaining, order.filled) = (1.0, 1.0, 0.0);
    h.engine.store_mut().upsert_order(order);
    h.requests.clear();
    h.event(Event::Command(Command::AmendOrder {
        command: 80,
        id: "maker".into(),
        price: Some(0.1),
        amount: None,
    }));
    assert!(
        !h.requests.iter().any(|r| r.method == Method::Delete),
        "{:?}",
        h.requests
    );
    assert!(
        format!("{:?}", h.done).contains("the order is unchanged"),
        "{:?}",
        h.done
    );
}

#[test]
fn an_already_gone_amend_reports_plain_words_without_a_replacement() {
    for variant in LIMIT_CANCEL_REPLACE {
        let mut h = ready(variant);
        amend(&mut h, variant, 91, None);
        let cancel = h.take(&format!("{}/order", root(variant)));
        h.reply(
            cancel.id,
            400,
            "",
            r#"{"code":-2011,"msg":"Unknown order sent."}"#,
        );
        assert!(h.only_reconcile_reads());
        assert_eq!(
            h.result(91).unwrap().as_ref().unwrap_err(),
            "Binance order was already filled or cancelled; check Open Orders"
        );
        assert_eq!(h.failures[0].1.venue_code.as_deref(), Some("-2011"));
        // An expected refusal (TEALSTREET-NEXT-ENQ): reported with its closed cause.
        assert_eq!(
            h.failures[0].1.outcome,
            Some(safe_cex_engine::Outcome::Rejected)
        );
        assert_eq!(
            h.failures[0].1.cause_code,
            Some(safe_cex_engine::error::ErrorCause::OrderGone)
        );
        assert_eq!(
            h.engine.store().order(id(variant)).unwrap().status,
            OrderStatus::Open
        );
    }
}

/// The limit drag where cancel-replace remains (PM): the cancel lands, the
/// replacement is refused, and the words say the order is gone.
#[test]
fn a_pm_limit_whose_replacement_is_refused_says_the_order_is_gone() {
    let mut h = ready(Variant::PortfolioMargin);
    amend(&mut h, Variant::PortfolioMargin, 12, None);
    let cancel = h.take("/papi/v1/um/order");
    assert_eq!(cancel.method, Method::Delete);
    h.reply(cancel.id, 200, "", &ack(2, "CANCELED"));
    let replacement = h.take("/papi/v1/um/order");
    assert_eq!(replacement.method, Method::Post);
    h.reply(
        replacement.id,
        400,
        "",
        r#"{"code":-2019,"msg":"Margin is insufficient."}"#,
    );
    let [(12, error)] = h.failures.as_slice() else {
        panic!("{:?}", h.failures);
    };
    assert_eq!(
        error.message,
        "Your BTCUSDT order was cancelled and its replacement was declined: Margin is insufficient."
    );
    assert_eq!(error.outcome, None, "the cancel already took effect");
}

fn cancel_named(h: &mut Harness, command: u32, id: &str, own_orders: bool) {
    h.event(Event::Command(Command::CancelOrdersWithSymbols {
        command,
        orders: vec![safe_cex_engine::model::CancelOrderRef {
            id: id.into(),
            symbol: "BTCUSDT".into(),
        }],
        own_orders,
    }));
}

/// An algo's own order the store holds no row of is cancelled by its named symbol
/// (AGT-394): by Binance's order id on USD-M, by our client id on PM. Its ack proves
/// the cancel, -2011 needs the order's own row (TEAL-1262), and no row is invented either way.
#[test]
fn an_own_order_never_listed_is_cancelled_by_its_named_symbol() {
    for (variant, id, named) in [
        (Variant::UsdM, "31", "orderId=31"),
        (Variant::PortfolioMargin, "ghost", "origClientOrderId=ghost"),
    ] {
        for unknown in [false, true] {
            let mut h = ready(variant);
            cancel_named(&mut h, 120, id, true);
            let cancel = h.take(&format!("{}/order", root(variant)));
            assert_eq!(cancel.method, Method::Delete, "{variant:?}");
            assert!(cancel.url.contains("symbol=BTCUSDT"), "{}", cancel.url);
            assert!(cancel.url.contains(named), "{variant:?}: {}", cancel.url);
            if unknown {
                h.reply(
                    cancel.id,
                    400,
                    "",
                    r#"{"code":-2011,"msg":"Unknown order sent."}"#,
                );
            } else {
                h.reply(cancel.id, 200, "", &format!(r#"{{"symbol":"BTCUSDT","orderId":31,"clientOrderId":"cancel-request","origClientOrderId":"{id}","origQty":"7","executedQty":"0","status":"CANCELED"}}"#));
            }
            // A USD-M stand-in carries no client ID, so Binance's row shows whether
            // it was a linked bracket entry (TEAL-19); a plain one ends there.
            if variant == Variant::UsdM {
                let read = h.take("/fapi/v1/order");
                assert_eq!(read.method, Method::Get, "{}", read.url);
                h.reply(read.id, 200, "", r#"{"orderId":31,"symbol":"BTCUSDT","status":"CANCELED","clientOrderId":"chaser-31","executedQty":"0","side":"BUY","positionSide":"BOTH","time":1}"#);
            } else if unknown {
                h.answer_gone(
                    "/papi/v1/um/order?",
                    named,
                    "BTCUSDT",
                    ("31", id),
                    "CANCELED",
                );
            }
            assert!(
                h.result(120).unwrap().is_ok(),
                "{variant:?} unknown={unknown}: {:?}",
                h.result(120)
            );
            assert!(h.engine.store().order(id).is_none(), "{variant:?}");
        }
    }
}

/// Only an algo naming its own order proves the symbol (TEAL-23): from any other
/// caller a rowless id is refused before sending, and a listed row still goes by it.
#[test]
fn another_callers_named_cancel_needs_the_row() {
    for variant in [Variant::UsdM, Variant::PortfolioMargin] {
        let mut h = ready(variant);
        cancel_named(
            &mut h,
            121,
            if variant == Variant::UsdM {
                "31"
            } else {
                "ghost"
            },
            false,
        );
        assert!(
            !h.has_request(&format!("{}/order", root(variant))),
            "{variant:?}"
        );
        assert!(h.result(121).unwrap().is_err(), "{variant:?}");
        cancel_named(&mut h, 122, id(variant), false);
        let cancel = h.take(&format!("{}/order", root(variant)));
        h.reply(cancel.id, 200, "", &ack(2, "CANCELED"));
        assert!(
            h.result(122).unwrap().is_ok(),
            "{variant:?}: {:?}",
            h.result(122)
        );
    }
}

/// TEAL-1165: both sizes round to 0, which Binance's plan reads as `closePosition=true`.
#[test]
fn a_tiny_or_negative_stop_is_refused_and_never_covers_the_position() {
    for variant in [Variant::UsdM, Variant::PortfolioMargin] {
        let stop = |amount: f64| {
            format!(
                r#"{{"symbol":"BTCUSDT","type":"stop_market","side":"sell","amount":{amount},"price":80,"reduceOnly":true}}"#
            )
        };
        let limit = r#"{"symbol":"BTCUSDT","type":"limit","side":"buy","amount":0.2,"price":90}"#;
        let place = |orders: &str| {
            let mut h = ready(variant);
            h.requests.clear();
            h.event(Event::Command(Command::PlaceOrders {
                command: 77,
                orders: serde_json::from_str(orders).unwrap(),
            }));
            h
        };
        for (orders, reason) in [
            (
                format!("[{limit},{}]", stop(0.0001)),
                "Order size 0.0001 BTC is below Binance's smallest order step of 0.001 BTC.",
            ),
            (
                format!("[{}]", stop(-0.0001)),
                "Order size -0.0001 for BTCUSDT is not a valid size.",
            ),
        ] {
            let h = place(&orders);
            assert!(h.requests.is_empty(), "{variant:?}: {:?}", h.requests);
            let error = h.result(77).expect("refused").clone().unwrap_err();
            assert!(error.contains(reason), "{variant:?}: {error}");
        }
        let mut h = place(&format!("[{}]", stop(0.0)));
        let whole = h.take(conditional_path(variant));
        assert!(whole.url.contains("closePosition=true"), "{}", whole.url);
    }
}

/// PM is never cancelled first: Binance refuses the second whole-position stop and keeps the old one.
#[test]
fn a_pm_second_whole_stop_names_the_one_still_in_force() {
    let variant = Variant::PortfolioMargin;
    let mut h = ready_orders(variant, Some(true));
    let mut order: safe_cex_engine::model::PlaceOrderOpts = serde_json::from_value(
        serde_json::json!({"symbol":"BTCUSDT","type":"limit","side":"buy","amount":0.0,"price":95.0}),
    )
    .unwrap();
    order.kind = safe_cex_engine::model::OrderType::StopLoss;
    order.side = safe_cex_engine::model::OrderSide::Sell;
    order.close = Some(true);
    h.event(Event::Command(Command::PlaceOrders {
        command: 12,
        orders: vec![order],
    }));
    let placed = h.take("/papi/v1/um/algo/order");
    assert_eq!(placed.method, Method::Post);
    h.reply(
        placed.id,
        400,
        "",
        r#"{"code":-4130,"msg":"An open stop or take profit order with GTE and closePosition in the direction is existing."}"#,
    );
    let [(12, error)] = h.failures.as_slice() else {
        panic!("{:?}", h.failures);
    };
    assert_eq!(
        error.message,
        "Your old BTCUSDT stop at 90 is still there: Binance allows one stop for the whole position. Move the old one, or cancel it first."
    );
    assert_eq!(error.outcome, Some(safe_cex_engine::Outcome::Rejected));
    assert_eq!(error.venue_code.as_deref(), Some("-4130"));
}

/// TEAL-1370: one-way mode takes `reduceOnly`; hedge mode refuses it and names the held side.
#[test]
fn a_close_order_reduces_in_both_position_modes() {
    for hedged in [false, true] {
        for (kind, side, held) in [
            ("limit", "sell", "LONG"),
            ("limit", "buy", "SHORT"),
            ("market", "sell", "LONG"),
            ("market", "buy", "SHORT"),
        ] {
            let mut h = ready(Variant::UsdM);
            h.engine.store_mut().set_hedged(hedged);
            let order = serde_json::from_value(serde_json::json!({
                "symbol":"BTCUSDT","type":kind,"side":side,"amount":0.01,"price":50000.0,"close":true
            }))
            .unwrap();
            h.event(Event::Command(Command::PlaceOrders {
                command: 12,
                orders: vec![order],
            }));
            let url = h.take("/fapi/v1/order").url;
            let wanted = format!("positionSide={held}");
            assert_eq!(url.contains(&wanted), hedged, "{kind} {side}: {url}");
            assert_eq!(
                url.contains("reduceOnly=true"),
                !hedged,
                "{kind} {side}: {url}"
            );
        }
    }
}
