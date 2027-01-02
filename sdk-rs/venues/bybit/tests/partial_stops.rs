// Rule 5 (Sam, 2026-11-20): display wording only; outcome and no-retry checks stay.
//! Owner-decided Partial TP/SL drag semantics against the shared and inverse TS contracts.
//! Payloads follow Bybit V5 order, position and trading-stop wire records.
mod support;

#[path = "partial_stops/native_amend.rs"]
mod native_amend;

#[path = "partial_stops/across_the_price.rs"]
mod across_the_price;

#[path = "partial_stops/not_open.rs"]
mod not_open;

#[path = "partial_stops/part_filled_entry.rs"]
mod part_filled_entry;

#[path = "partial_stops/paired.rs"]
mod paired;

use safe_cex_engine::model::{OrderStatus, OrderType};
use safe_cex_engine::{Command, Event, HttpRequest};
use safe_cex_venue_bybit::{Endpoints, Variant};
use support::Harness;
use support::Options;

const EMPTY: &str = r#"{"retCode":0,"retMsg":"OK","result":{"list":[],"nextPageCursor":""}}"#;
const OK: &str = r#"{"retCode":0,"retMsg":"OK","result":{}}"#;
const WALLET: &str = r#"{"retCode":0,"retMsg":"OK","result":{"list":[{"accountType":"UNIFIED","totalEquity":"1000","totalWalletBalance":"1000","totalMarginBalance":"1000","totalAvailableBalance":"1000","totalInitialMargin":"0","totalMaintenanceMargin":"0","totalPerpUPL":"0","coin":[{"coin":"USDT","walletBalance":"1000","usdValue":"1000","equity":"1000","totalPositionIM":"0","totalOrderIM":"0","locked":"0"}]}]}}"#;

#[derive(Clone, Copy, Debug)]
struct Profile {
    variant: Variant,
    combined_inverse: bool,
}

const PROFILES: [Profile; 5] = [
    Profile {
        variant: Variant::Linear,
        combined_inverse: false,
    },
    Profile {
        variant: Variant::Demo,
        combined_inverse: false,
    },
    Profile {
        variant: Variant::Hyrotrader,
        combined_inverse: false,
    },
    Profile {
        variant: Variant::Inverse,
        combined_inverse: false,
    },
    Profile {
        variant: Variant::Linear,
        combined_inverse: true,
    },
];

impl Profile {
    fn inverse(self) -> bool {
        self.variant == Variant::Inverse || self.combined_inverse
    }
    fn symbol(self) -> &'static str {
        if self.inverse() { "BTCUSD" } else { "BTCUSDT" }
    }
    fn category(self) -> &'static str {
        if self.inverse() { "inverse" } else { "linear" }
    }
    fn cancel_path(self) -> &'static str {
        if self.variant.is_hyro() {
            "/v5/order/cancel"
        } else {
            "/v5/order/cancel-batch"
        }
    }
}

fn ready(profile: Profile) -> Harness {
    let mut h = Harness::started(Options {
        variant: profile.variant,
        enable_inverse_markets: profile.combined_inverse,
        key: Some("key".into()),
        secret: Some("secret".into()),
        endpoints: profile.variant.is_hyro().then(|| Endpoints {
            rest: "https://hyro.example".into(),
            public_ws: "wss://hyro.example/v5/public/linear".into(),
            private_ws: "wss://hyro.example/v5/private".into(),
        }),
        ..Options::default()
    });
    if h.has_request("/v5/account/info") {
        h.respond("/v5/account/info", 200, support::ACCOUNT_INFO);
    }
    while h.has_request("/v5/account/fee-rate") {
        h.respond("/v5/account/fee-rate", 200, EMPTY);
    }
    while h.has_request("status=PreLaunch") {
        h.respond("status=PreLaunch", 200, EMPTY);
    }
    for category in if profile.combined_inverse {
        vec!["linear", "inverse"]
    } else {
        vec![profile.category()]
    } {
        let inverse = category == "inverse";
        let instruments = if inverse {
            support::INSTRUMENTS
                .replace("BTCUSDT", "BTCUSD")
                .replace("ETHUSDT", "ETHUSD")
                .replace("LinearPerpetual", "InversePerpetual")
                .replace("\"USDT\"", "\"USD\"")
                .replace("1190.000", "10")
                .replace("0.001", "1")
        } else {
            support::INSTRUMENTS.to_owned()
        };
        h.respond(
            &format!("/v5/market/instruments-info?category={category}"),
            200,
            &instruments,
        );
        let tickers = if inverse {
            support::TICKERS
                .replace("BTCUSDT", "BTCUSD")
                .replace("ETHUSDT", "ETHUSD")
        } else {
            support::TICKERS.to_owned()
        };
        h.respond(
            &format!("/v5/market/tickers?category={category}"),
            200,
            &tickers,
        );
    }
    if profile.variant.is_hyro() {
        let socket = h.socket("/v5/private").unwrap();
        h.event(Event::WsOpened { socket });
        for op in ["auth", "subscribe"] {
            #[derive(serde::Deserialize)]
            struct Sent {
                req_id: String,
            }
            let message = h
                .sent_on("/v5/private")
                .into_iter()
                .rev()
                .find(|message| message.contains(&format!("\"op\":\"{op}\"")))
                .unwrap();
            let sent: Sent = serde_json::from_str(&message).unwrap();
            h.message(
                "/v5/private",
                &format!(
                    r#"{{"op":"{op}","success":true,"req_id":"{}"}}"#,
                    sent.req_id
                ),
            );
        }
    } else {
        // Managed sockets deliver nothing on an unopened socket; Bybit's own auth ACK then
        // marks the private session live, as in a real session.
        let socket = h.socket("/v5/private").unwrap();
        h.event(Event::WsOpened { socket });
        h.message(
            "/v5/private",
            r#"{"success":true,"ret_msg":"","op":"auth","conn_id":"cejreaspqfh3sjdnldmg-p"}"#,
        );
    }
    while h.has_request("/v5/order/realtime") {
        h.respond("/v5/order/realtime", 200, EMPTY);
    }
    while h.has_request("/v5/position/list") {
        h.respond("/v5/position/list", 200, EMPTY);
    }
    if h.has_request("/v5/account/wallet-balance") {
        h.respond("/v5/account/wallet-balance", 200, WALLET);
    }
    let mut tickers = h.engine.store().tickers().to_vec();
    for ticker in &mut tickers {
        ticker.mark = 100.0;
        ticker.last = 100.0;
        ticker.index = 100.0;
    }
    observe_reference_prices(&mut h, tickers);
    h.requests.clear();
    h
}

