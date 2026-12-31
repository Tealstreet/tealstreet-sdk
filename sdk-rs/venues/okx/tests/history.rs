#![allow(dead_code)]
mod support;

use crate::support::FixtureOptions as Options;
use crate::support::*;
use safe_cex_engine::{Action, Command, Engine, Event, Notice, Query};
use safe_cex_venue_okx::Okx;
use serde::Deserialize;

// OKX v5 documented schemas: fills, orders-history, account bills and market trades.
// https://www.okx.com/docs-v5/en/
fn query(e: &mut Engine<Okx>, query: Query) -> Action {
    e.handle(
        1_710_000_000_000.0,
        Event::Command(Command::Query {
            command: 991,
            query,
        }),
    );
    prepared(e, 1_710_000_000_000.)
        .into_iter()
        .find(|a| matches!(a, Action::Http(_)))
        .unwrap()
}
fn reply(e: &mut Engine<Okx>, action: &Action, body: &str, offset: f64) {
    support::reply(e, action, body, 1_710_000_000_000. + offset);
}
fn result(e: &mut Engine<Okx>) -> String {
    actions(e)
        .into_iter()
        .find_map(|a| match a {
            Action::Notice(Notice::CommandDone {
                command: 991,
                result,
            }) => Some(result),
            _ => None,
        })
        .expect("completed query")
}
fn owned_incomplete(out: &[Action]) {
    let (index, event) = out
        .iter()
        .enumerate()
        .find_map(|(i, action)| match action {
            Action::Notice(Notice::Event(event))
                if event.code == safe_cex_engine::log::code::HISTORY_INCOMPLETE =>
            {
                Some((i, event))
            }
            _ => None,
        })
        .expect("owned semantic history warning");
    assert_eq!(event.level, safe_cex_engine::Level::Warn);
    assert_eq!(
        event.fields[..1],
        [("command", safe_cex_engine::Value::Num(991.0))]
    );
    assert_eq!(event.fields[1].0, "reason");
    let done = out
        .iter()
        .position(|a| matches!(a, Action::Notice(Notice::CommandDone { command: 991, .. })))
        .unwrap();
    assert!(index < done);
}
fn url(request: &Action) -> &str {
    let Action::Http(request) = request else {
        panic!("expected HTTP")
    };
    &request.url
}
fn fills() -> Query {
    Query::Fills {
        symbol: Some("BTCUSDT".into()),
        order_id: Some("123".into()),
        from_ms: Some(1_709_000_000_000.0),
        to_ms: Some(1_711_000_000_000.0),
        limit: Some(5),
    }
}
const FILL: &str = r#"{"instId":"BTC-USDT-SWAP","tradeId":"200","billId":"900","ordId":"123","side":"buy","fillPx":"40000","fillSz":"2","fillTime":"1710000000123","fee":"-0.4","feeCcy":"USDT","fillPnl":"3","execType":"M","posSide":"long"}"#;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Execution {
    id: String,
    timestamp: f64,
    symbol: String,
    order_id: String,
    price: f64,
    qty: f64,
    commission: f64,
    commission_asset: String,
    realized_pnl: f64,
    maker: bool,
    position_side: String,
}

#[test]
fn fills_preserve_signed_fee_costs_and_maker_rebates() {
    // OKX v5: fee/fillFee is negative for a charge and positive for a rebate.
    // Canonical commission uses the opposite, cost-positive convention.
    for (fee, fill_fee, cost) in [
        (Some("0.4"), None, -0.4),
        (Some("-0.4"), None, 0.4),
        (Some("0"), None, 0.0),
        (None, None, 0.0),
        (Some(""), None, 0.0),
        (None, Some("0.4"), -0.4),
        (None, Some("-0.4"), 0.4),
        (Some(""), Some("0.4"), -0.4),
        (Some("-0.4"), Some("0.8"), 0.4),
    ] {
        for archived in [false, true] {
            let mut row: serde_json::Value = serde_json::from_str(FILL).unwrap();
            row.as_object_mut().unwrap().remove("fee");
            if let Some(fee) = fee {
                row["fee"] = fee.into();
            }
            if let Some(fill_fee) = fill_fee {
                row["fillFee"] = fill_fee.into();
            }
            let body = envelope(&row.to_string());
            let empty = envelope("");
            let mut e = trading_engine();
            let recent = query(&mut e, fills());
            reply(&mut e, &recent, if archived { &empty } else { &body }, 10.0);
            let archive = prepared(&mut e, 1_710_000_000_010.)
                .into_iter()
                .find(|a| matches!(a, Action::Http(_)))
                .unwrap();
            reply(
                &mut e,
                &archive,
                if archived { &body } else { &empty },
                11.0,
            );
            let rows: Vec<Execution> = serde_json::from_str(&result(&mut e)).unwrap();
            assert_eq!(rows.len(), 1);
            assert_eq!(
                rows[0].commission, cost,
                "fee={fee:?}, fillFee={fill_fee:?}, archived={archived}"
            );
            assert_eq!(rows[0].commission_asset, "USDT");
            assert_eq!(rows[0].realized_pnl, 3.0);
            assert!(rows[0].maker);
        }
    }
}

