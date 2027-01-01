//! Spot markets merged into the perp account (TS `enableSpotMarkets`).
//! Documented spot metadata shape: https://hyperliquid.gitbook.io/hyperliquid-docs/for-developers/api/info-endpoint/spot
mod support;
use safe_cex_engine::model::*;
use safe_cex_engine::{Action, Command, Engine, Event, HttpRequest, Notice, SocketId};
use safe_cex_venue_hyperliquid::{Hyperliquid, Options};
use serde_json::Value;
use support::prepared_now;
use support::{META, STATE, kind, message, reply};

/// UBTC is Unit-bridged (displays as BTC); UPUMP keeps its prefix because a native
/// PUMP token exists; HYPE quotes in USDH.
const SPOT_META: &str = r#"[{"tokens":[{"name":"USDC","index":0,"szDecimals":8,"fullName":null},{"name":"UBTC","index":1,"szDecimals":5,"fullName":"Unit Bitcoin"},{"name":"UPUMP","index":2,"szDecimals":0,"fullName":"Unit Pump Fun"},{"name":"PUMP","index":3,"szDecimals":0,"fullName":"Pump"},{"name":"HYPE","index":4,"szDecimals":2,"fullName":"Hyperliquid"},{"name":"USDH","index":5,"szDecimals":2,"fullName":"USDH"}],"universe":[{"name":"@1","tokens":[1,0],"index":1},{"name":"@2","tokens":[2,0],"index":2},{"name":"@4","tokens":[4,5],"index":4}]},[{"coin":"@4","midPx":"30","markPx":"30.1","prevDayPx":"29","dayNtlVlm":"300"},{"coin":"@1","midPx":"60000","markPx":"60010","prevDayPx":"59000","dayNtlVlm":"1000","oraclePx":"1","funding":"0.1"},{"coin":"@2","midPx":"0.01","markPx":"0.01"}]]"#;
const SPOT_STATE: &str = r#"{"balances":[{"coin":"USDC","token":0,"total":"500","hold":"0"},{"coin":"UBTC","token":1,"total":"0.5","hold":"0.1"},{"coin":"HYPE","token":4,"total":"10","hold":"0"}]}"#;
const KEY: &str = "0x14791697260e4c9a71f18484c9f997b308e59325";

struct Run {
    e: Engine<Hyperliquid>,
    socket: SocketId,
    reads: Vec<String>,
    sends: Vec<String>,
    logs: Vec<String>,
    timers: Vec<(safe_cex_engine::TimerId, f64)>,
}

fn options(spot: bool) -> Options {
    Options {
        key: Some(KEY.into()),
        application_id: Some(KEY.into()),
        enable_spot_markets: spot,
        ..Options::default()
    }
}

/// Answers every read; `spot_meta` is the body for spotMetaAndAssetCtxs (`None`: HTTP 500).
fn run(spot: bool, spot_meta: Option<&str>, spot_first: bool) -> Run {
    run_with_fee(spot, spot_meta, spot_first, "30")
}

/// `max_fee` answers maxBuilderFee: "30" approves the default 10, "0" does not.
fn run_with_fee(spot: bool, spot_meta: Option<&str>, spot_first: bool, max_fee: &str) -> Run {
    let first = if spot_first {
        "spotMetaAndAssetCtxs"
    } else {
        ""
    };
    run_as("disabled", spot, spot_meta, first, max_fee)
}