/// Install these rows as freshly observed: an unchanged value in `set_tickers`
/// keeps its old seen-time (AGT-55), so the observation is reported explicitly.
fn observe_reference_prices(h: &mut Harness, tickers: Vec<safe_cex_engine::model::Ticker>) {
    let store = h.engine.store_mut();
    store.set_tickers(tickers);
    let symbols: Vec<String> = store.tickers().iter().map(|t| t.symbol.clone()).collect();
    for symbol in symbols {
        store.observe_ticker_fields(&symbol, (1 << 2) | (1 << 3) | (1 << 4));
    }
}

fn body(request: &HttpRequest) -> &str {
    request.body.as_deref().unwrap()
}

fn seed(
    h: &mut Harness,
    profile: Profile,
    side: &str,
    kind: &str,
    trigger: &str,
    hedge: bool,
    reduce: bool,
) {
    let symbol = profile.symbol();
    let category = profile.category();
    let hedge = hedge && !profile.variant.is_hyro();
    let protected_side = if side == "Sell" { "Buy" } else { "Sell" };
    let idx = if hedge {
        if side == "Sell" { 1 } else { 2 }
    } else {
        0
    };
    let price = if (side == "Sell") == (kind == "StopLoss") {
        "90"
    } else {
        "110"
    };
    h.message("/v5/private", &format!(r#"{{"topic":"position","data":[{{"category":"{category}","symbol":"{symbol}","side":"{protected_side}","size":"20","avgPrice":"100","markPrice":"100","leverage":"10","unrealisedPnl":"0","positionIdx":{idx}}}]}}"#));
    h.message("/v5/private", &format!(r#"{{"topic":"order","data":[{{"category":"{category}","symbol":"{symbol}","orderId":"partial","side":"{side}","orderType":"Market","orderStatus":"Untriggered","stopOrderType":"{kind}","tpslMode":"Partial","qty":"7","cumExecQty":"0","cumExecValue":"0","avgPrice":"0","price":"0","leavesQty":"7","triggerPrice":"{price}","triggerBy":"{trigger}","reduceOnly":{reduce},"closeOnTrigger":true,"positionIdx":{}}}]}}"#, idx));
    assert!(
        h.engine.store().order("partial").is_some(),
        "{profile:?}: {:?}",
        h.logs
    );
}

fn amend(h: &mut Harness, price: Option<f64>, amount: Option<f64>) {
    h.command(Command::AmendOrder {
        command: 91,
        id: "partial".into(),
        price,
        amount,
    });
}

fn accept_cancel(h: &mut Harness, profile: Profile) {
    h.respond(
        profile.cancel_path(),
        200,
        r#"{"retCode":0,"retMsg":"OK","result":{"orderId":"partial"},"retExtInfo":{"list":[{"code":0,"msg":"OK"}]}}"#,
    );
}

/// Carries an edit across the price to its end: the new order first, then the old one's cancel.
fn cross(h: &mut Harness, profile: Profile) -> StopWrite {
    assert!(
        !h.has_request("/v5/order/cancel"),
        "the new order goes first"
    );
    let request = h.take("/v5/position/trading-stop");
    let sent = serde_json::from_str(body(&request)).unwrap();
    h.reply(request.id, 200, OK);
    accept_cancel(h, profile);
    sent
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct StopWrite {
    position_idx: i64,
}

#[test]
fn partial_replacement_closes_the_original_side_in_hedge_mode_even_without_reduce_only() {
    for profile in PROFILES {
        for side in ["Sell", "Buy"] {
            for reduce in [false, true] {
                let mut h = ready(profile);
                seed(&mut h, profile, side, "StopLoss", "MarkPrice", true, reduce);
                amend(
                    &mut h,
                    Some(if side == "Sell" { 110.0 } else { 90.0 }),
                    None,
                );
                let request = cross(&mut h, profile);
                assert_eq!(
                    request.position_idx,
                    if profile.variant.is_hyro() {
                        0
                    } else if side == "Sell" {
                        1
                    } else {
                        2
                    },
                    "{profile:?}/{side}/{reduce}"
                );
            }
        }
    }
}

#[test]
fn a_replacement_quantity_rounding_to_zero_is_refused_not_turned_into_full() {
    for profile in PROFILES {
        let mut h = ready(profile);
        seed(
            &mut h,
            profile,
            "Sell",
            "StopLoss",
            "MarkPrice",
            false,
            true,
        );
        amend(
            &mut h,
            Some(90.0),
            Some(if profile.inverse() { 0.4 } else { 0.0004 }),
        );
        assert!(h.result(91).unwrap().is_err(), "{profile:?}");
        assert!(!h.has_request("/v5/position/trading-stop"), "{profile:?}");
        assert!(!h.has_request(profile.cancel_path()), "{profile:?}");
    }
}

#[test]
fn partial_invalid_updates_and_terminal_rows_fail_before_any_write() {
    for (price, amount, terminal) in [
        (Some(f64::NAN), None, false),
        (Some(0.0), None, false),
        (Some(-1.0), None, false),
        (Some(f64::INFINITY), None, false),
        (Some(110.0), Some(-1.0), false),
        (Some(110.0), Some(f64::NAN), false),
        (Some(110.0), Some(f64::INFINITY), false),
        (Some(110.0), None, true),
    ] {
        let profile = PROFILES[0];
        let mut h = ready(profile);
        seed(
            &mut h,
            profile,
            "Sell",
            "StopLoss",
            "MarkPrice",
            false,
            true,
        );
        if terminal {
            h.engine
                .store_mut()
                .set_order_status("partial", OrderStatus::Closed);
        }
        amend(&mut h, price, amount);
        assert!(h.result(91).unwrap().is_err());
        assert!(h.requests.is_empty());
    }
}

#[test]
fn a_missing_mark_refuses_a_price_and_not_a_size() {
    for profile in PROFILES {
        for (price, amount) in [
            (Some(100.049), None),
            (Some(100.049), Some(3.234)),
            (None, Some(3.234)),
        ] {
            let mut h = ready(profile);
            seed(
                &mut h,
                profile,
                "Sell",
                "StopLoss",
                "MarkPrice",
                false,
                true,
            );
            let mut tickers = h.engine.store().tickers().to_vec();
            for ticker in &mut tickers {
                ticker.mark = 0.0;
            }
            h.engine.store_mut().set_tickers(tickers);
            amend(&mut h, price, amount);
            if price.is_none() {
                assert!(h.has_request("/v5/order/amend"), "{profile:?}");
            } else {
                assert_guard_refused(&h, "fresh mark");
            }
        }
    }
}

#[test]
fn accepted_partial_cancel_filters_replica_stale_identity_but_refresh_discovers_new_stop() {
    for profile in [PROFILES[1], PROFILES[2]] {
        let mut h = ready(profile);
        seed(
            &mut h,
            profile,
            "Sell",
            "StopLoss",
            "MarkPrice",
            false,
            true,
        );
        amend(&mut h, Some(110.0), None);
        cross(&mut h, profile);
        assert!(h.engine.store().order("partial").is_none());
        h.advance(250.0);
        let old = r#"{"category":"linear","symbol":"BTCUSDT","orderId":"partial","side":"Sell","orderType":"Market","orderStatus":"Untriggered","stopOrderType":"StopLoss","tpslMode":"Partial","qty":"7","price":"90","triggerPrice":"90","triggerBy":"MarkPrice","reduceOnly":true,"closeOnTrigger":true,"positionIdx":0}"#;
        let new = old
            .replace("partial", "replacement")
            .replace("StopLoss", "TakeProfit")
            .replace("90", "110");
        h.respond("/v5/order/realtime", 200, &format!(r#"{{"retCode":0,"retMsg":"OK","result":{{"list":[{old},{new}],"nextPageCursor":""}}}}"#));
        if profile.variant.is_hyro() {
            h.respond("/v5/position/list", 200, EMPTY);
            h.respond("/v5/account/wallet-balance", 200, WALLET);
        } else {
            h.respond("settleCoin=USDC&limit=50", 200, EMPTY);
        }
        assert!(h.engine.store().order("partial").is_none());
        let row = h.engine.store().order("replacement").unwrap();
        assert_eq!(row.status, OrderStatus::Open);
        assert_eq!(row.kind, OrderType::TakeProfit);
        assert_eq!(row.amount, 7.0);
    }
}

#[test]
fn linear_partial_refresh_cannot_reopen_the_canceled_native_identity() {
    partial_refresh_cannot_reopen_the_canceled_native_identity(PROFILES[0]);
}

#[test]
fn combined_inverse_partial_refresh_cannot_reopen_the_canceled_native_identity() {
    partial_refresh_cannot_reopen_the_canceled_native_identity(PROFILES[4]);
}

fn partial_refresh_cannot_reopen_the_canceled_native_identity(profile: Profile) {
    let mut h = ready(profile);
    seed(
        &mut h,
        profile,
        "Sell",
        "StopLoss",
        "MarkPrice",
        false,
        true,
    );
    amend(&mut h, Some(110.0), None);
    cross(&mut h, profile);
    assert_eq!(
        h.engine.store().order("partial").unwrap().status,
        OrderStatus::Canceled
    );
    h.advance(250.0);
    let old = format!(
        r#"{{"category":"{}","symbol":"{}","orderId":"partial","side":"Sell","orderType":"Market","orderStatus":"Untriggered","stopOrderType":"StopLoss","tpslMode":"Partial","qty":"7","price":"90","triggerPrice":"90","triggerBy":"MarkPrice","reduceOnly":true,"closeOnTrigger":true,"positionIdx":0}}"#,
        profile.category(),
        profile.symbol()
    );
    let new = old
        .replace("partial", "replacement")
        .replace("StopLoss", "TakeProfit")
        .replace("90", "110");
    // The venue has the replacement, but its read replica still includes the old stop.
    // No private terminal event arrives to repair a healthy-but-degraded socket.
    h.respond(
        "/v5/order/realtime",
        200,
        &format!(
            r#"{{"retCode":0,"retMsg":"OK","result":{{"list":[{old},{new}],"nextPageCursor":""}}}}"#
        ),
    );
    if !profile.inverse() {
        h.respond("settleCoin=USDC&limit=50", 200, EMPTY);
    }
    let open: Vec<_> = h
        .engine
        .store()
        .orders()
        .iter()
        .filter(|order| order.symbol == profile.symbol() && order.status == OrderStatus::Open)
        .map(|order| order.id.as_str())
        .collect();
    assert_eq!(
        open,
        vec!["replacement"],
        "{profile:?}: the refresh must show only the genuine replacement, never the canceled chart row"
    );
}

#[test]
fn canceled_partial_stop_ignores_delayed_private_open_rows_but_accepts_late_terminal_updates() {
    for profile in PROFILES {
        let mut h = ready(profile);
        seed(
            &mut h,
            profile,
            "Sell",
            "StopLoss",
            "MarkPrice",
            false,
            true,
        );
        amend(&mut h, Some(110.0), None);
        cross(&mut h, profile);
        let old = format!(
            r#"{{"category":"{}","symbol":"{}","orderId":"partial","side":"Sell","orderType":"Market","orderStatus":"Untriggered","stopOrderType":"StopLoss","tpslMode":"Partial","qty":"7","cumExecQty":"2","cumExecValue":"180","avgPrice":"90","price":"90","leavesQty":"5","triggerPrice":"90","triggerBy":"MarkPrice","reduceOnly":true,"closeOnTrigger":true,"positionIdx":0}}"#,
            profile.category(),
            profile.symbol()
        );
        let new = old
            .replace("partial", "replacement")
            .replace("StopLoss", "TakeProfit")
            .replace("\"price\":\"90\"", "\"price\":\"110\"")
            .replace("\"triggerPrice\":\"90\"", "\"triggerPrice\":\"110\"")
            .replace("\"cumExecQty\":\"2\"", "\"cumExecQty\":\"0\"")
            .replace("\"cumExecValue\":\"180\"", "\"cumExecValue\":\"0\"")
            .replace("\"leavesQty\":\"5\"", "\"leavesQty\":\"7\"");
        h.message(
            "/v5/private",
            &format!(r#"{{"topic":"order","data":[{new}]}}"#),
        );
        // The older open event was in flight independently of the REST cancel ACK.
        h.message(
            "/v5/private",
            &format!(r#"{{"topic":"order","data":[{old}]}}"#),
        );
        let open: Vec<_> = h
            .engine
            .store()
            .orders()
            .iter()
            .filter(|order| order.symbol == profile.symbol() && order.status == OrderStatus::Open)
            .map(|order| order.id.as_str())
            .collect();
        assert_eq!(
            open,
            vec!["replacement"],
            "{profile:?}: delayed private state must not reopen the canceled chart row"
        );
        // A cancellation can race an execution; its final economics must still arrive.
        let filled = old
            .replace("Untriggered", "Filled")
            .replace("\"cumExecQty\":\"2\"", "\"cumExecQty\":\"7\"")
            .replace("\"cumExecValue\":\"180\"", "\"cumExecValue\":\"630\"")
            .replace("\"leavesQty\":\"5\"", "\"leavesQty\":\"0\"");
        h.message(
            "/v5/private",
            &format!(r#"{{"topic":"order","data":[{filled}]}}"#),
        );
        let terminal = h.engine.store().order("partial").unwrap();
        assert_eq!(terminal.status, OrderStatus::Closed, "{profile:?}");
        assert_eq!(terminal.filled, 7.0, "{profile:?}");
        assert_eq!(
            h.engine.store().order("replacement").unwrap().status,
            OrderStatus::Open,
            "{profile:?}"
        );
    }
}

#[test]
fn hyro_partial_refresh_reuses_managed_snapshot_recovery_instead_of_starting_an_unjoined_read() {
    let profile = PROFILES[2];
    let mut h = ready(profile);
    seed(
        &mut h,
        profile,
        "Sell",
        "StopLoss",
        "MarkPrice",
        false,
        true,
    );
    amend(&mut h, Some(110.0), None);
    // A managed poll overlaps both writes and must finish/retry as one snapshot.
    h.advance(5000.0);
    let orders = h.take("/v5/order/realtime");
    let positions = h.take("/v5/position/list");
    let wallet = h.take("/v5/account/wallet-balance");
    cross(&mut h, profile);
    h.advance(250.0);
    assert!(!h.has_request("/v5/order/realtime"));
    h.reply(orders.id, 200, EMPTY);
    h.reply(positions.id, 200, EMPTY);
    h.reply(wallet.id, 200, WALLET);
    assert!(h.has_request("/v5/order/realtime"));
    assert!(h.has_request("/v5/position/list"));
    assert!(h.has_request("/v5/account/wallet-balance"));
    h.respond("/v5/order/realtime", 200, EMPTY);
    h.respond("/v5/position/list", 200, EMPTY);
    h.respond("/v5/account/wallet-balance", 200, WALLET);
    assert!(h.engine.store().order("partial").is_none());
}

#[test]
fn free_conditional_virtual_full_trailing_and_limit_paths_do_not_cancel_recreate() {
    let profile = PROFILES[0];
    for (kind, bound, amount, id, path, field) in [
        (
            OrderType::StopLoss,
            false,
            7.0,
            "partial",
            "/v5/order/amend",
            "triggerPrice",
        ),
        (
            OrderType::Conditional,
            false,
            7.0,
            "partial",
            "/v5/order/amend",
            "triggerPrice",
        ),
        (
            OrderType::StopLoss,
            true,
            0.0,
            "partial",
            "/v5/position/trading-stop",
            "stopLoss",
        ),
        (
            OrderType::StopLoss,
            true,
            7.0,
            "parent__stop_loss",
            "/v5/order/amend",
            "stopLoss",
        ),
        (
            OrderType::TrailingStopLoss,
            true,
            7.0,
            "partial",
            "/v5/position/trading-stop",
            "trailingStop",
        ),
        (
            OrderType::Limit,
            false,
            7.0,
            "partial",
            "/v5/order/amend",
            "price",
        ),
    ] {
        let mut h = ready(profile);
        if bound {
            seed(
                &mut h,
                profile,
                "Sell",
                "StopLoss",
                "MarkPrice",
                false,
                true,
            );
        } else {
            h.message("/v5/private", r#"{"topic":"position","data":[{"category":"linear","symbol":"BTCUSDT","side":"Buy","size":"0","positionIdx":0}]}"#);
            h.message("/v5/private", r#"{"topic":"order","data":[{"category":"linear","symbol":"BTCUSDT","orderId":"partial","side":"Sell","orderType":"Market","orderStatus":"Untriggered","stopOrderType":"StopLoss","qty":"7","triggerPrice":"90","triggerBy":"MarkPrice","reduceOnly":true}]}"#);
        }
        let mut row = h.engine.store().order("partial").unwrap().clone();
        row.id = id.into();
        row.kind = kind;
        row.amount = amount;
        if id != "partial" {
            row.parent_id = Some("parent".into());
        }
        h.engine.store_mut().upsert_order(row);
        // A sell stop below the price, so the trigger check passes and only routing differs.
        h.command(Command::AmendOrder {
            command: 91,
            id: id.into(),
            price: Some(95.0),
            amount: None,
        });
        assert!(!h.has_request(profile.cancel_path()));
        let request = h.take(path);
        assert!(
            body(&request).contains(&format!(r#""{field}":""#)),
            "{}",
            body(&request)
        );
    }
}

/// ADAUSD: a stop amended to 1880, a price from another symbol, is refused before its cancel.
#[test]
fn a_partial_stop_moved_to_another_symbols_price_is_refused_before_its_cancel() {
    for profile in PROFILES {
        let mut h = ready(profile);
        seed(&mut h, profile, "Buy", "StopLoss", "MarkPrice", false, true);
        amend(&mut h, Some(1880.0), None);
        assert!(!h.has_request(profile.cancel_path()), "{profile:?}");
        assert!(!h.has_request("/v5/position/trading-stop"));
        let error = h.result(91).unwrap().as_ref().unwrap_err();
        assert!(error.contains("another symbol"), "{error}");
    }
}

/// Each kind is judged against the price that fires it: a buy between last and mark
/// is neither a stop (above mark) nor a take profit (below last), so nothing is canceled.
#[test]
fn a_partial_drag_that_stands_as_neither_kind_is_refused_before_its_cancel() {
    for profile in PROFILES {
        let mut h = ready(profile);
        h.engine
            .store_mut()
            .update_ticker(profile.symbol(), |ticker| ticker.last = 98.0);
        seed(&mut h, profile, "Buy", "StopLoss", "MarkPrice", false, true);
        amend(&mut h, Some(99.0), None);
        assert!(!h.has_request(profile.cancel_path()), "{profile:?}");
        let error = h.result(91).unwrap().as_ref().unwrap_err();
        assert!(error.contains("would trigger at once"), "{error}");
    }
}

// codex-mxb4mq's #3018 reproducers (review_3018_*), kept as regression tests.

fn review_3018_standalone_mark_stop() -> Harness {
    let profile = PROFILES[0];
    let mut h = ready(profile);
    seed(
        &mut h,
        profile,
        "Sell",
        "StopLoss",
        "MarkPrice",
        false,
        true,
    );
    let mut row = h.engine.store().order("partial").unwrap().clone();
    row.id = "standalone".into();
    row.parent_id = None;
    h.engine.store_mut().upsert_order(row);
    let socket = h.socket("/v5/public/linear").unwrap();
    h.event(Event::WsOpened { socket });
    h.message("/v5/public/linear",r#"{"topic":"tickers.BTCUSDT","type":"snapshot","data":{"symbol":"BTCUSDT","markPrice":"100","lastPrice":"100","indexPrice":"100"}}"#);
    h
}
#[test]
fn review_3018_same_price_observation_keeps_guard_fresh() {
    let mut h = review_3018_standalone_mark_stop();
    h.now += 10_000.;
    h.message("/v5/public/linear",r#"{"topic":"tickers.BTCUSDT","type":"delta","data":{"symbol":"BTCUSDT","markPrice":"100","lastPrice":"100","indexPrice":"100"}}"#);
    h.command(Command::AmendOrder {
        command: 93,
        id: "standalone".into(),
        price: Some(110.),
        amount: None,
    });
    assert!(
        !h.has_request("/v5/order/amend"),
        "unchanged but freshly observed mark should refuse crossed stop"
    );
    assert!(h.result(93).is_some_and(|r| r.is_err()));
}
#[test]
fn review_3018_stale_reference_working_control() {
    let mut h = review_3018_standalone_mark_stop();
    h.now += 10_000.;
    h.command(Command::AmendOrder {
        command: 94,
        id: "standalone".into(),
        price: Some(110.),
        amount: None,
    });
    assert!(
        h.has_request("/v5/order/amend"),
        "stale reference should admit"
    );
}

// DK2: a long's Partial LastPrice stop at 79124.9 exceeds last 79110.8, below mark.
// Fresh unsafe or stale evidence now refuses before cancel.
// A later move after valid cancellation still exercises exact old-stop restore.
fn dk2_long_partial_last_stop() -> (Harness, Profile) {
    let profile = PROFILES[0];
    let mut h = ready(profile);
    seed(
        &mut h,
        profile,
        "Sell",
        "StopLoss",
        "LastPrice",
        false,
        true,
    );
    h.message("/v5/private", r#"{"topic":"order","data":[{"category":"linear","symbol":"BTCUSDT","orderId":"partial","side":"Sell","orderType":"Market","orderStatus":"Untriggered","stopOrderType":"StopLoss","tpslMode":"Partial","qty":"7","cumExecQty":"0","price":"0","leavesQty":"7","triggerPrice":"78900","triggerBy":"LastPrice","reduceOnly":true,"closeOnTrigger":true,"positionIdx":0}]}"#);
    let socket = h.socket("/v5/public/linear").unwrap();
    h.event(Event::WsOpened { socket });
    h.message("/v5/public/linear", r#"{"topic":"tickers.BTCUSDT","type":"snapshot","data":{"symbol":"BTCUSDT","markPrice":"79130","lastPrice":"79110.8","indexPrice":"79115.0"}}"#);
    (h, profile)
}

#[test]
fn dk2_stop_above_a_fresh_last_is_refused_before_its_cancel() {
    let (mut h, profile) = dk2_long_partial_last_stop();
    amend(&mut h, Some(79124.9), None);
    assert!(!h.has_request(profile.cancel_path()));
    assert!(!h.has_request("/v5/position/trading-stop"));
    let error = h.result(91).unwrap().as_ref().unwrap_err();
    assert!(error.contains("would trigger at once"), "{error}");
}

#[test]
fn review_dk2_live_delta_and_unconfirmed_last_both_refuse_before_cancel() {
    // A valid delta confirms unchanged LastPrice beyond five seconds; a frame
    // without that contract cannot. Both paths still refuse before cancel.
    for (age, kind, cause) in [
        (5000., "delta", "would trigger at once"),
        (5001., "delta", "would trigger at once"),
        (5001., "unconfirmed", "fresh last"),
    ] {
        let (mut h, profile) = dk2_long_partial_last_stop();
        h.now += age;
        h.message("/v5/public/linear", &format!(r#"{{"topic":"tickers.BTCUSDT","type":"{kind}","data":{{"symbol":"BTCUSDT","markPrice":"79130"}}}}"#));
        amend(&mut h, Some(79124.9), None);
        assert!(!h.has_request(profile.cancel_path()), "age {age}");
        let error = h.result(91).unwrap().as_ref().unwrap_err();
        assert!(error.contains(cause), "{error}");
        assert_eq!(
            h.engine.store().order("partial").unwrap().status,
            OrderStatus::Open
        );
    }
}

/// While an edit of a Partial stop is in flight, a cancel of that stop (or of every
/// order on its symbol) waits its turn, so a later put-back cannot undo it.
#[test]
fn a_cancel_of_a_stop_whose_edit_is_in_flight_waits_for_that_edit() {
    for cancel in [
        Command::CancelOrders {
            command: 92,
            ids: vec!["partial".into()],
        },
        Command::CancelSymbolOrders {
            command: 92,
            symbol: "BTCUSDT".into(),
        },
    ] {
        let (mut h, profile) = dk2_long_partial_last_stop();
        set_reference_prices(&mut h, 79130.0, 79130.0);
        amend(&mut h, Some(79140.0), None);
        let added = h.take("/v5/position/trading-stop");
        let all = matches!(cancel, Command::CancelSymbolOrders { .. });
        h.command(cancel);
        assert!(
            !h.requests
                .iter()
                .any(|r| r.url.contains("/v5/order/cancel")),
            "{:?}",
            h.requests.iter().map(|r| &r.url).collect::<Vec<_>>()
        );
        assert!(h.result(92).is_none());
        h.reply(added.id, 200, OK);
        accept_cancel(&mut h, profile);
        assert!(matches!(h.result(91), Some(Ok(_))));
        h.advance(1_000.);
        if all {
            let sent = h.take("/v5/order/cancel-all");
            h.reply(
                sent.id,
                200,
                r#"{"retCode":0,"retMsg":"OK","result":{"list":[],"success":"1"}}"#,
            );
            assert!(matches!(h.result(92), Some(Ok(_))), "{:?}", h.result(92));
            continue;
        }
        // Bybit gives the new stop another ID and does not say which: no "done" for that one.
        let sent = h.take("/v5/order/cancel-batch");
        h.reply(sent.id, 200, r#"{"retCode":0,"retMsg":"OK","result":{"list":[{"orderId":"partial"}]},"retExtInfo":{"list":[{"code":0,"msg":"OK"}]}}"#);
        let error = h.result(92).unwrap().as_ref().unwrap_err();
        assert!(error.contains("may still be open"), "{error}");
    }
}

fn set_reference_prices(h: &mut Harness, mark: f64, last: f64) {
    let mut tickers = h.engine.store().tickers().to_vec();
    for ticker in &mut tickers {
        ticker.mark = mark;
        ticker.last = last;
    }
    h.message("/v5/private", r#"{"op":"pong"}"#);
    observe_reference_prices(h, tickers);
}

fn assert_guard_refused(h: &Harness, cause: &str) {
    assert!(
        !h.requests
            .iter()
            .any(|request| request.url.contains("/v5/order/cancel")
                || request.url.contains("/v5/position/trading-stop")),
        "nothing destructive or replacement released"
    );
    assert_eq!(
        h.engine.store().order("partial").unwrap().status,
        OrderStatus::Open
    );
    let error = h
        .result(91)
        .expect("visible command outcome")
        .as_ref()
        .unwrap_err();
    assert!(error.contains(cause), "{error}");
    assert!(error.contains("unchanged"), "{error}");
    assert!(
        h.outcomes
            .contains(&(91, Some(safe_cex_engine::Outcome::NotSent)))
    );
}

#[test]
fn partial_stop_uses_its_actual_last_reference_before_cancelling_live_long_protection() {
    let profile = PROFILES[0];
    let mut h = ready(profile);
    seed(
        &mut h,
        profile,
        "Sell",
        "StopLoss",
        "LastPrice",
        false,
        true,
    );
    h.message("/v5/private", r#"{"topic":"position","data":[{"category":"linear","symbol":"BTCUSDT","side":"Buy","size":"0.005","avgPrice":"76200","markPrice":"76260","leverage":"10","positionIdx":0}]}"#);
    set_reference_prices(&mut h, 76260.0, 76250.0);
    amend(&mut h, Some(76250.2), None);
    assert_guard_refused(&h, "last price 76250");
}

#[test]
fn partial_stop_refuses_stale_reference_before_cancelling() {
    let mut h = ready(PROFILES[0]);
    seed(
        &mut h,
        PROFILES[0],
        "Sell",
        "StopLoss",
        "MarkPrice",
        false,
        true,
    );
    h.now += 5001.0;
    amend(&mut h, Some(95.0), None);
    assert_guard_refused(&h, "fresh mark");
}

#[test]
fn partial_stop_missing_own_reference_refuses_without_borrowing_mark() {
    let mut h = ready(PROFILES[0]);
    seed(
        &mut h,
        PROFILES[0],
        "Sell",
        "StopLoss",
        "LastPrice",
        false,
        true,
    );
    set_reference_prices(&mut h, 100.0, 0.0);
    amend(&mut h, Some(95.0), None);
    assert_guard_refused(&h, "fresh last");
}

#[test]
fn partial_stop_fresh_reference_boundary_is_inclusive_for_every_profile() {
    for profile in PROFILES {
        for age in [5000.0, 5001.0] {
            let mut h = ready(profile);
            seed(
                &mut h,
                profile,
                "Sell",
                "StopLoss",
                "MarkPrice",
                false,
                true,
            );
            h.now += age;
            h.command(Command::AmendOrder {
                command: 91,
                id: "partial".into(),
                price: Some(95.0),
                amount: None,
            });
            if age == 5000.0 {
                assert!(h.has_request("/v5/order/amend"), "{profile:?}");
                assert!(h.result(91).is_none());
            } else {
                assert_guard_refused(&h, "fresh mark");
            }
        }
    }
}

#[test]
fn tp_amend_native_rows_keep_real_reference_or_use_last_when_unknown() {
    use safe_cex_engine::model::StopTriggerType;
    for profile in PROFILES {
        for (native, expected, typed) in [
            ("MarkPrice", "MarkPrice", Some(StopTriggerType::MarkPrice)),
            ("LastPrice", "LastPrice", Some(StopTriggerType::LastPrice)),
            (
                "IndexPrice",
                "IndexPrice",
                Some(StopTriggerType::IndexPrice),
            ),
            ("UNKNOWN", "LastPrice", None),
            ("NEW_NATIVE_TRIGGER", "LastPrice", None),
            ("", "LastPrice", None),
        ] {
            for path in ["attached", "full", "missing-mark"] {
                let mut h = ready(profile);
                h.message("/v5/private", &serde_json::json!({"topic":"position","data":[{
                    "category":profile.category(),"symbol":profile.symbol(),"side":"Buy","size":"0","avgPrice":"0","markPrice":"100","leverage":"10","positionIdx":0
                }]}).to_string());
                let mut row = serde_json::json!({
                    "category":profile.category(),"symbol":profile.symbol(),"orderId":"tp-native",
                    "side":"Sell","orderType":"Market","orderStatus":"Untriggered","stopOrderType":"TakeProfit",
                    "tpslMode":if path=="full" {"Full"} else {"Partial"},
                    "qty":if path=="full" {"0"} else {"7"},"cumExecQty":"0","price":"110","leavesQty":"7",
                    "triggerPrice":"110","triggerBy":native,"reduceOnly":true,"closeOnTrigger":true,"positionIdx":0
                });
                if path == "attached" {
                    row["orderId"] = "parent".into();
                    row["side"] = "Buy".into();
                    row["orderType"] = "Limit".into();
                    row["orderStatus"] = "New".into();
                    row["stopOrderType"] = "UNKNOWN".into();
                    row["tpslMode"] = "".into();
                    row["triggerPrice"] = "0".into();
                    row["triggerBy"] = "MarkPrice".into();
                    row["takeProfit"] = "110".into();
                    row["tpTriggerBy"] = native.into();
                }
                h.message(
                    "/v5/private",
                    &serde_json::json!({"topic":"order","data":[row]}).to_string(),
                );
                let id = if path == "attached" {
                    "parent__take_profit"
                } else {
                    "tp-native"
                };
                let order = h.engine.store().order(id).unwrap_or_else(|| {
                    panic!(
                        "native TP row missing {profile:?}/{path}/{native}: {:?}",
                        h.logs
                    )
                });
                assert_eq!(order.trigger_type, typed, "{profile:?}/{path}/{native}");
                if !native.is_empty() && typed.is_none() {
                    assert!(
                        h.logs
                            .iter()
                            .any(|log| log.contains("unrecognized trigger reference")),
                        "unknown must be observable"
                    );
                    assert!(!h.logs.iter().any(|log| log.contains("NEW_NATIVE_TRIGGER")));
                }
                if path == "missing-mark" {
                    h.engine.store_mut().set_tickers(Vec::new());
                }
                h.command(Command::AmendOrder {
                    command: 93,
                    id: id.into(),
                    price: Some(115.0),
                    amount: None,
                });
                if path == "missing-mark" {
                    assert!(
                        h.requests
                            .iter()
                            .all(|r| r.method == safe_cex_engine::Method::Get)
                    );
                    assert!(
                        h.result(93)
                            .unwrap()
                            .as_ref()
                            .unwrap_err()
                            .contains("fresh mark"),
                        "{path}: {:?}",
                        h.result(93)
                    );
                    assert!(
                        h.outcomes
                            .contains(&(93, Some(safe_cex_engine::Outcome::NotSent)))
                    );
                    assert_eq!(
                        h.engine.store().order(id).unwrap().status,
                        OrderStatus::Open
                    );
                    continue;
                }
                assert!(!h.has_request(profile.cancel_path()));
                let request = h.take(if path == "attached" {
                    "/v5/order/amend"
                } else {
                    "/v5/position/trading-stop"
                });
                let payload: serde_json::Value = serde_json::from_str(body(&request)).unwrap();
                assert_eq!(payload["category"], profile.category());
                assert_eq!(payload["takeProfit"], "115");
                assert_eq!(
                    payload["tpTriggerBy"], expected,
                    "{profile:?}/{path}/{native}"
                );
            }
        }
    }
}

#[test]
fn new_sl_placements_keep_the_existing_index_to_mark_wire_policy() {
    for profile in PROFILES {
        for path in ["standalone", "attached", "position"] {
            let mut h = ready(profile);
            h.message("/v5/private", &serde_json::json!({"topic":"position","data":[{
                "category":profile.category(),"symbol":profile.symbol(),"side":"Buy","size":if path == "position" {"20"} else {"0"},"avgPrice":"100","markPrice":"100","leverage":"10","unrealisedPnl":"0","positionIdx":0
            }]}).to_string());
            let mut order = serde_json::json!({
                "symbol":profile.symbol(),"type":"stop_market","side":"sell",
                "amount":7,"price":90,"slTriggerType":"index_price"
            });
            if path == "attached" {
                order["type"] = "limit".into();
                order["stopLoss"] = 85.into();
            }
            h.command(Command::PlaceOrders {
                command: 95,
                orders: vec![serde_json::from_value(order).unwrap()],
            });
            let request = if path == "position" {
                h.take("/v5/position/trading-stop")
            } else if h.has_request("/v5/order/create-batch") {
                h.take("/v5/order/create-batch")
            } else {
                h.take("/v5/order/create")
            };
            let payload: serde_json::Value = serde_json::from_str(body(&request)).unwrap();
            let payload = payload.get("request").map_or(&payload, |rows| &rows[0]);
            let field = if path == "standalone" {
                "triggerBy"
            } else {
                "slTriggerBy"
            };
            assert_eq!(payload[field], "MarkPrice", "{profile:?}/{path}");
        }
    }
}

#[test]
fn partial_edits_refuse_filled_or_unprotected_orders_before_cancel() {
    for failure in ["filled", "no-position", "wrong-side"] {
        let (mut h, profile) = dk2_long_partial_last_stop();
        h.message("/v5/private", &serde_json::json!({"topic":"position","data":[{
            "category":"linear","symbol":"BTCUSDT","side":if failure == "wrong-side" {"Sell"} else {"Buy"},"size":if failure == "no-position" {"0"} else {"20"},"avgPrice":"79000","markPrice":"79130","leverage":"10","positionIdx":0
        }]}).to_string());
        if failure == "filled" {
            let mut order = h.engine.store().order("partial").unwrap().clone();
            order.filled = 1.0;
            order.remaining = 6.0;
            h.engine.store_mut().upsert_order(order);
        }
        amend(&mut h, Some(79000.0), None);
        assert!(!h.has_request(profile.cancel_path()), "{failure}");
        assert!(
            h.outcomes
                .contains(&(91, Some(safe_cex_engine::Outcome::NotSent))),
            "{failure}: {:?}",
            h.notices
        );
    }
}

#[test]
fn tp_add_uses_a_known_requested_reference_for_linear_and_inverse() {
    for profile in PROFILES {
        for (typed, expected) in [
            ("mark_price", "MarkPrice"),
            ("last_price", "LastPrice"),
            ("index_price", "IndexPrice"),
        ] {
            let mut h = ready(profile);
            h.message("/v5/private", &serde_json::json!({"topic":"position","data":[{
                "category":profile.category(),"symbol":profile.symbol(),"side":"Buy","size":"20","avgPrice":"100","markPrice":"100","leverage":"10","unrealisedPnl":"0","positionIdx":0
            }]}).to_string());
            h.command(Command::PlaceOrders {command:94, orders:vec![serde_json::from_value(serde_json::json!({"symbol":profile.symbol(),"type":"take_profit_market","side":"sell","amount":0,"price":115,"tpTriggerType":typed})).unwrap()]});
            h.advance(200.0);
            assert!(
                h.has_request("/v5/position/trading-stop"),
                "{profile:?}/{typed}: result={:?}, requests={:?}",
                h.result(94),
                h.requests.iter().map(|r| &r.url).collect::<Vec<_>>()
            );
            let request = h.take("/v5/position/trading-stop");
            let payload: serde_json::Value = serde_json::from_str(body(&request)).unwrap();
            assert_eq!(payload["tpTriggerBy"], expected, "{profile:?}");
        }
    }
}

#[test]
fn attached_sl_amend_preserves_own_native_reference_or_existing_mark_default() {
    use safe_cex_engine::model::StopTriggerType;
    for profile in PROFILES {
        for (native, expected, typed) in [
            (
                Some("MarkPrice"),
                "MarkPrice",
                Some(StopTriggerType::MarkPrice),
            ),
            (
                Some("LastPrice"),
                "LastPrice",
                Some(StopTriggerType::LastPrice),
            ),
            (
                Some("IndexPrice"),
                "IndexPrice",
                Some(StopTriggerType::IndexPrice),
            ),
            (Some("UNKNOWN"), "MarkPrice", None),
            (Some("NEW_NATIVE_TRIGGER"), "MarkPrice", None),
            (Some(""), "MarkPrice", None),
            (None, "MarkPrice", None),
        ] {
            let mut h = ready(profile);
            h.message(
                "/v5/private",
                &serde_json::json!({"topic":"position","data":[{
                    "category":profile.category(),"symbol":profile.symbol(),"side":"Buy","size":"0",
                    "avgPrice":"0","markPrice":"100","leverage":"10","positionIdx":0
                }]})
                .to_string(),
            );
            let mut row = serde_json::json!({
                "category":profile.category(),"symbol":profile.symbol(),"orderId":"sl-parent",
                "side":"Buy","orderType":"Limit","orderStatus":"New","stopOrderType":"Stop",
                "qty":"7","cumExecQty":"0","price":"110","leavesQty":"7",
                "triggerPrice":"110","triggerBy":"LastPrice","stopLoss":"90","positionIdx":0
            });
            if let Some(native) = native {
                row["slTriggerBy"] = native.into();
            }
            h.message(
                "/v5/private",
                &serde_json::json!({"topic":"order","data":[row]}).to_string(),
            );
            assert_eq!(
                h.engine.store().order("sl-parent").unwrap().trigger_type,
                Some(StopTriggerType::LastPrice)
            );
            assert_eq!(
                h.engine
                    .store()
                    .order("sl-parent__stop_loss")
                    .unwrap()
                    .trigger_type,
                typed,
                "{profile:?}/{native:?}"
            );
            h.command(Command::AmendOrder {
                command: 95,
                id: "sl-parent__stop_loss".into(),
                price: Some(85.0),
                amount: None,
            });
            let request = h.take("/v5/order/amend");
            let payload: serde_json::Value = serde_json::from_str(body(&request)).unwrap();
            assert_eq!(payload["category"], profile.category());
            assert_eq!(payload["orderId"], "sl-parent");
            assert_eq!(payload["stopLoss"], "85");
            assert_eq!(payload["slTriggerBy"], expected, "{profile:?}/{native:?}");
            assert!(payload.get("tpTriggerBy").is_none());
            assert!(!h.has_request(profile.cancel_path()));
            assert!(!h.has_request("/v5/position/trading-stop"));
        }
    }
}

#[test]
fn partial_stop_without_mark_refuses_without_adding_another_stop() {
    for profile in PROFILES {
        for kind in ["StopLoss", "TakeProfit"] {
            for mark in [None, Some(0.0), Some(f64::NAN)] {
                let mut h = ready(profile);
                seed(&mut h, profile, "Sell", kind, "LastPrice", false, true);
                h.engine.store_mut().update_order("partial", |order| {
                    order.filled = 0.;
                    order.remaining = order.amount;
                });
                let original = h.engine.store().order("partial").unwrap().clone();
                let mut tickers = h.engine.store().tickers().to_vec();
                if let Some(mark) = mark {
                    for ticker in &mut tickers {
                        ticker.mark = mark;
                    }
                } else {
                    tickers.clear();
                }
                h.engine.store_mut().set_tickers(tickers);
                amend(
                    &mut h,
                    Some(if kind == "StopLoss" { 95. } else { 105. }),
                    None,
                );
                assert_guard_refused(&h, "fresh mark");
                assert!(
                    h.requests
                        .iter()
                        .all(|r| r.method == safe_cex_engine::Method::Get)
                );
                assert_eq!(h.engine.store().order("partial"), Some(&original));
            }
        }
    }
}

#[test]
fn partial_stop_stale_mark_is_not_renewed_by_its_fresh_last_source() {
    // Without this socket's ticker snapshot, a last-only delta cannot attest a mark.
    let profile = PROFILES[0];
    let mut h = ready(profile);
    seed(
        &mut h,
        profile,
        "Sell",
        "StopLoss",
        "LastPrice",
        false,
        true,
    );
    let public = h.socket("/v5/public/linear").unwrap();
    h.event(Event::WsOpened { socket: public });
    h.now += 5001.;
    h.message("/v5/public/linear", r#"{"topic":"tickers.BTCUSDT","type":"delta","data":{"symbol":"BTCUSDT","lastPrice":"100"}}"#);
    assert_eq!(
        h.engine.store().reference_seen_at(
            "BTCUSDT",
            safe_cex_engine::model::StopTriggerType::LastPrice
        ),
        Some(h.now)
    );
    amend(&mut h, Some(95.), None);
    assert_guard_refused(&h, "fresh mark");
}

#[test]
fn partial_stop_accepts_unchanged_mark_from_a_live_ticker_snapshot_lineage() {
    let profile = PROFILES[0];
    let mut h = ready(profile);
    seed(
        &mut h,
        profile,
        "Sell",
        "StopLoss",
        "MarkPrice",
        false,
        true,
    );
    let socket = h.socket("/v5/public/linear").unwrap();
    h.event(Event::WsOpened { socket });
    h.message("/v5/public/linear", r#"{"topic":"tickers.BTCUSDT","type":"snapshot","data":{"symbol":"BTCUSDT","markPrice":"100","lastPrice":"100","indexPrice":"100"}}"#);
    for _ in 0..10 {
        h.now += 1_000.;
        h.message("/v5/public/linear", r#"{"topic":"tickers.BTCUSDT","type":"delta","data":{"symbol":"BTCUSDT","bid1Price":"99"}}"#);
    }
    amend(&mut h, Some(95.), None);
    assert!(h.has_request("/v5/order/amend"), "{:?}", h.done);
}

fn check_unknown_notional_stop(profile: Profile) {
    for value in [20.0, f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
        let mut h = ready(profile);
        seed(
            &mut h,
            profile,
            "Sell",
            "StopLoss",
            "MarkPrice",
            false,
            true,
        );
        h.engine
            .store_mut()
            .update_positions(|p| p.notional = value);
        h.requests.clear();
        h.command(Command::PlaceOrders {
                command: 92,
                orders: vec![serde_json::from_value(serde_json::json!({
                    "symbol":profile.symbol(),"type":"stop_market","side":"sell","amount":7,"price":90,"reduceOnly":true
                })).unwrap()],
            });
        if profile.inverse() && !value.is_finite() {
            assert!(
                h.requests.is_empty(),
                "unknown inverse capacity must refuse: {:?}",
                h.requests
            );
            assert!(h.result(92).unwrap().is_err());
        } else {
            assert!(
                h.requests
                    .iter()
                    .any(|r| r.url.contains("/v5/position/trading-stop"))
            );
        }
    }
}

#[test]
fn unknown_notional_refuses_inverse_stop_selection_before_http() {
    check_unknown_notional_stop(PROFILES[3]);
}
#[test]
fn unknown_notional_refuses_combined_inverse_stop_selection_before_http() {
    check_unknown_notional_stop(PROFILES[4]);
}
#[test]
fn unknown_notional_keeps_linear_stop_selection_in_known_base_units() {
    check_unknown_notional_stop(PROFILES[0]);
}