#[test]
fn fills_fallback_deduplicates_trade_identity_and_converts_contracts() {
    let mut e = trading_engine();
    let a = query(&mut e, fills());
    assert!(url(&a).contains("/trade/fills?instType=SWAP&instId=BTC-USDT-SWAP&ordId=123&begin=1709000000000&end=1711000000000&limit=5"));
    reply(&mut e, &a, &envelope(FILL), 10.0);
    let a = prepared(&mut e, 1_710_000_000_010.)
        .into_iter()
        .find(|a| matches!(a, Action::Http(_)))
        .unwrap();
    assert!(url(&a).contains("/trade/fills-history?"));
    let other = FILL.replace("\"200\"", "\"201\"");
    // The fee and fill bills of trade 200 remain a single execution.
    reply(&mut e, &a, &envelope(&format!("{FILL},{other}")), 11.0);
    let rows: Vec<Execution> = serde_json::from_str(&result(&mut e)).unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].id, "200");
    assert_eq!(rows[1].id, "201");
    assert_eq!(rows[0].timestamp, 1_710_000_000.123);
    assert_eq!(rows[0].qty, 0.02);
    assert_eq!(rows[0].commission, 0.4);
    assert_eq!(rows[0].realized_pnl, 3.0);
    assert_eq!(rows[0].commission_asset, "USDT");
    assert_eq!(rows[0].symbol, "BTCUSDT");
    assert_eq!(rows[0].order_id, "123");
    assert_eq!(rows[0].position_side, "long");
    assert!(rows[0].maker);
}

#[test]
fn fills_bounds_and_order_filter_apply_to_history_response() {
    let mut e = trading_engine();
    let a = query(&mut e, fills());
    reply(&mut e, &a, &envelope(""), 10.0);
    let a = prepared(&mut e, 1_710_000_000_010.)
        .into_iter()
        .find(|a| matches!(a, Action::Http(_)))
        .unwrap();
    let wrong_order = FILL.replace("\"123\"", "\"999\"");
    let old = FILL.replace("1710000000123", "1708000000000");
    reply(&mut e, &a, &envelope(&format!("{wrong_order},{old}")), 11.0);
    assert_eq!(result(&mut e), "[]");
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct HistoricalOrder {
    id: String,
    symbol: String,
    side: String,
    #[serde(rename = "type")]
    kind: String,
    status: String,
    amount: f64,
    filled: f64,
    reduce_only: bool,
    position_side: String,
    created_time: f64,
    price: Option<f64>,
    average_price: Option<f64>,
}
fn orders(limit: Option<u32>) -> Query {
    Query::OrderHistory {
        symbol: Some("BTCUSDT".into()),
        from_ms: None,
        to_ms: None,
        limit,
    }
}
fn order(id: &str) -> String {
    format!(
        r#"{{"instId":"BTC-USDT-SWAP","ordId":"{id}","side":"sell","ordType":"post_only","state":"mmp_canceled","sz":"3","accFillSz":"1.5","px":"41000","avgPx":"","reduceOnly":"true","posSide":"net","cTime":"1710000000123","uTime":"1710000000200"}}"#
    )
}
#[test]
fn history_preserves_canceled_orders_and_native_contract_conversion() {
    let mut e = trading_engine();
    let a = query(&mut e, orders(None));
    assert!(url(&a).contains("/trade/orders-history?instType=SWAP&instId=BTC-USDT-SWAP&limit=100"));
    reply(&mut e, &a, &envelope(&order("999")), 10.0);
    let rows: Vec<HistoricalOrder> = serde_json::from_str(&result(&mut e)).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].status, "canceled");
    assert_eq!(rows[0].kind, "limit");
    assert_eq!(rows[0].amount, 0.03);
    assert_eq!(rows[0].filled, 0.015);
    assert_eq!(rows[0].created_time, 1_710_000_000_123.0);
    assert_eq!(rows[0].position_side, "both");
    assert_eq!(rows[0].price, Some(41000.0));
    assert_eq!(rows[0].average_price, None);
    assert!(rows[0].reduce_only);
}