/// `mode` answers userAbstraction; `first` is the read answered before others in its batch.
fn run_as(mode: &str, spot: bool, spot_meta: Option<&str>, first: &str, max_fee: &str) -> Run {
    let mut e = support::private_engine(options(spot), support::TEST_SECRET.into(), false);
    e.start(1000.0);
    let (mut socket, mut reads, mut sends) = (None, Vec::new(), Vec::new());
    let (mut logs, mut timers) = (Vec::new(), Vec::new());
    for _ in 0..20 {
        let mut actions = prepared_now(&mut e).into_iter().collect::<Vec<_>>();
        if actions.is_empty() {
            break;
        }
        if !first.is_empty() {
            actions.sort_by_key(|a| !matches!(a, Action::Http(r) if kind(r) == first));
        }
        for a in actions {
            match a {
                Action::Http(r) => {
                    let k = kind(&r);
                    reads.push(k.clone());
                    let body = match k.as_str() {
                        "spotMetaAndAssetCtxs" => match spot_meta {
                            Some(body) => body.to_owned(),
                            None => {
                                reply(&mut e, &r, 500, "down");
                                continue;
                            }
                        },
                        "metaAndAssetCtxs" => META.into(),
                        "perpDexs" => "[null]".into(),
                        "userAbstraction" => format!("\"{mode}\""),
                        "maxBuilderFee" => max_fee.into(),
                        "userRole" => r#"{"role":"missing"}"#.into(),
                        "userFees" => r#"{"userCrossRate":"0.00045","userAddRate":"0.00015"}"#.into(),
                        "clearinghouseState" => STATE.into(),
                        "frontendOpenOrders" => r#"[{"coin":"@1","oid":5,"side":"B","limitPx":"59000","origSz":"0.2","sz":"0.2","reduceOnly":false,"orderType":"Limit","tif":"Gtc","timestamp":1},{"coin":"BTC","oid":6,"side":"A","limitPx":"110","origSz":"1","sz":"1","reduceOnly":false,"orderType":"Limit","tif":"Gtc","timestamp":1}]"#.into(),
                        "spotClearinghouseState" => SPOT_STATE.into(),
                        "referral" => r#"{"referredBy":null}"#.into(),
                        other => panic!("unexpected read {other}"),
                    };
                    reply(&mut e, &r, 200, &body);
                }
                Action::WsConnect { socket: s, .. } => {
                    socket = Some(s);
                    e.handle(1000.0, Event::WsOpened { socket: s });
                }
                Action::WsSend { text, .. } => sends.push(text),
                Action::Notice(Notice::Event(event)) => logs.push(event.message),
                Action::SetTimer { timer, at_ms } => {
                    timers.push((timer, at_ms));
                    if at_ms == 1000.0 {
                        e.handle(at_ms, Event::TimerFired { timer });
                    }
                }
                _ => {}
            }
        }
    }
    Run {
        e,
        socket: socket.unwrap(),
        reads,
        sends,
        logs,
        timers,
    }
}

fn symbols(e: &Engine<Hyperliquid>) -> Vec<String> {
    e.store()
        .markets()
        .iter()
        .map(|m| m.symbol.clone())
        .collect()
}

#[test]
fn spot_pairs_list_after_perps_with_the_unit_alias_and_real_quotes() {
    // Even when the spot read answers first, TS lists perps before spot.
    let r = run(true, Some(SPOT_META), true);
    assert_eq!(
        symbols(&r.e),
        [
            "BTC-PERP",
            "ETH-PERP",
            "UBTC/USDC",
            "UPUMP/USDC",
            "HYPE/USDH"
        ]
    );
    let m = |s: &str| r.e.store().market(s).unwrap().clone();
    let ubtc = m("UBTC/USDC");
    assert_eq!(ubtc.id, "@1");
    assert_eq!(ubtc.base, "BTC");
    assert_eq!(ubtc.pretty_symbol.as_deref(), Some("BTC/USDC"));
    assert_eq!(ubtc.is_spot, Some(true));
    assert_eq!(ubtc.limits.leverage.max, 1.0);
    let upump = m("UPUMP/USDC");
    assert_eq!((upump.base.as_str(), upump.pretty_symbol), ("UPUMP", None));
    assert_eq!(m("HYPE/USDH").quote, "USDH");
    // Spot rows inside the perp venue never claim reduce-only MARKET; perp rows do.
    assert!(!ubtc.reduce_only_market);
    assert!(!m("HYPE/USDH").reduce_only_market);
    assert!(m("BTC-PERP").reduce_only_market);
    assert!(m("ETH-PERP").reduce_only_market);
    // TS `info.hlTokenName`/`hlTokenFullName`: the venue token behind each spot pair.
    let tokens = r.e.store().underlying_tokens().unwrap().to_vec();
    let token = |symbol: &str| {
        let index = r.e.store().market_index(symbol).unwrap();
        let row = tokens.iter().find(|t| t.market == index).unwrap();
        (row.name.clone(), row.full_name.clone())
    };
    assert_eq!(
        token("UBTC/USDC"),
        ("UBTC".into(), Some("Unit Bitcoin".into()))
    );
    assert_eq!(
        token("HYPE/USDH"),
        ("HYPE".into(), Some("Hyperliquid".into()))
    );
    assert_eq!(tokens.len(), 3, "spot pairs only");
    let t = r.e.store().ticker("UBTC/USDC").unwrap();
    assert_eq!(
        (t.last, t.mark, t.index, t.funding_rate),
        (60000.0, 60010.0, 0.0, 0.0)
    );
    // TS gives spot pairs no position, so no leverage row; and no activeAssetData.
    assert!(r.e.store().setting("UBTC/USDC").is_none());
    assert!(r.e.store().setting("BTC-PERP").is_some());
    assert!(
        !r.sends
            .iter()
            .any(|s| s.contains("activeAssetData") && s.contains("\"@1\""))
    );
    assert!(
        r.sends
            .iter()
            .any(|s| s.contains("\"activeAssetData\"") && s.contains("\"BTC\""))
    );
}

#[test]
fn a_failed_spot_read_warns_retries_and_never_holds_back_perps() {
    let mut r = run(true, None, false);
    assert_eq!(symbols(&r.e), ["BTC-PERP", "ETH-PERP"]);
    assert!(r.e.store().loaded().markets);
    assert!(
        r.logs
            .iter()
            .any(|m| m.starts_with("Failed to load Hyperliquid spot markets; retrying"))
    );
    // The retry fires on the discovery backoff and merges the spot pairs.
    let mut timers = r.timers.clone();
    timers.sort_by(|a, b| a.1.total_cmp(&b.1));
    let mut retry = None;
    for (timer, at) in timers {
        r.e.handle(at, Event::TimerFired { timer });
        retry = prepared_now(&mut r.e).into_iter().find_map(|a| match a {
            Action::Http(req) if kind(&req) == "spotMetaAndAssetCtxs" => Some(req),
            _ => None,
        });
        if retry.is_some() {
            break;
        }
    }
    let retry = retry.expect("spot discovery retried on the backoff");
    reply(&mut r.e, &retry, 200, SPOT_META);
    assert_eq!(
        symbols(&r.e),
        [
            "BTC-PERP",
            "ETH-PERP",
            "UBTC/USDC",
            "UPUMP/USDC",
            "HYPE/USDH"
        ]
    );
    // A late catalogue still adds no leverage rows for spot pairs.
    assert!(r.e.store().setting("UBTC/USDC").is_none());
}

#[test]
fn spot_orders_are_kept_and_cancel_by_their_spot_asset_index() {
    let mut r = run(true, Some(SPOT_META), false);
    let orders = r.e.store().orders().to_vec();
    assert!(
        orders
            .iter()
            .any(|o| o.id == "5" && o.symbol == "UBTC/USDC")
    );
    assert!(orders.iter().any(|o| o.id == "6" && o.symbol == "BTC-PERP"));
    r.e.handle(
        2000.0,
        Event::Command(Command::CancelSymbolOrders {
            command: 1,
            symbol: "UBTC/USDC".into(),
        }),
    );
    let write = exchange_write(&mut r.e);
    let body: Value = serde_json::from_str(write.body.as_deref().unwrap()).unwrap();
    assert_eq!(body["action"]["type"], "cancel");
    assert_eq!(
        body["action"]["cancels"],
        serde_json::json!([{"a": 10001, "o": 5}])
    );
}

#[test]
fn spot_holdings_publish_as_coins_while_standard_balance_stays_perp_only() {
    let r = run(true, Some(SPOT_META), false);
    assert!(r.sends.iter().any(|s| s.contains("\"spotState\"")));
    assert!(r.reads.contains(&"spotClearinghouseState".to_owned()));
    let balance = r.e.store().balance().clone();
    assert_eq!(balance.total, 1000.0);
    let coins = r.e.store().coin_balances().unwrap().to_vec();
    let coin = |c: &str| coins.iter().find(|b| b.base == c).unwrap().clone();
    assert_eq!(coin("USDC").notional, 500.0);
    // UBTC values off its spot pair's mark, HYPE off HYPE/USDH.
    assert_eq!(coin("UBTC").notional, 0.5 * 60010.0);
    assert_eq!(coin("HYPE").notional, 10.0 * 30.1);
}