#[test]
fn unknown_historical_order_market_prevents_complete_coverage() {
    const NOW: f64 = 1_710_000_000_000.0;
    for (symbol, from_ms, include_known, incomplete) in [
        (None, None, true, true),
        (None, None, false, true),
        (None, Some(NOW), true, false),
        (Some("BTCUSDT"), None, true, false),
    ] {
        let mut e = trading_engine();
        e.set_log_level(safe_cex_engine::Level::Error);
        let request = query(
            &mut e,
            Query::OrderHistory {
                symbol: symbol.map(str::to_owned),
                from_ms,
                to_ms: None,
                limit: None,
            },
        );
        // A valid historical order can outlive its instrument's current catalogue row.
        let delisted = order("998")
            .replace("BTC-USDT-SWAP", "DELISTED-USDT-SWAP")
            .replace("1710000000123", "1709999999000");
        let body = if include_known {
            format!("{},{delisted}", order("999"))
        } else {
            delisted
        };
        reply(&mut e, &request, &envelope(&body), 10.0);
        let out = actions(&mut e);
        let result = out
            .iter()
            .find_map(|a| match a {
                Action::Notice(Notice::CommandDone {
                    command: 991,
                    result,
                }) => Some(result),
                _ => None,
            })
            .expect("available mapped rows still complete their command");
        let rows: Vec<HistoricalOrder> = serde_json::from_str(result).unwrap();
        assert_eq!(rows.len(), usize::from(include_known));
        if include_known {
            assert_eq!(rows[0].id, "999");
            assert_eq!(rows[0].amount, 0.03);
        }
        if incomplete {
            owned_incomplete(&out);
            assert!(out.iter().any(|a| matches!(a,
                Action::Notice(Notice::Event(event))
                    if event.message.contains("unresolved historical market")
                    && event.fields.contains(&("reason", safe_cex_engine::Value::Str("coverageGap".into())))
            )));
        } else {
            // Only the unresolved-market gap is ruled out: an open-ended order read still
            // carries OKX's two-hour retentionLimit marker (#3681), which is unrelated.
            assert!(
                !out.iter().any(|a| matches!(a,
                    Action::Notice(Notice::Event(event))
                        if event.code == safe_cex_engine::log::code::HISTORY_INCOMPLETE
                        && event.fields.contains(&("reason", safe_cex_engine::Value::Str("coverageGap".into())))
                )),
                "an unrelated row cannot make this window incomplete"
            );
        }
    }
}

// Drive a native orders-history reply through the real query/HTTP/serialization path.
fn order_finance(extra: &str) -> serde_json::Value {
    let mut e = trading_engine();
    let a = query(&mut e, orders(None));
    let native = order("999");
    let native = format!("{},{extra}}}", native.strip_suffix('}').unwrap());
    reply(&mut e, &a, &envelope(&native), 10.0);
    let mut rows: Vec<serde_json::Value> = serde_json::from_str(&result(&mut e)).unwrap();
    assert_eq!(rows.len(), 1, "financial fields must not discard the order");
    rows.remove(0)
}

#[test]
fn history_retains_native_order_finance_without_netting_pnl() {
    for (fee, pnl, cost, rebate) in [
        ("-0.4", "3.5", Some(0.4), None),
        ("0.1", "-2", None, Some(0.1)),
        ("0", "0", Some(0.0), None),
    ] {
        let row = order_finance(&format!(r#""fee":"{fee}","feeCcy":"USDT","pnl":"{pnl}""#));
        assert_eq!(row["realizedPnl"].as_f64(), pnl.parse::<f64>().ok());
        assert_eq!(row.get("fees").and_then(serde_json::Value::as_f64), cost);
        assert_eq!(
            row.get("rebate").and_then(serde_json::Value::as_f64),
            rebate
        );
        assert_eq!(row["feeAsset"], "USDT");
        assert_eq!(
            row.get("rebateAsset").and_then(serde_json::Value::as_str),
            rebate.map(|_| "USDT")
        );
        // Existing order identity, contract conversion and terminal state are controls.
        assert_eq!(row["id"], "999");
        assert_eq!(row["status"], "canceled");
        assert_eq!(row["amount"], 0.03);
        assert_eq!(row["filled"], 0.015);
    }
}

#[test]
fn history_omits_unknown_order_finance_and_preserves_reported_zero() {
    for extra in [
        r#""feeCcy":"""#,
        r#""fee":"","feeCcy":"","pnl":"""#,
        r#""fee":null,"feeCcy":null,"pnl":null"#,
        r#""fee":"bad","feeCcy":"","pnl":"bad""#,
        r#""fee":"NaN","feeCcy":"","pnl":"Infinity""#,
        r#""fee":"1e309","feeCcy":"","pnl":"-1e309""#,
    ] {
        let row = order_finance(extra);
        for key in ["fees", "feeAsset", "rebate", "rebateAsset", "realizedPnl"] {
            assert!(
                row.get(key).is_none(),
                "{key} must remain absent for {extra}"
            );
        }
    }
    let row = order_finance(r#""fee":"0","feeCcy":"USDT","pnl":"0""#);
    assert_eq!(row["fees"], 0.0);
    assert_eq!(row["realizedPnl"], 0.0);
}

fn next_page(e: &mut Engine<Okx>) -> Action {
    let out = actions(e);
    let (timer, time) = out
        .into_iter()
        .find_map(|a| match a {
            Action::SetTimer { timer, at_ms } => Some((timer, at_ms)),
            _ => None,
        })
        .expect("paced continuation");
    e.handle(time, Event::TimerFired { timer });
    prepared(e, time)
        .into_iter()
        .find(|a| matches!(a, Action::Http(_)))
        .unwrap()
}
#[test]
fn history_cursor_uses_smallest_exact_id_even_when_response_order_changes() {
    let mut e = trading_engine();
    let a = query(&mut e, orders(None));
    let body = (0..100u64)
        .map(|i| order(&(9_007_199_254_740_992u64 + i).to_string()))
        .collect::<Vec<_>>()
        .join(",");
    reply(&mut e, &a, &envelope(&body), 10.0);
    let a = next_page(&mut e);
    assert!(url(&a).ends_with("&after=9007199254740992"));
    reply(&mut e, &a, &envelope(&order("9007199254740991")), 120.0);
    let rows: Vec<HistoricalOrder> = serde_json::from_str(&result(&mut e)).unwrap();
    assert_eq!(rows.len(), 101);
}

fn income(from: Option<f64>, limit: Option<u32>) -> Query {
    Query::Income {
        symbol: None,
        kind: None,
        from_ms: from,
        to_ms: None,
        limit,
    }
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Income {
    symbol: String,
    income_type: String,
    income: f64,
    timestamp: f64,
    tran_id: String,
    category: String,
}
fn bill(id: &str, fee: &str, pnl: &str, change: &str) -> String {
    format!(
        r#"{{"instId":"BTC-USDT-SWAP","billId":"{id}","tradeId":"200","type":"2","balChg":"{change}","fee":"{fee}","pnl":"{pnl}","ccy":"USDT","ts":"1710000000123"}}"#
    )
}
#[test]
fn ledger_decomposes_fee_pnl_residual_without_losing_balance_identity() {
    let mut e = trading_engine();
    let a = query(&mut e, income(Some(1_700_000_000_000.0), None));
    assert!(url(&a).contains("/account/bills-archive?instType=SWAP&begin=1700000000000&limit=100"));
    reply(
        &mut e,
        &a,
        &envelope(&bill("500", "-0.3", "10", "11.7")),
        10.0,
    );
    let rows: Vec<Income> = serde_json::from_str(&result(&mut e)).unwrap();
    assert_eq!(rows.len(), 3);
    assert!((rows.iter().map(|r| r.income).sum::<f64>() - 11.7).abs() < 1e-10);
    assert_eq!(rows[0].tran_id, "500:pnl");
    assert_eq!(rows[1].tran_id, "500:fee");
    assert_eq!(rows[1].category, "commission");
    assert_eq!(rows[1].income_type, "COMMISSION");
    assert_eq!(rows[2].tran_id, "500:adj");
    assert_eq!(rows[0].timestamp, 1_710_000_000_123.0);
}
#[test]
fn ledger_relative_epsilon_suppresses_phantom_adjustment_and_preserves_unknown_market_value() {
    let mut e = trading_engine();
    let a = query(&mut e, income(None, None));
    assert!(url(&a).contains("/account/bills?"));
    let row = bill("500", "-0.1", "250000", "249999.90000000002")
        .replace("BTC-USDT-SWAP", "OLD-USDT-SWAP");
    reply(&mut e, &a, &envelope(&row), 10.0);
    let rows: Vec<Income> = serde_json::from_str(&result(&mut e)).unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].symbol, "OLD-USDT-SWAP");
}
#[test]
fn ledger_limit_counts_bills_rather_than_decomposed_records() {
    let mut e = trading_engine();
    let a = query(&mut e, income(None, Some(101)));
    let body = (100..200)
        .map(|id| bill(&id.to_string(), "-1", "2", "1"))
        .collect::<Vec<_>>()
        .join(",");
    reply(&mut e, &a, &envelope(&body), 10.0);
    let a = next_page(&mut e);
    assert!(url(&a).ends_with("&after=100"));
    reply(&mut e, &a, &envelope(&bill("99", "-1", "2", "1")), 120.0);
    let rows: Vec<Income> = serde_json::from_str(&result(&mut e)).unwrap();
    assert_eq!(rows.len(), 202);
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Trade {
    id: String,
    symbol: String,
    price: f64,
    qty: f64,
    quote_qty: f64,
    timestamp: f64,
    side: String,
}
#[test]
fn public_trades_are_keyless_and_convert_contracts_to_base_and_quote() {
    let (mut e, _, _) = public(Options::default());
    let a = query(
        &mut e,
        Query::PublicTrades {
            symbol: "BTCUSDT".into(),
            limit: Some(1000),
        },
    );
    assert!(url(&a).ends_with("/market/trades?instId=BTC-USDT-SWAP&limit=500"));
    let Action::Http(request) = &a else { panic!() };
    assert!(
        !request
            .headers
            .iter()
            .any(|(k, _)| k.starts_with("OK-ACCESS"))
    );
    reply(
        &mut e,
        &a,
        &envelope(
            r#"{"instId":"BTC-USDT-SWAP","tradeId":"44","px":"40000","sz":"2","side":"sell","ts":"1710000000123"}"#,
        ),
        10.0,
    );
    let rows: Vec<Trade> = serde_json::from_str(&result(&mut e)).unwrap();
    assert_eq!(rows[0].qty, 0.02);
    assert_eq!(rows[0].quote_qty, 800.0);
    assert_eq!(rows[0].timestamp, 1_710_000_000_123.0);
    assert_eq!(rows[0].side, "sell");
}

#[test]
fn private_queries_are_empty_without_credentials() {
    let (mut e, _, _) = public(Options::default());
    e.handle(
        5.0,
        Event::Command(Command::Query {
            command: 991,
            query: fills(),
        }),
    );
    assert_eq!(result(&mut e), "[]");
}
#[test]
fn failed_or_malformed_later_page_publishes_only_accepted_rows_as_incomplete() {
    for body in [
        r#"{"code":"51000","msg":"bad request","data":[]}"#.to_owned(),
        envelope("42"),
        envelope(&format!("{},42", order("50"))),
    ] {
        let mut e = trading_engine();
        let a = query(&mut e, orders(None));
        let page = (100..200)
            .map(|id| order(&id.to_string()))
            .collect::<Vec<_>>()
            .join(",");
        reply(&mut e, &a, &envelope(&page), 10.0);
        let a = next_page(&mut e);
        reply(&mut e, &a, &body, 120.0);
        let out = actions(&mut e);
        owned_incomplete(&out);
        let result = out
            .iter()
            .find_map(|a| match a {
                Action::Notice(Notice::CommandDone {
                    command: 991,
                    result,
                }) => Some(result.as_str()),
                _ => None,
            })
            .expect("accepted rows are published");
        let rows: Vec<serde_json::Value> = serde_json::from_str(result).unwrap();
        assert!(!rows.is_empty());
        assert!(
            rows.iter().all(|row| row["id"] != "50"),
            "the failing page's parsed row is not accepted"
        );
    }
}

#[test]
fn full_recent_fills_page_does_not_trigger_archive_and_limit_is_clamped() {
    let mut e = trading_engine();
    let a = query(
        &mut e,
        Query::Fills {
            symbol: Some("BTCUSDT".into()),
            order_id: None,
            from_ms: None,
            to_ms: None,
            limit: Some(0),
        },
    );
    assert!(url(&a).ends_with("limit=1"));
    reply(&mut e, &a, &envelope(FILL), 10.0);
    let out = prepared(&mut e, 10.0);
    assert!(!out.iter().any(|a| matches!(a, Action::Http(_))));
    assert!(out.iter().any(|a| matches!(a, Action::Notice(Notice::CommandDone { result: s, .. }) if s.contains("\"qty\":0.02"))));
}

#[test]
fn unknown_order_history_market_refuses_without_issuing_a_request() {
    let mut e = trading_engine();
    e.handle(
        10.0,
        Event::Command(Command::Query {
            command: 991,
            query: Query::OrderHistory {
                symbol: Some("UNKNOWNUSDT".into()),
                from_ms: None,
                to_ms: None,
                limit: None,
            },
        }),
    );
    let out = prepared(&mut e, 10.0);
    assert!(!out.iter().any(|a| matches!(a, Action::Http(_))));
    assert!(
        out.iter().any(
            |a| matches!(a, Action::Notice(Notice::CommandFailed { command: 991, error }) if error.legacy_text().contains("unresolved historical market"))
        )
    );
    assert!(
        !out.iter()
            .any(|a| matches!(a, Action::Notice(Notice::CommandDone { command: 991, .. })))
    );
}

#[test]
fn repeating_cursor_stops_with_warning_without_refetching_forever() {
    let mut e = trading_engine();
    e.set_log_level(safe_cex_engine::Level::Error);
    let a = query(&mut e, orders(None));
    let page = (100..200)
        .map(|id| order(&id.to_string()))
        .collect::<Vec<_>>()
        .join(",");
    reply(&mut e, &a, &envelope(&page), 10.0);
    let a = next_page(&mut e);
    reply(&mut e, &a, &envelope(&page), 120.0);
    let out = prepared(&mut e, 120.0);
    assert!(
        !out.iter()
            .any(|a| matches!(a, Action::Http(_) | Action::SetTimer { .. }))
    );
    assert!(out.iter().any(|a| matches!(a, Action::Notice(Notice::CommandDone { result: s, .. }) if serde_json::from_str::<Vec<HistoricalOrder>>(s).unwrap().len() == 100)));
    assert!(out.iter().any(|a| matches!(a, Action::Notice(Notice::Event(event)) if event.message.contains("cursor did not advance"))));
    owned_incomplete(&out);
}

#[test]
fn history_page_cap_keeps_rows_and_owns_its_warning_before_done() {
    let mut e = trading_engine();
    e.set_log_level(safe_cex_engine::Level::Error);
    let mut request = query(&mut e, orders(None));
    for page in 0..50 {
        let rows = (0..100)
            .map(|i| order(&(10_000 - page * 100 - i).to_string()))
            .collect::<Vec<_>>()
            .join(",");
        reply(
            &mut e,
            &request,
            &envelope(&rows),
            page as f64 * 100.0 + 10.0,
        );
        if page < 49 {
            request = next_page(&mut e);
        }
    }
    let out = actions(&mut e);
    owned_incomplete(&out);
    let result = out
        .iter()
        .find_map(|a| match a {
            Action::Notice(Notice::CommandDone {
                command: 991,
                result,
            }) => Some(result),
            _ => None,
        })
        .unwrap();
    let rows: Vec<HistoricalOrder> = serde_json::from_str(result).unwrap();
    assert_eq!(rows.len(), 5000);
    assert!(
        rows.iter()
            .all(|row| row.amount == 0.03 && row.filled == 0.015)
    );
    assert!(out.iter().any(
        |a| matches!(a, Action::Notice(Notice::Event(e)) if e.message.contains("50-page cap"))
    ));
    assert!(!out.iter().any(|a| matches!(
        a,
        Action::Http(_) | Action::SetTimer { .. } | Action::Notice(Notice::CommandFailed { .. })
    )));
}

#[test]
fn fills_preserve_seconds_bounds_normalization_and_millisecond_precision() {
    // RustEngineExchange forwards ExecutionsOptions.from/to unchanged. TS accepts
    // Unix seconds here even though the engine query fields are named *_ms.
    for (from, to) in [
        (1_709_000_000.000_9, 1_711_000_000.000_9),
        (1_709_000_000_000.9, 1_711_000_000_000.9),
    ] {
        let mut e = trading_engine();
        let a = query(
            &mut e,
            Query::Fills {
                symbol: Some("BTCUSDT".into()),
                order_id: None,
                from_ms: Some(from),
                to_ms: Some(to),
                limit: Some(1),
            },
        );
        assert!(url(&a).contains("begin=1709000000000&end=1711000000000&limit=1"));
        reply(&mut e, &a, &envelope(FILL), 10.0);
        let rows: Vec<Execution> = serde_json::from_str(&result(&mut e)).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].timestamp, 1_710_000_000.123);
    }
}

#[test]
fn block_trade_fills_omit_missing_order_id_and_invalid_commission_like_ts() {
    // OKX documents empty ordId for block trading. TS omitUndefined removes
    // orderId, and a nonnumeric fee is omitted instead of becoming a zero fee.
    let mut e = trading_engine();
    let a = query(
        &mut e,
        Query::Fills {
            symbol: Some("BTCUSDT".into()),
            order_id: None,
            from_ms: None,
            to_ms: None,
            limit: Some(1),
        },
    );
    let row = FILL
        .replace("\"ordId\":\"123\"", "\"ordId\":\"\"")
        .replace("\"fee\":\"-0.4\"", "\"fee\":\"invalid\"");
    reply(&mut e, &a, &envelope(&row), 10.0);
    let json = result(&mut e);
    assert!(json.contains("\"id\":\"200\""));
    assert!(!json.contains("\"orderId\":"));
    assert!(!json.contains("\"commission\":"));
}

#[test]
fn fills_apply_bounds_to_native_milliseconds_before_output_seconds_conversion() {
    for (from, to) in [
        (1_710_000_001_500.0, 1_710_000_002_500.0),
        (1_710_000_001.5, 1_710_000_002.5),
    ] {
        let mut e = trading_engine();
        let a = query(
            &mut e,
            Query::Fills {
                symbol: Some("BTCUSDT".into()),
                order_id: None,
                from_ms: Some(from),
                to_ms: Some(to),
                limit: Some(3),
            },
        );
        assert!(url(&a).contains("begin=1710000001500&end=1710000002500&limit=3"));
        let valid = FILL.replace("1710000000123", "1710000001600");
        let before = FILL
            .replace("1710000000123", "1710000001400")
            .replace("\"200\"", "\"201\"");
        let after = FILL
            .replace("1710000000123", "1710000002600")
            .replace("\"200\"", "\"202\"");
        reply(
            &mut e,
            &a,
            &envelope(&format!("{valid},{before},{after}")),
            10.0,
        );
        let rows: Vec<Execution> = serde_json::from_str(&result(&mut e)).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, "200");
        assert_eq!(rows[0].timestamp, 1_710_000_001.6);
    }
}