/// Per-coin free amounts size spot orders (TEAL-1013). They stay out of `currencies`, whose
/// USDC row perp sizing would read as its own margin.
#[test]
fn merged_spot_publishes_each_coins_free_amount_apart_from_perp_margin() {
    let mut r = run(true, Some(SPOT_META), false);
    let info = |r: &Run| -> Value {
        serde_json::from_str(r.e.store().balance_info_json().unwrap()).unwrap()
    };
    assert_eq!(
        info(&r)["spotCollateralCurrencies"],
        serde_json::json!({
            "USDC": {"total": 500.0, "used": 0.0, "free": 500.0, "upnl": 0.0},
            "UBTC": {"total": 0.5, "used": 0.1, "free": 0.4, "upnl": 0.0},
            "HYPE": {"total": 10.0, "used": 0.0, "free": 10.0, "upnl": 0.0},
        })
    );
    assert!(r.e.store().currency_balances().is_none());
    let perp = r.e.store().balance().clone();

    // A push replaces the whole set: a resting buy holds USDC and the sold coins are gone.
    message(
        &mut r.e,
        r.socket,
        2000.0,
        r#"{"channel":"spotState","data":{"user":"0x14791697260e4c9a71f18484c9f997b308e59325","spotState":{"balances":[{"coin":"USDC","token":0,"total":"500","hold":"450"}]}}}"#,
    );
    assert_eq!(
        info(&r)["spotCollateralCurrencies"],
        serde_json::json!({"USDC": {"total": 500.0, "used": 450.0, "free": 50.0, "upnl": 0.0}})
    );
    assert_eq!(*r.e.store().balance(), perp);
}

fn spot_wallet(r: &Run) -> Value {
    let info: Value = serde_json::from_str(r.e.store().balance_info_json().unwrap()).unwrap();
    info["spotCollateralCurrencies"].clone()
}