fn open_window_fills(symbol: Option<&str>) -> Query {
    Query::Fills {
        symbol: symbol.map(str::to_owned),
        order_id: None,
        from_ms: Some(1_709_000_000_000.0),
        to_ms: Some(1_711_000_000_000.0),
        limit: None,
    }
}

fn history_incomplete(out: &[Action]) -> bool {
    out.iter().any(|a| {
        matches!(a, Action::Notice(Notice::Event(event))
            if event.code == safe_cex_engine::log::code::HISTORY_INCOMPLETE)
    })
}

/// Fills with bill ids `top`, `top - 1`, ... newest first, as OKX returns them.
fn fill_page(top: u64, count: u64) -> String {
    (0..count)
        .map(|n| {
            FILL.replace("\"200\"", &format!("\"{}\"", top - n))
                .replace("\"900\"", &format!("\"{}\"", top - n))
        })
        .collect::<Vec<_>>()
        .join(",")
}
fn paced_page(e: &mut Engine<Okx>, min_delay_ms: f64, now: f64) -> Action {
    let out = actions(e);
    let (timer, at) = out
        .iter()
        .find_map(|a| match a {
            Action::SetTimer { timer, at_ms } => Some((*timer, *at_ms)),
            _ => None,
        })
        .expect("paced continuation");
    assert!(!out.iter().any(|a| matches!(a, Action::Http(_))));
    assert!(at >= now + min_delay_ms, "page paced {} ms", at - now);
    e.handle(at, Event::TimerFired { timer });
    prepared(e, at)
        .into_iter()
        .find(|a| matches!(a, Action::Http(_)))
        .unwrap()
}

#[test]
fn window_fills_walk_every_page_of_both_endpoints_by_bill_cursor() {
    let base = 1_710_000_000_000.0;
    let mut e = trading_engine();
    let a = query(&mut e, open_window_fills(Some("BTCUSDT")));
    assert!(url(&a).ends_with("/trade/fills?instType=SWAP&instId=BTC-USDT-SWAP&begin=1709000000000&end=1711000000000&limit=100"));
    support::reply(&mut e, &a, &envelope(&fill_page(5_000, 100)), base + 10.0);
    let a = paced_page(&mut e, 100.0, base + 10.0);
    assert!(url(&a).ends_with("/trade/fills?instType=SWAP&instId=BTC-USDT-SWAP&begin=1709000000000&end=1711000000000&limit=100&after=4901"));
    support::reply(&mut e, &a, &envelope(&fill_page(4_900, 30)), base + 200.0);
    // The recent endpoint is exhausted: the archive continues below its oldest bill.
    let a = prepared(&mut e, base + 200.0)
        .into_iter()
        .find(|a| matches!(a, Action::Http(_)))
        .unwrap();
    assert!(url(&a).ends_with("/trade/fills-history?instType=SWAP&instId=BTC-USDT-SWAP&begin=1709000000000&end=1711000000000&limit=100&after=4871"));
    support::reply(&mut e, &a, &envelope(&fill_page(4_870, 100)), base + 300.0);
    // fills-history allows 10 requests per 2 s per user.
    let a = paced_page(&mut e, 200.0, base + 300.0);
    assert!(url(&a).ends_with("limit=100&after=4771"));
    support::reply(&mut e, &a, &envelope(&fill_page(4_770, 7)), base + 600.0);
    let out = actions(&mut e);
    assert!(!history_incomplete(&out), "an exhausted window is complete");
    let rows = out
        .iter()
        .find_map(|a| match a {
            Action::Notice(Notice::CommandDone {
                command: 991,
                result,
            }) => Some(serde_json::from_str::<Vec<Execution>>(result).unwrap()),
            _ => None,
        })
        .expect("window completes");
    assert_eq!(rows.len(), 237);
    let mut ids: Vec<u64> = rows.iter().map(|r| r.id.parse().unwrap()).collect();
    ids.sort_unstable();
    ids.dedup();
    assert_eq!(ids, (4_764..=5_000).collect::<Vec<_>>());
}