fn push_spot(r: &mut Run, at: f64, state: &str) {
    let text =
        format!(r#"{{"channel":"spotState","data":{{"user":"{KEY}","spotState":{state}}}}}"#);
    message(&mut r.e, r.socket, at, &text);
}

#[test]
fn spot_free_amounts_publish_when_the_spot_read_answers_before_the_perp_balance() {
    for mode in ["disabled", "unifiedAccount"] {
        let r = run_as(mode, true, Some(SPOT_META), "spotClearinghouseState", "30");
        let ubtc = &spot_wallet(&r)["UBTC"];
        assert_eq!(ubtc["total"], 0.5, "{mode}");
        // That read lists no available amounts, which only a standard account can do without.
        let free = (mode == "disabled").then_some(0.4);
        assert_eq!(ubtc["free"].as_f64(), free, "{mode}");
    }
}

/// Collateral there backs perps and spot orders alike, so neither `total - hold` nor the venue's
/// available amount is enough alone. Every run holds an open BTC perp.
#[test]
fn unified_and_portfolio_collateral_is_free_up_to_the_lower_of_unheld_and_available() {
    for mode in ["unifiedAccount", "portfolioMargin"] {
        let mut r = run_as(mode, true, Some(SPOT_META), "", "30");
        assert!(r.e.store().position("BTC-PERP").is_some(), "{mode}");
        // The bootstrap read listed no available amounts: every coin is unknown, never its
        // `total - hold` and never zero.
        assert_eq!(
            spot_wallet(&r),
            serde_json::json!({
                "USDC": {"total": 500.0, "used": 0.0, "upnl": 0.0},
                "UBTC": {"total": 0.5, "used": 0.1, "upnl": 0.0},
                "HYPE": {"total": 10.0, "used": 0.0, "upnl": 0.0},
            }),
            "{mode}"
        );

        // From a live account: resting spot buys hold 5321, which the available amount ignores.
        push_spot(
            &mut r,
            2000.0,
            r#"{"balances":[{"coin":"USDC","token":0,"total":"7013.69","hold":"5321"}],"tokenToAvailableAfterMaintenance":[[0,"7013.69"]]}"#,
        );
        let free = spot_wallet(&r)["USDC"]["free"].as_f64().unwrap();
        assert!((free - 1692.69).abs() < 1e-9, "{mode}: {free}");

        push_spot(
            &mut r,
            3000.0,
            r#"{"balances":[{"coin":"USDC","token":0,"total":"900","hold":"100"},{"coin":"USDH","token":5,"total":"70","hold":"20"},{"coin":"HYPE","token":150,"total":"100","hold":"80"},{"coin":"UBTC","token":1,"total":"0.5","hold":"0.1"}],"tokenToAvailableAfterMaintenance":[[0,"320.5"],[5,"7"],[150,"60"]]}"#,
        );
        let wallet = spot_wallet(&r);
        assert_eq!(wallet["USDC"]["free"], 320.5, "{mode}");
        assert_eq!(wallet["USDC"]["total"], 900.0, "{mode}");
        // Other listed collateral: one limited by the venue's amount, one by its hold.
        assert_eq!(wallet["USDH"]["free"], 7.0, "{mode}");
        assert_eq!(wallet["HYPE"]["free"], 20.0, "{mode}");
        // The venue lists no amount for UBTC, so only its hold limits it.
        assert_eq!(wallet["UBTC"]["free"], 0.4, "{mode}");
    }
}

#[test]
fn a_unified_account_with_no_usdc_available_amount_leaves_every_coin_unknown() {
    let mut r = run_as("unifiedAccount", true, Some(SPOT_META), "", "30");
    push_spot(
        &mut r,
        2000.0,
        r#"{"balances":[{"coin":"UBTC","token":1,"total":"0.5","hold":"0"}],"tokenToAvailableAfterMaintenance":[[1,"0.5"]]}"#,
    );
    let wallet = spot_wallet(&r);
    for coin in ["USDC", "UBTC"] {
        assert!(wallet[coin].is_object() && wallet[coin].get("free").is_none());
    }
}

#[test]
fn a_spot_disabled_account_publishes_no_spot_free_amounts() {
    assert!(
        run(false, None, false)
            .e
            .store()
            .balance_info_json()
            .is_none()
    );
}

#[test]
fn spot_fills_move_holdings_never_positions() {
    let mut r = run(true, Some(SPOT_META), false);
    let before = r.e.store().positions().to_vec();
    prepared_now(&mut r.e).into_iter().for_each(drop);
    message(
        &mut r.e,
        r.socket,
        2000.0,
        r#"{"channel":"userFills","data":{"isSnapshot":false,"fills":[{"coin":"@1","side":"B","px":"60000","sz":"0.1","time":2000,"tid":71,"oid":5,"dir":"Buy","startPosition":"0.5","closedPnl":"0","fee":"0.01"}]}}"#,
    );
    assert_eq!(r.e.store().positions(), before.as_slice());
    assert!(
        r.e.store()
            .positions()
            .iter()
            .all(|p| p.symbol != "UBTC/USDC")
    );
}

#[test]
fn spot_orders_use_spot_prices_never_reduce_only_and_ignore_leverage() {
    let mut r = run(true, Some(SPOT_META), false);
    prepared_now(&mut r.e).into_iter().for_each(drop);
    r.e.handle(
        2000.0,
        Event::Command(Command::SetLeverage {
            command: 3,
            symbol: "UBTC/USDC".into(),
            leverage: 5.0,
            side: None,
        }),
    );
    let done = prepared_now(&mut r.e).into_iter().collect::<Vec<_>>();
    assert!(!done.iter().any(|a| matches!(a, Action::Http(_))));
    assert!(done.iter().any(|a| matches!(
        a,
        Action::Notice(Notice::CommandDone {
            command: 3,
            result: _
        })
    )));
    let opts: PlaceOrderOpts = serde_json::from_str(
        r#"{"symbol":"HYPE/USDH","type":"limit","side":"sell","amount":1,"price":30.123456789,"reduceOnly":true}"#,
    )
    .unwrap();
    r.e.handle(
        2000.0,
        Event::Command(Command::PlaceOrders {
            command: 4,
            orders: vec![opts],
        }),
    );
    let write = exchange_write(&mut r.e);
    let body: Value = serde_json::from_str(write.body.as_deref().unwrap()).unwrap();
    let wire = &body["action"]["orders"][0];
    assert_eq!(wire["a"], 10004);
    assert_eq!(wire["r"], false);
    // Spot allows 8 - szDecimals price decimals (perps 6 - szDecimals).
    assert_eq!(wire["p"], "30.123");
    // TEAL-486: `enforcesReduceOnly` describes perps. A spot order asked as reduce-only is
    // sent and recorded as a plain order, so a host never counts it as venue-enforced.
    reply(
        &mut r.e,
        &write,
        200,
        r#"{"status":"ok","response":{"type":"order","data":{"statuses":[{"resting":{"oid":77}}]}}}"#,
    );
    prepared_now(&mut r.e).into_iter().for_each(drop);
    let stored =
        r.e.store()
            .orders()
            .iter()
            .find(|o| o.symbol == "HYPE/USDH")
            .expect("the spot order is held");
    assert!(!stored.reduce_only);
}

/// Hyperliquid takes the builder fee only on spot sells, so a spot order never needs the
/// approval: buy or sell, it goes out, with the builder only on a current approval (TEAL-950).
#[test]
fn merged_spot_orders_carry_the_builder_only_with_a_current_approval() {
    for (max_fee, approved) in [("30", true), ("0", false)] {
        for side in ["buy", "sell"] {
            let mut r = run_with_fee(true, Some(SPOT_META), false, max_fee);
            prepared_now(&mut r.e).into_iter().for_each(drop);
            let opts: PlaceOrderOpts = serde_json::from_str(&format!(
                r#"{{"symbol":"HYPE/USDH","type":"limit","side":"{side}","amount":1,"price":30}}"#
            ))
            .unwrap();
            r.e.handle(
                2000.0,
                Event::Command(Command::PlaceOrders {
                    command: 6,
                    orders: vec![opts],
                }),
            );
            let write = exchange_write(&mut r.e);
            let body: Value = serde_json::from_str(write.body.as_deref().unwrap()).unwrap();
            assert_eq!(body["action"]["orders"][0]["a"], 10004);
            assert_eq!(
                body["action"]["builder"].is_object(),
                approved,
                "{max_fee} {side}: {body}"
            );
        }
    }
}

#[test]
fn a_merged_spot_market_order_prices_at_the_mid_not_a_trade_print() {
    let mut r = run(true, Some(SPOT_META), false);
    r.e.handle(
        2000.0,
        Event::Command(Command::SubscribeOrderBook {
            symbol: "HYPE/USDH".into(),
        }),
    );
    message(
        &mut r.e,
        r.socket,
        2100.0,
        r#"{"channel":"trades","data":[{"coin":"@4","side":"B","px":"40","sz":"1","time":2100,"hash":"0x0","tid":1}]}"#,
    );
    assert_eq!(r.e.store().ticker("HYPE/USDH").unwrap().last, 40.0);
    prepared_now(&mut r.e).into_iter().for_each(drop);
    let opts: PlaceOrderOpts =
        serde_json::from_str(r#"{"symbol":"HYPE/USDH","type":"market","side":"buy","amount":1}"#)
            .unwrap();
    r.e.handle(
        3000.0,
        Event::Command(Command::PlaceOrders {
            command: 5,
            orders: vec![opts],
        }),
    );
    let write = exchange_write(&mut r.e);
    let body: Value = serde_json::from_str(write.body.as_deref().unwrap()).unwrap();
    assert_eq!(body["action"]["orders"][0]["p"], "31.5", "mid 30 + 5%");
}

#[test]
fn a_spot_disabled_account_reads_and_subscribes_exactly_as_before() {
    let r = run(false, None, false);
    assert!(!r.reads.iter().any(|k| k.contains("spot")));
    assert!(!r.sends.iter().any(|s| s.contains("spotState")));
    assert_eq!(symbols(&r.e), ["BTC-PERP", "ETH-PERP"]);
    assert!(r.e.store().coin_balances().is_none());
    // Same reads and subscriptions as the shared harness, which panics on any spot read.
    let (_, _, baseline) =
        support::ready_with_policy("disabled", safe_cex_engine::PublicFeedPolicy::Direct);
    // activeAssetData follows open orders, and only this harness rests one.
    let strip = |sends: &[String]| {
        sends
            .iter()
            .filter(|s| !s.contains("\"dex\"") && !s.contains("\"activeAssetData\""))
            .cloned()
            .collect::<Vec<_>>()
    };
    assert_eq!(strip(&r.sends), strip(&baseline));
}

fn exchange_write(e: &mut Engine<Hyperliquid>) -> HttpRequest {
    prepared_now(e)
        .into_iter()
        .find_map(|a| match a {
            Action::Http(r) if r.url.ends_with("/exchange") => Some(r),
            _ => None,
        })
        .expect("an /exchange write")
}

#[test]
fn spot_orders_read_before_the_spot_catalogue_never_hide_perp_orders() {
    // Spot discovery fails; the open-order snapshot still lists a spot row.
    let r = run(true, None, false);
    let orders = r.e.store().orders().to_vec();
    assert!(orders.iter().any(|o| o.id == "6" && o.symbol == "BTC-PERP"));
    assert!(!orders.iter().any(|o| o.id == "5"));
    // Holdings still publish, and the perp-only balance is not held back.
    assert_eq!(r.e.store().balance().total, 1000.0);
    assert!(
        !r.logs
            .iter()
            .any(|m| m.contains("collateral valuation unavailable"))
    );
}