#[test]
fn window_fills_page_budget_keeps_rows_and_reports_the_window_incomplete() {
    let base = 1_710_000_000_000.0;
    let mut e = trading_engine();
    e.set_log_level(safe_cex_engine::Level::Error);
    let mut request = query(&mut e, open_window_fills(Some("BTCUSDT")));
    let mut top = 100_000;
    let mut now = base;
    for page in 0..50 {
        now += 1_000.0;
        support::reply(&mut e, &request, &envelope(&fill_page(top, 100)), now);
        top -= 100;
        if page < 49 {
            request = paced_page(&mut e, 100.0, now);
        }
    }
    let out = actions(&mut e);
    owned_incomplete(&out);
    assert!(out.iter().any(|a| matches!(a,
        Action::Notice(Notice::Event(event))
            if event.fields.contains(&("reason", safe_cex_engine::Value::Str("pageBudget".into())))
    )));
    assert!(!out.iter().any(|a| matches!(
        a,
        Action::Http(_) | Action::SetTimer { .. } | Action::Notice(Notice::CommandFailed { .. })
    )));
    let rows = out
        .iter()
        .find_map(|a| match a {
            Action::Notice(Notice::CommandDone {
                command: 991,
                result,
            }) => Some(serde_json::from_str::<Vec<Execution>>(result).unwrap()),
            _ => None,
        })
        .unwrap();
    assert_eq!(rows.len(), 5_000);
}

#[test]
fn window_fills_repeating_bill_cursor_stops_as_cursor_stalled() {
    let base = 1_710_000_000_000.0;
    let mut e = trading_engine();
    e.set_log_level(safe_cex_engine::Level::Error);
    let a = query(&mut e, open_window_fills(Some("BTCUSDT")));
    support::reply(&mut e, &a, &envelope(&fill_page(5_000, 100)), base + 10.0);
    let a = paced_page(&mut e, 100.0, base + 10.0);
    // The venue ignores the cursor and returns the same page again.
    support::reply(&mut e, &a, &envelope(&fill_page(5_000, 100)), base + 200.0);
    let out = prepared(&mut e, base + 200.0);
    assert!(
        !out.iter()
            .any(|a| matches!(a, Action::Http(_) | Action::SetTimer { .. }))
    );
    owned_incomplete(&out);
    assert!(out.iter().any(|a| matches!(a,
        Action::Notice(Notice::Event(event))
            if event.fields.contains(&("reason", safe_cex_engine::Value::Str("cursorStalled".into())))
    )));
    assert!(out.iter().any(|a| matches!(
        a,
        Action::Notice(Notice::CommandDone { result, .. })
            if serde_json::from_str::<Vec<Execution>>(result).unwrap().len() == 100
    )));
}

#[test]
fn window_fills_failed_later_page_keeps_earlier_pages_as_incomplete() {
    let base = 1_710_000_000_000.0;
    let mut e = trading_engine();
    e.set_log_level(safe_cex_engine::Level::Error);
    let a = query(&mut e, open_window_fills(Some("BTCUSDT")));
    support::reply(&mut e, &a, &envelope(&fill_page(5_000, 100)), base + 10.0);
    let a = paced_page(&mut e, 100.0, base + 10.0);
    support::reply(
        &mut e,
        &a,
        r#"{"code":"50011","msg":"Too Many Requests","data":[]}"#,
        base + 200.0,
    );
    let out = actions(&mut e);
    owned_incomplete(&out);
    assert!(out.iter().any(|a| matches!(a,
        Action::Notice(Notice::Event(event))
            if event.fields.contains(&("reason", safe_cex_engine::Value::Str("laterPageFailed".into())))
    )));
    assert!(out.iter().any(|a| matches!(
        a,
        Action::Notice(Notice::CommandDone { result, .. })
            if serde_json::from_str::<Vec<Execution>>(result).unwrap().len() == 100
    )));
}

#[test]
fn historical_fills_preserve_milliseconds_without_changing_dedupe_keys() {
    for identified in [true, false] {
        for time in ["1710000000123", "1710000000.123"] {
            let mut e = trading_engine();
            let a = query(&mut e, fills());
            reply(&mut e, &a, &envelope(""), 10.0);
            let archive = prepared(&mut e, 1_710_000_000_010.0)
                .into_iter()
                .find(|a| matches!(a, Action::Http(_)))
                .unwrap();
            let early = FILL.replace("1710000000123", time);
            let later = early
                .replace(
                    time,
                    if time.contains('.') {
                        "1710000000.987"
                    } else {
                        "1710000000987"
                    },
                )
                .replace("\"tradeId\":\"200\"", "\"tradeId\":\"201\"");
            let mut body = format!("{early},{later}");
            if !identified {
                body = body
                    .replace("\"tradeId\":\"200\"", "\"tradeId\":\"\"")
                    .replace("\"tradeId\":\"201\"", "\"tradeId\":\"\"")
                    .replace("\"billId\":\"900\"", "\"billId\":\"\"");
            }
            reply(&mut e, &archive, &envelope(&body), 11.0);
            let rows: Vec<serde_json::Value> = serde_json::from_str(&result(&mut e)).unwrap();
            assert_eq!(rows.len(), if identified { 2 } else { 1 });
            assert_eq!(rows[0]["timestamp"], 1_710_000_000.987);
            assert_eq!(
                rows[0]["timestamp"].as_f64().unwrap() * 1000.0,
                1_710_000_000_987.0
            );
            if identified {
                assert_eq!(rows[0]["id"], "201");
                assert_eq!(rows[1]["id"], "200");
                assert_eq!(rows[1]["timestamp"], 1_710_000_000.123);
            } else {
                assert!(rows[0].get("id").is_none());
            }
        }
    }
}

#[test]
fn review_a_slow_window_walk_keeps_accepted_rows_instead_of_timing_out() {
    let base = 1_710_000_000_000.0;
    let mut e = trading_engine();
    e.set_log_level(safe_cex_engine::Level::Error);
    let mut request = query(&mut e, open_window_fills(Some("BTCUSDT")));
    let mut top = 200_000;
    for page in 0..60 {
        let now = base + 3_000.0 * (page as f64 + 1.0); // 3 s per OKX page
        support::reply(&mut e, &request, &envelope(&fill_page(top, 100)), now);
        top -= 100;
        let out = actions(&mut e);
        assert!(
            !out.iter()
                .any(|a| matches!(a, Action::Notice(Notice::CommandFailed { .. }))),
            "page {page}: the window failed and dropped its accepted rows"
        );
        if out
            .iter()
            .any(|a| matches!(a, Action::Notice(Notice::CommandDone { .. })))
        {
            assert!(history_incomplete(&out));
            return;
        }
        let (timer, at) = out
            .iter()
            .find_map(|a| match a {
                Action::SetTimer { timer, at_ms } => Some((*timer, *at_ms)),
                _ => None,
            })
            .expect("continuation");
        e.handle(at, Event::TimerFired { timer });
        request = prepared(&mut e, at)
            .into_iter()
            .find(|a| matches!(a, Action::Http(_)))
            .unwrap();
    }
}

#[test]
fn review_a_archive_gets_its_own_page_budget_after_a_long_recent_walk() {
    let base = 1_710_000_000_000.0;
    let mut e = trading_engine();
    e.set_log_level(safe_cex_engine::Level::Error);
    let mut request = query(&mut e, open_window_fills(Some("BTCUSDT")));
    let mut top = 200_000;
    let mut now = base;
    for _ in 0..40 {
        now += 1_000.0;
        support::reply(&mut e, &request, &envelope(&fill_page(top, 100)), now);
        top -= 100;
        request = paced_page(&mut e, 100.0, now);
    }
    now += 1_000.0;
    support::reply(&mut e, &request, &envelope(&fill_page(top, 50)), now);
    top -= 50;
    request = prepared(&mut e, now)
        .into_iter()
        .find(|a| matches!(a, Action::Http(_)))
        .expect("archive page");
    assert!(url(&request).contains("/trade/fills-history?"));
    for page in 0..50 {
        now += 1_000.0;
        support::reply(&mut e, &request, &envelope(&fill_page(top, 100)), now);
        top -= 100;
        if page < 49 {
            request = paced_page(&mut e, 250.0, now);
        }
    }
    let out = actions(&mut e);
    assert!(out.iter().any(|a| matches!(a,
        Action::Notice(Notice::Event(event))
            if event.fields.contains(&("reason", safe_cex_engine::Value::Str("pageBudget".into())))
    )));
}
