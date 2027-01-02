//! Documented PerpetualV2 envelopes and aop_p execution/position payloads.
mod support;
use safe_cex_engine::model::{MarginType, OrderStatus, PositionMode};
use safe_cex_engine::{
    Action, Command, Event, HttpRequest, Notice, RequestId, Response, SocketId, TimerId,
};
use safe_cex_venue_phemex::PhemexPerpetuals;
use support::{Options, PreparedEngine as Engine};
/// Native cadence of the venue's recurring account poll; policy scales it.
const POLL_MS: f64 = 2_000.0;

const NOW: f64 = 1_700_000_000_000.;
const PRODUCTS: &str = r#"{"code":0,"data":{"perpProductsV2":[{"symbol":"BTCUSDT","type":"PerpetualV2","settleCurrency":"USDT","baseCurrency":"BTC","quoteCurrency":"USDT","qtyStepSize":"0.001","tickSize":"0.1","maxOrderQtyRq":"1000","maxLeverage":"100"},{"symbol":"ETHUSDC","type":"PerpetualV2","settleCurrency":"USDC","baseCurrency":"ETH","quoteCurrency":"USDC","qtyStepSize":"0.001","tickSize":"0.1","maxOrderQtyRq":"1000","maxLeverage":"100"}]}}"#;
const DAILY: &str = r#"{"result":[{"symbol":"BTCUSDT","bidRp":"69999","askRp":"70001","lastRp":"70000","markRp":"70000","indexRp":"70000","openRp":"69000","openInterestRv":"100","fundingRateRr":"0","volumeRq":"10"},{"symbol":"ETHUSDC","bidRp":"1999","askRp":"2001","lastRp":"2000","markRp":"2000","indexRp":"2000","openRp":"1900","openInterestRv":"100","fundingRateRr":"0","volumeRq":"10"}]}"#;
const BTC: &str = r#"{"symbol":"BTCUSDT","currency":"USDT","posMode":"OneWay","posSide":"Merged","side":"Buy","size":"0.01","leverageRr":"-20","avgEntryPriceRp":"69000","liquidationPriceRp":"50000","transactTimeNs":1700000000000000000}"#;
const ETH: &str = r#"{"symbol":"ETHUSDC","currency":"USDC","posMode":"Hedged","posSide":"Long","side":"Buy","size":"1","leverageRr":"10","avgEntryPriceRp":"1900","liquidationPriceRp":"1000","transactTimeNs":1700000000000000000}"#;
const FLAT: &str = r#"{"symbol":"BTCUSDT","currency":"USDT","posMode":"OneWay","posSide":"Merged","size":"0","leverageRr":"-30"}"#;
fn execution_rows(frame: &[u8], expected_count: usize) -> &[u8] {
    let mut at = 16;
    while at < frame.len() {
        let kind = u16::from_le_bytes(frame[at..at + 2].try_into().unwrap());
        let length = u32::from_le_bytes(frame[at + 4..at + 8].try_into().unwrap()) as usize;
        if kind == safe_cex_engine::wire::section::FILLS {
            assert_eq!(
                u16::from_le_bytes(frame[at + 2..at + 4].try_into().unwrap()),
                2
            );
            let payload = &frame[at + 8..at + 8 + length];
            let count = u32::from_le_bytes(payload[..4].try_into().unwrap()) as usize;
            assert_eq!(count, expected_count);
            let rows = (4 + 12 * count).next_multiple_of(8);
            return &payload[rows..rows + 16 * count];
        }
        at += 8 + length;
    }
    panic!("missing execution fills");
}
fn requests(actions: &[Action]) -> Vec<HttpRequest> {
    actions
        .iter()
        .filter_map(|a| {
            if let Action::Http(r) = a {
                Some(r.clone())
            } else {
                None
            }
        })
        .collect()
}
fn response(e: &mut Engine<PhemexPerpetuals>, now: f64, id: RequestId, status: u16, body: &str) {
    e.handle(
        now,
        Event::HttpResponse {
            request: id,
            response: Response {
                status,
                headers: "",
                body,
            },
        },
    );
}
fn request(actions: &[Action], query: &str) -> HttpRequest {
    requests(actions)
        .into_iter()
        .find(|r| r.url.contains(query))
        .unwrap()
}
fn envelope(currency: &str, total: f64, used: f64, rows: &str) -> String {
    format!(
        r#"{{"code":0,"data":{{"account":{{"currency":"{currency}","accountBalanceRv":"{total}","totalUsedBalanceRv":"{used}"}},"positions":[{rows}]}}}}"#
    )
}
fn started() -> (Engine<PhemexPerpetuals>, Vec<Action>, SocketId) {
    let mut e = support::prepared_engine(Options {
        key: Some("key".into()),
        secret: Some("secret".into()),
        ..Options::default()
    });
    e.start(NOW);
    let a: Vec<_> = e.drain_actions().collect();
    response(&mut e, NOW, request(&a, "products").id, 200, PRODUCTS);
    let mut a: Vec<_> = e.drain_actions().collect();
    response(&mut e, NOW, request(&a, "24hr/all").id, 200, DAILY);
    a.extend(e.drain_actions());
    let socket = a
        .iter()
        .filter_map(|a| {
            if let Action::WsConnect {
                socket,
                channel: Some(safe_cex_engine::SocketChannel::Private),
                ..
            } = a
            {
                Some(*socket)
            } else {
                None
            }
        })
        .next_back()
        .unwrap();
    (e, a, socket)
}
fn seed(e: &mut Engine<PhemexPerpetuals>, actions: &[Action]) {
    response(
        e,
        NOW,
        request(actions, "currency=USDT").id,
        200,
        &envelope("USDT", 1000., 69., BTC),
    );
    response(
        e,
        NOW,
        request(actions, "currency=USDC").id,
        200,
        &envelope("USDC", 200., 19., ETH),
    );
}
fn listed<'a>(
    e: &'a Engine<PhemexPerpetuals>,
    currency: &str,
) -> Option<&'a safe_cex_engine::model::Balance> {
    let rows = e.store().currency_balances().unwrap_or_default();
    let row = rows.iter().find(|row| row.currency == currency)?;
    Some(&row.balance)
}
fn authenticate(e: &mut Engine<PhemexPerpetuals>, socket: SocketId) {
    e.handle(NOW, Event::WsOpened { socket });
    e.handle(
        NOW,
        Event::WsMessage {
            socket,
            text: r#"{"id":999,"error":null,"result":{"status":"success"}}"#,
        },
    );
}
fn ws(e: &mut Engine<PhemexPerpetuals>, socket: SocketId, text: &str) {
    e.handle(NOW + 100., Event::WsMessage { socket, text });
}
fn timer(actions: &[Action], at: f64) -> TimerId {
    actions
        .iter()
        .filter_map(|a| {
            if let Action::SetTimer { timer, at_ms } = a {
                (*at_ms == at && !actions.iter().any(|action| matches!(action, Action::ClearTimer { timer:cleared } if cleared==timer))).then_some(*timer)
            } else {
                None
            }
        })
        .next_back()
        .unwrap()
}
fn order(status: &str, time: u64) -> String {
    format!(
        r#"{{"orderID":"one","symbol":"BTCUSDT","side":"Buy","posSide":"Merged","ordType":"Limit","ordStatus":"{status}","orderQty":"0.3","cumQty":"0","leavesQty":"0.3","priceRp":"69000","timeInForce":"PostOnly","transactTimeNs":{time}}}"#
    )
}
fn push_orders(
    e: &mut Engine<PhemexPerpetuals>,
    socket: SocketId,
    kind: &str,
    sequence: u64,
    rows: &str,
) {
    ws(
        e,
        socket,
        &format!(r#"{{"type":"{kind}","sequence":{sequence},"orders_p":[{rows}]}}"#),
    );
}
#[test]
fn rest_and_ws_balance_conventions_match_across_currencies_and_pnl_signs() {
    use safe_cex_engine::model::Balance;
    for (btc_pnl, eth_pnl) in [(10., 100.), (-10., -100.), (10., -100.), (-10., 100.)] {
        let (mut e, a, socket) = started();
        let btc = BTC.replace("69000", if btc_pnl > 0. { "69000" } else { "71000" });
        let eth = ETH.replace("1900", if eth_pnl > 0. { "1900" } else { "2100" });
        response(
            &mut e,
            NOW,
            request(&a, "currency=USDT").id,
            200,
            &envelope("USDT", 1000., 69., &btc),
        );
        assert_eq!(
            listed(&e, "USDT").unwrap(),
            &Balance {
                total: 1000. - btc_pnl,
                free: 931.,
                used: 69.,
                upnl: btc_pnl,
            }
        );
        response(
            &mut e,
            NOW,
            request(&a, "currency=USDC").id,
            200,
            &envelope("USDC", 200., 19., &eth),
        );
        let expected = Balance {
            total: 1200. - btc_pnl - eth_pnl,
            free: 1112.,
            used: 88.,
            upnl: btc_pnl + eth_pnl,
        };
        assert_eq!(e.store().balance(), &expected);
        authenticate(&mut e, socket);
        ws(
            &mut e,
            socket,
            r#"{"timestamp":1700000001000000000,"accounts_p":[{"currency":"USDT","accountBalanceRv":"1000","totalUsedBalanceRv":"69"},{"currency":"USDC","accountBalanceRv":"200","totalUsedBalanceRv":"19"}]}"#,
        );
        assert_eq!(e.store().balance(), &expected);
        // A fresh periodic REST snapshot after that push has equivalent values.
        let a = refresh(&mut e, NOW + 2000.);
        for (currency, total, used, row) in [("USDT", 1000., 69., &btc), ("USDC", 200., 19., &eth)]
        {
            response(
                &mut e,
                NOW + 2000.,
                request(&a, &format!("currency={currency}")).id,
                200,
                &envelope(currency, total, used, row),
            );
        }
        assert_eq!(e.store().balance(), &expected);
        let a = refresh(&mut e, NOW + 4000.);
        response(
            &mut e,
            NOW + 4000.,
            request(&a, "currency=USDT").id,
            200,
            &envelope("USDT", 1100., 69., &btc),
        );
        response(
            &mut e,
            NOW + 4000.,
            request(&a, "currency=USDC").id,
            503,
            "unavailable",
        );
        assert_eq!(
            e.store().balance(),
            &Balance {
                total: expected.total + 100.,
                free: expected.free + 100.,
                ..expected
            }
        );
        assert_eq!(e.store().positions().len(), 2);
    }
}

#[test]
fn rest_and_account_push_publish_per_currency_balances() {
    use safe_cex_engine::model::{Balance, CurrencyBalance};
    let currency = |currency: &str, total: f64, used: f64, free: f64, upnl: f64| CurrencyBalance {
        currency: currency.into(),
        balance: Balance {
            total,
            used,
            free,
            upnl,
        },
    };
    let (mut e, a, socket) = started();
    seed(&mut e, &a);
    let usdc = currency("USDC", 100., 19., 181., 100.);
    assert_eq!(
        e.store().currency_balances().unwrap(),
        &[usdc.clone(), currency("USDT", 990., 69., 931., 10.)]
    );
    authenticate(&mut e, socket);
    // The negative-used USDC row is rejected; only USDT moves.
    ws(
        &mut e,
        socket,
        r#"{"timestamp":1700000001000000000,"accounts_p":[{"currency":"USDT","accountBalanceRv":"1100","totalUsedBalanceRv":"70"},{"currency":"USDC","accountBalanceRv":"5","totalUsedBalanceRv":"-1"}]}"#,
    );
    assert_eq!(
        e.store().currency_balances().unwrap(),
        &[usdc, currency("USDT", 1090., 70., 1030., 10.)]
    );
    assert_eq!(e.store().balance().total, 1190.);
}

#[test]
fn independent_currency_failure_keeps_prior_slice_and_flat_settings() {
    let (mut e, a, _) = started();
    seed(&mut e, &a);
    assert_eq!(e.store().balance().total, 1090.);
    assert_eq!(e.store().balance().upnl, 110.);
    assert_eq!(e.store().positions().len(), 2);
    assert_eq!(
        e.store().position("BTCUSDT").unwrap().position_mode,
        Some(PositionMode::Oneway)
    );
    assert_eq!(
        e.store().position("ETHUSDC:long").unwrap().margin_type,
        Some(MarginType::Isolated)
    );
    let a: Vec<_> = e.drain_actions().collect();
    e.handle(
        NOW + 2000.,
        Event::TimerFired {
            timer: timer(&a, NOW + 2000.),
        },
    );
    let a: Vec<_> = e.drain_actions().collect();
    response(
        &mut e,
        NOW + 2000.,
        request(&a, "currency=USDT").id,
        200,
        &envelope("USDT", 500., 0., FLAT),
    );
    response(
        &mut e,
        NOW + 2000.,
        request(&a, "currency=USDC").id,
        503,
        "unavailable",
    );
    assert_eq!(e.store().balance().total, 600.);
    assert_eq!(e.store().positions().len(), 1);
    assert_eq!(e.store().positions()[0].symbol, "ETHUSDC");
    assert_eq!(e.store().setting("BTCUSDT").unwrap().leverage, 30.);
    assert_eq!(
        e.store().setting("BTCUSDT").unwrap().margin_type,
        Some(MarginType::Cross)
    );
}
#[test]
fn streamed_partial_success_never_publishes_before_valid_envelope() {
    let (mut e, a, _) = started();
    let r = request(&a, "currency=USDT");
    e.handle(
        NOW,
        Event::HttpStart {
            request: r.id,
            status: 200,
            headers: "",
        },
    );
    e.handle(
        NOW,
        Event::HttpChunk {
            request: r.id,
            data: format!(r#"{{"data":{{"positions":[{BTC}]}}"#).as_bytes(),
        },
    );
    assert!(e.store().positions().is_empty());
    e.handle(
        NOW,
        Event::HttpFailed {
            request: r.id,
            error: "broken stream",
        },
    );
    assert!(e.store().positions().is_empty());
    response(
        &mut e,
        NOW,
        request(&a, "currency=USDC").id,
        200,
        &envelope("USDC", 200., 19., ETH),
    );
    assert_eq!(listed(&e, "USDC").unwrap().total, 100.);
    assert_eq!(listed(&e, "USDT"), None);
    assert_eq!(e.store().positions()[0].symbol, "ETHUSDC");
}
#[test]
fn missing_positions_is_failure_but_a_bad_row_keeps_the_slice_balance() {
    let (mut e, a, _) = started();
    response(
        &mut e,
        NOW,
        request(&a, "currency=USDT").id,
        200,
        r#"{"code":0,"data":{"account":{"currency":"USDT","accountBalanceRv":"1000","totalUsedBalanceRv":"0"}}}"#,
    );
    assert!(!e.store().loaded().positions);
    assert_eq!(e.store().currency_balances(), None);
    // A NaN row skips only that symbol; the USDC balance still updates.
    response(
        &mut e,
        NOW,
        request(&a, "currency=USDC").id,
        200,
        &envelope("USDC", 200., 19., &ETH.replace("\"1\"", "\"NaN\"")),
    );
    assert!(e.store().position("ETHUSDC").is_none());
    assert_eq!(listed(&e, "USDC").unwrap().used, 19.);
}
#[test]
fn bad_position_row_keeps_the_stored_position_and_still_refreshes_the_balance() {
    let (mut e, a, _) = started();
    seed(&mut e, &a);
    let held = e.store().position("BTCUSDT").unwrap().contracts;
    let refresh = refresh(&mut e, NOW + 2_000.);
    response(
        &mut e,
        NOW + 2_000.,
        request(&refresh, "currency=USDT").id,
        200,
        &envelope("USDT", 5000., 77., &BTC.replace("69000", "0")),
    );
    assert_eq!(e.store().position("BTCUSDT").unwrap().contracts, held);
    assert_eq!(e.store().balance().used, 77. + 19.);
}
#[test]
fn private_auth_snapshot_and_triggered_are_nonterminal() {
    let (mut e, a, s) = started();
    seed(&mut e, &a);
    authenticate(&mut e, s);
    let a: Vec<_> = e.drain_actions().collect();
    assert!(
        a.iter()
            .any(|a| matches!(a,Action::WsSend{text,..}if text.contains("aop_p.subscribe")))
    );
    push_orders(
        &mut e,
        s,
        "snapshot",
        1,
        &order("New", 1_700_000_000_000_000_001),
    );
    let loaded = e.store().loaded();
    assert!(
        loaded.orders && loaded.balance && loaded.positions && loaded.markets && loaded.tickers
    );
    assert_eq!(e.store().order("one").unwrap().status, OrderStatus::Open);
    push_orders(
        &mut e,
        s,
        "incremental",
        2,
        &order("Triggered", 1_700_000_000_000_000_002),
    );
    assert_eq!(e.store().order("one").unwrap().status, OrderStatus::Closed);
    push_orders(
        &mut e,
        s,
        "incremental",
        3,
        &order("New", 1_700_000_000_000_000_003),
    );
    assert_eq!(e.store().order("one").unwrap().status, OrderStatus::Open);
    push_orders(
        &mut e,
        s,
        "incremental",
        4,
        &order("Filled", 1_700_000_000_000_000_004),
    );
    push_orders(
        &mut e,
        s,
        "incremental",
        5,
        &order("New", 1_700_000_000_000_000_005),
    );
    assert_eq!(e.store().order("one").unwrap().status, OrderStatus::Closed);
}
#[test]
fn execution_fills_deduplicate_individually_even_after_terminal_row() {
    let (mut e, _, s) = started();
    authenticate(&mut e, s);
    push_orders(&mut e, s, "snapshot", 1, "");
    let first=order("Filled",1_700_000_000_000_000_001).replace("\"cumQty\":\"0\"",r#""cumQty":"0.3","execID":"exec-1","execQty":"0.1","execPriceRp":"69000","tradeType":"Trade""#);
    let second = first
        .replace("exec-1", "exec-2")
        .replace("\"execQty\":\"0.1\"", "\"execQty\":\"0.2\"")
        .replace("\"execPriceRp\":\"69000\"", "\"execPriceRp\":\"69100\"");
    push_orders(&mut e, s, "incremental", 2, &format!("{first},{second}"));
    push_orders(&mut e, s, "incremental", 3, &format!("{first},{second}"));
    // Fills travel with their orders: the book-cadence flush carries both.
    let frame = e.take_market_frame(NOW).unwrap();
    let data = execution_rows(frame, 2);
    assert_eq!(f64::from_le_bytes(data[..8].try_into().unwrap()), 69000.);
    assert_eq!(f64::from_le_bytes(data[8..16].try_into().unwrap()), 0.1);
    assert_eq!(f64::from_le_bytes(data[16..24].try_into().unwrap()), 69100.);
    assert_eq!(f64::from_le_bytes(data[24..].try_into().unwrap()), 0.2);
}
#[test]
fn newer_private_position_prevents_inflight_rest_rollback() {
    let (mut e, a, s) = started();
    authenticate(&mut e, s);
    ws(
        &mut e,
        s,
        &format!(
            r#"{{"sequence":1,"positions_p":[{}]}}"#,
            BTC.replace("0.01", "0.02")
        ),
    );
    assert_eq!(e.store().position("BTCUSDT").unwrap().contracts, 0.02);
    seed(&mut e, &a);
    assert_eq!(e.store().position("BTCUSDT").unwrap().contracts, 0.02);
    assert_eq!(e.store().position("ETHUSDC:long").unwrap().contracts, 1.);
}
#[test]
fn older_private_zero_cannot_close_fresher_rest_position() {
    let (mut e, a, s) = started();
    seed(&mut e, &a);
    authenticate(&mut e, s);
    ws(
        &mut e,
        s,
        &format!(
            r#"{{"sequence":1,"positions_p":[{}]}}"#,
            BTC.replace("0.01", "0")
                .replace("1700000000000000000", "1699999999999999999")
        ),
    );
    assert_eq!(e.store().position("BTCUSDT").unwrap().contracts, 0.01);
}
#[test]
fn deadline_revokes_late_generation_and_starts_fresh_reads() {
    let (mut e, a, _) = started();
    let expired = request(&a, "currency=USDC");
    response(
        &mut e,
        NOW,
        request(&a, "currency=USDT").id,
        200,
        &envelope("USDT", 1000., 69., BTC),
    );
    e.handle(
        NOW + 20000.,
        Event::TimerFired {
            timer: timer(&a, NOW + 20000.),
        },
    );
    response(
        &mut e,
        NOW + 20001.,
        expired.id,
        200,
        &envelope("USDC", 999., 0., ETH),
    );
    assert_eq!(listed(&e, "USDT").unwrap().total, 990.);
    assert_eq!(listed(&e, "USDC"), None);
    let a: Vec<_> = e.drain_actions().collect();
    e.handle(
        NOW + 22000.,
        Event::TimerFired {
            timer: timer(&a, NOW + 22000.),
        },
    );
    let a: Vec<_> = e.drain_actions().collect();
    assert_eq!(requests(&a).len(), 2);
    response(
        &mut e,
        NOW + 22000.,
        request(&a, "currency=USDC").id,
        200,
        &envelope("USDC", 200., 19., ETH),
    );
    assert_eq!(e.store().balance().total, 1090.);
}
#[test]
fn dead_private_socket_reconnects_and_auth_uses_fresh_expiry() {
    let (mut e, _, s) = started();
    e.handle(NOW, Event::WsOpened { socket: s });
    e.handle(
        NOW,
        Event::WsMessage {
            socket: s,
            text: r#"{"id":999,"error":null,"result":{"status":"success"}}"#,
        },
    );
    let a: Vec<_> = e.drain_actions().collect();
    let mut next = timer(&a, NOW + 5000.);
    for delta in [5000., 10000.] {
        e.handle(NOW + delta, Event::TimerFired { timer: next });
        let a: Vec<_> = e.drain_actions().collect();
        assert!(
            a.iter()
                .any(|a| matches!(a,Action::WsSend{text,..}if text.contains("server.ping")))
        );
        next = timer(
            &a,
            NOW + if delta < 10000. {
                delta + 5000.
            } else {
                12500.
            },
        );
    }
    e.handle(NOW + 12500., Event::TimerFired { timer: next });
    let a: Vec<_> = e.drain_actions().collect();
    assert!(
        a.iter()
            .any(|a| matches!(a,Action::WsClose{socket}if *socket==s))
    );
    let (reconnect, at) = a
        .iter()
        .find_map(|a| match a {
            Action::SetTimer { timer, at_ms } if (NOW + 13250. ..=NOW + 13500.).contains(at_ms) => {
                Some((*timer, *at_ms))
            }
            _ => None,
        })
        .unwrap();
    e.handle(at, Event::TimerFired { timer: reconnect });
    let a: Vec<_> = e.drain_actions().collect();
    let fresh = a
        .iter()
        .find_map(|a| {
            if let Action::WsConnect {
                socket,
                channel: Some(safe_cex_engine::SocketChannel::Private),
                ..
            } = a
            {
                Some(*socket)
            } else {
                None
            }
        })
        .unwrap();
    assert_ne!(s, fresh);
    e.handle(at, Event::WsOpened { socket: fresh });
    let expiry = (((at + 60_000.) / 1000.) + 0.5).floor().to_string();
    assert!(
        e.drain_actions()
            .any(|a| matches!(a,Action::WsSend{text,..}if text.contains(&expiry)))
    );
}

#[test]
fn documented_dual_qty_bootstrap_loads_all_private_flags() {
    let (mut e, a, s) = started();
    seed(&mut e, &a);
    authenticate(&mut e, s);
    let row = order("New", 4_000_000_000_000_000_000).replace(
        "\"orderQty\":\"0.3\"",
        r#""orderQty":"0.3","orderQtyRq":"0.3","cumQtyRq":"0","leavesQtyRq":"0.3""#,
    );
    push_orders(&mut e, s, "snapshot", 1, &row);
    assert_eq!(e.store().orders().len(), 1);
    let loaded = e.store().loaded();
    assert!(
        loaded.orders && loaded.positions && loaded.balance && loaded.markets && loaded.tickers
    );
}
#[test]
fn malformed_snapshot_cannot_poison_terminal_cache_or_sequence() {
    let (mut e, _, s) = started();
    authenticate(&mut e, s);
    let malformed = order("New", 100)
        .replace("\"one\"", "\"bad\"")
        .replace("\"orderQty\":\"0.3\"", "\"orderQty\":\"-1\"");
    push_orders(
        &mut e,
        s,
        "snapshot",
        1,
        &format!("{},{}", order("Filled", 100), malformed),
    );
    assert!(!e.store().loaded().orders);
    push_orders(&mut e, s, "snapshot", 1, &order("New", 101));
    assert_eq!(e.store().order("one").unwrap().status, OrderStatus::Open);
}
#[test]
fn stale_balance_without_sequence_does_not_undo_newer_account_frame() {
    let (mut e, a, s) = started();
    seed(&mut e, &a);
    authenticate(&mut e, s);
    ws(
        &mut e,
        s,
        r#"{"timestamp":1700000000000000100,"accounts_p":[{"currency":"USDT","accountBalanceRv":"2000","totalUsedBalanceRv":"10"}]}"#,
    );
    let newer = e.store().balance().clone();
    ws(
        &mut e,
        s,
        r#"{"timestamp":1700000000000000099,"accounts_p":[{"currency":"USDT","accountBalanceRv":"100","totalUsedBalanceRv":"1"}]}"#,
    );
    assert_eq!(e.store().balance(), &newer);
}
fn amend(e: &mut Engine<PhemexPerpetuals>) -> Vec<Action> {
    e.drain_actions().for_each(drop);
    e.handle(
        NOW + 200.,
        Event::Command(Command::AmendOrder {
            command: 99,
            id: "one".into(),
            price: Some(69010.),
            amount: None,
        }),
    );
    e.drain_actions().collect()
}
#[test]
fn complete_fill_row_reconciles_order_and_keeps_future_amends_available() {
    let (mut e, a, s) = started();
    seed(&mut e, &a);
    authenticate(&mut e, s);
    push_orders(&mut e, s, "snapshot", 1, &order("New", 1));
    let filled=order("PartiallyFilled",2).replace("\"cumQty\":\"0\"",r#""cumQty":"0.1","execID":"fill-one","execQty":"0.1","execPriceRp":"69000","tradeType":"Trade""#).replace("\"leavesQty\":\"0.3\"","\"leavesQty\":\"0.2\"");
    push_orders(&mut e, s, "incremental", 2, &filled);
    assert_eq!(e.store().order("one").unwrap().filled, 0.1);
    assert!(
        requests(&amend(&mut e))
            .iter()
            .any(|r| r.method != safe_cex_engine::Method::Get)
    );
}
// AGT-83: the native execID is the fill identity; the order id is kept for attribution.
#[test]
fn exec_id_is_the_fill_identity_and_equal_partials_stay_distinct() {
    let (mut e, a, s) = started();
    seed(&mut e, &a);
    authenticate(&mut e, s);
    push_orders(&mut e, s, "snapshot", 1, &order("New", 1));
    e.take_frame(NOW);
    for (sequence, exec, cumulative, leaves) in
        [(2, "exec-1", "0.1", "0.2"), (3, "exec-2", "0.2", "0.1")]
    {
        let row = order("PartiallyFilled", sequence)
            .replace(
                "\"cumQty\":\"0\"",
                &format!(r#""cumQty":"{cumulative}","execID":"{exec}","execQty":"0.1","execPriceRp":"69000","tradeType":"Trade""#),
            )
            .replace("\"leavesQty\":\"0.3\"", &format!("\"leavesQty\":\"{leaves}\""));
        push_orders(&mut e, s, "incremental", sequence, &row);
    }
    let identities: Vec<_> = safe_cex_engine::wire::fills(e.take_frame(NOW).unwrap())
        .unwrap()
        .into_iter()
        .map(|fill| (fill.id, fill.order_id, fill.amount))
        .collect();
    assert_eq!(
        identities,
        ["exec-1", "exec-2"].map(|id| (Some(id.to_owned()), "one".to_owned(), 0.1))
    );
}
#[test]
fn incomplete_fill_blocks_amend_until_same_order_cumulative_update() {
    let (mut e, a, s) = started();
    seed(&mut e, &a);
    authenticate(&mut e, s);
    push_orders(&mut e, s, "snapshot", 1, &order("New", 1));
    let filled = order("PartiallyFilled", 2)
        .replace(
            "\"cumQty\":\"0\",",
            r#""execID":"fill-one","execQty":"0.1","execPriceRp":"69000","tradeType":"Trade","#,
        )
        .replace("\"leavesQty\":\"0.3\",", "");
    push_orders(&mut e, s, "incremental", 2, &filled);
    let actions = amend(&mut e);
    assert!(requests(&actions).is_empty());
    assert!(actions.iter().any(|a| matches!(
        a,
        Action::Notice(Notice::CommandFailed { error, .. })
            if error.outcome == Some(safe_cex_engine::Outcome::NotSent)
    )));
    let cumulative = order("PartiallyFilled", 3)
        .replace("\"cumQty\":\"0\"", "\"cumQty\":\"0.1\"")
        .replace("\"leavesQty\":\"0.3\"", "\"leavesQty\":\"0.2\"");
    push_orders(&mut e, s, "incremental", 3, &cumulative);
    assert!(
        requests(&amend(&mut e))
            .iter()
            .any(|r| r.method != safe_cex_engine::Method::Get)
    );
}

#[test]
fn native_versions_take_precedence_over_fresh_outer_timestamp() {
    let (mut e, a, s) = started();
    seed(&mut e, &a);
    authenticate(&mut e, s);
    push_orders(&mut e, s, "snapshot", 1, &order("New", 100));
    push_orders(
        &mut e,
        s,
        "incremental",
        2,
        &order("New", 200).replace("69000", "70000"),
    );
    let stale_position = BTC
        .replace("0.01", "0")
        .replace("1700000000000000000", "1699999999999999999");
    ws(
        &mut e,
        s,
        &format!(
            r#"{{"sequence":3,"timestamp":1700000000000000300,"orders_p":[{}],"positions_p":[{stale_position}]}}"#,
            order("New", 100)
        ),
    );
    assert_eq!(e.store().order("one").unwrap().price, 70000.);
    assert_eq!(e.store().position("BTCUSDT").unwrap().contracts, 0.01);
}

#[test]
fn stale_hedge_leg_cannot_supply_context_to_a_fresh_opposite_leg() {
    let base = 1_700_000_000_000_000_000u64;
    let long = |leverage: u32, version: u64| {
        BTC.replace("OneWay", "Hedged")
            .replace("Merged", "Long")
            .replace("\"-20\"", &format!("\"{leverage}\""))
            .replace(&base.to_string(), &version.to_string())
    };
    // A row may be stale against a previous frame or against an earlier row
    // in this same frame. Neither can change the accepted opposite-side rail.
    for same_frame in [false, true] {
        let (mut e, a, socket) = started();
        let seed_long = long(
            if same_frame { 10 } else { 20 },
            base + if same_frame { 50 } else { 300 },
        );
        response(
            &mut e,
            NOW,
            request(&a, "currency=USDT").id,
            200,
            &envelope("USDT", 1000., 69., &seed_long),
        );
        response(
            &mut e,
            NOW,
            request(&a, "currency=USDC").id,
            200,
            &envelope("USDC", 200., 19., ETH),
        );
        authenticate(&mut e, socket);
        let stale_long = long(5, base + 100);
        let fresh_short = long(15, base + 400)
            .replace("\"Long\"", "\"Short\"")
            .replace("\"Buy\"", "\"Sell\"");
        let rows = if same_frame {
            format!("{},{stale_long},{fresh_short}", long(20, base + 300))
        } else {
            format!("{stale_long},{fresh_short}")
        };
        ws(
            &mut e,
            socket,
            &format!(r#"{{"sequence":1,"positions_p":[{rows}]}}"#),
        );
        assert_eq!(e.store().position("BTCUSDT:long").unwrap().leverage, 20.);
        assert_eq!(e.store().position("BTCUSDT:short").unwrap().leverage, 15.);
        assert_eq!(e.store().setting("BTCUSDT").unwrap().leverage, 20.);
        assert_eq!(
            e.store().setting("BTCUSDT").unwrap().margin_type,
            Some(MarginType::Isolated)
        );
    }
}

#[test]
fn untimestamped_flat_cannot_erase_a_new_live_row_in_the_same_frame() {
    let (mut e, actions, socket) = started();
    response(
        &mut e,
        NOW,
        request(&actions, "currency=USDT").id,
        200,
        &envelope("USDT", 1000., 0., ""),
    );
    response(
        &mut e,
        NOW,
        request(&actions, "currency=USDC").id,
        200,
        &envelope("USDC", 200., 19., ETH),
    );
    authenticate(&mut e, socket);
    ws(
        &mut e,
        socket,
        &format!(r#"{{"sequence":1,"positions_p":[{BTC},{FLAT}]}}"#),
    );
    assert_eq!(e.store().position("BTCUSDT").unwrap().contracts, 0.01);
    assert_eq!(e.store().position("BTCUSDT").unwrap().leverage, 20.);
    assert_eq!(e.store().setting("BTCUSDT").unwrap().leverage, 20.);
}

#[test]
fn rejected_position_cannot_supply_the_only_mode_for_snapshot_authority() {
    let (mut e, _, socket) = started();
    authenticate(&mut e, socket);
    let long = BTC
        .replace("OneWay", "Hedged")
        .replace("Merged", "Long")
        .replace("1700000000000000000", "0");
    let short = long
        .replace("\"posMode\":\"Hedged\",", "")
        .replace("\"Long\"", "\"Short\"")
        .replace("\"Buy\"", "\"Sell\"")
        .replace("\"transactTimeNs\":0", "\"transactTimeNs\":2");
    ws(
        &mut e,
        socket,
        &format!(
            r#"{{"type":"snapshot","sequence":1,"orders_p":[],"positions_p":[{long},{short}]}}"#
        ),
    );
    // The rest of the frame applies, but the unmodelled leg borrows no mode.
    assert!(e.store().loaded().orders);
    assert!(e.store().positions().is_empty());
    assert!(e.store().setting("BTCUSDT").is_none());
    let corrected_long = long.replace("\"transactTimeNs\":0", "\"transactTimeNs\":1");
    let corrected_short = short.replace("\"posSide\"", "\"posMode\":\"Hedged\",\"posSide\"");
    ws(
        &mut e,
        socket,
        &format!(
            r#"{{"type":"incremental","sequence":2,"positions_p":[{corrected_long},{corrected_short}]}}"#
        ),
    );
    assert_eq!(e.store().positions().len(), 2);
}

fn refresh(e: &mut Engine<PhemexPerpetuals>, at: f64) -> Vec<Action> {
    let actions: Vec<_> = e.drain_actions().collect();
    e.handle(
        at,
        Event::TimerFired {
            timer: timer(&actions, at),
        },
    );
    e.drain_actions().collect()
}

#[test]
fn complete_rest_omission_fences_same_version_ws_but_allows_old_active_rest() {
    // Native exchange timestamps need not agree with the local clock. Both an
    // ordinary clock and a future exchange clock must fence omitted positions.
    for timestamp in ["1700000000000000000", "4000000000000000000"] {
        let (mut e, a, s) = started();
        let btc = BTC.replace("1700000000000000000", timestamp);
        response(
            &mut e,
            NOW,
            request(&a, "currency=USDT").id,
            200,
            &envelope("USDT", 1000., 69., &btc),
        );
        response(
            &mut e,
            NOW,
            request(&a, "currency=USDC").id,
            200,
            &envelope("USDC", 200., 19., ETH),
        );
        authenticate(&mut e, s);
        let a = refresh(&mut e, NOW + 2000.);
        response(
            &mut e,
            NOW + 2000.,
            request(&a, "currency=USDT").id,
            200,
            &envelope("USDT", 1000., 0., ""),
        );
        response(
            &mut e,
            NOW + 2000.,
            request(&a, "currency=USDC").id,
            200,
            &envelope("USDC", 200., 19., ETH),
        );
        assert!(e.store().position("BTCUSDT").is_none());
        ws(
            &mut e,
            s,
            &format!(r#"{{"sequence":1,"positions_p":[{btc}]}}"#),
        );
        assert!(
            e.store().position("BTCUSDT").is_none(),
            "stale omitted position reopened"
        );
        let a = refresh(&mut e, NOW + 4000.);
        response(
            &mut e,
            NOW + 4000.,
            request(&a, "currency=USDT").id,
            200,
            &envelope("USDT", 1000., 69., &btc),
        );
        response(
            &mut e,
            NOW + 4000.,
            request(&a, "currency=USDC").id,
            200,
            &envelope("USDC", 200., 19., ETH),
        );
        assert_eq!(
            e.store().position("BTCUSDT").unwrap().contracts,
            0.01,
            "authoritative REST must accept genuinely active old native timestamps"
        );
    }
}

#[test]
fn invalid_semantic_rows_are_skipped_without_blocking_the_frame() {
    for bad_row in [
        format!(r#""positions_p":[{}]"#, BTC.replace("69000", "0")),
        r#""accounts_p":[{"currency":"USDT","accountBalanceRv":"9000","totalUsedBalanceRv":"-1"}]"#
            .into(),
    ] {
        let (mut e, a, s) = started();
        seed(&mut e, &a);
        authenticate(&mut e, s);
        let balance = e.store().balance().clone();
        ws(
            &mut e,
            s,
            &format!(r#"{{"type":"snapshot","sequence":1,"orders_p":[],{bad_row}}}"#),
        );
        // The bad row is skipped; the frame (here the order snapshot) still applies.
        assert!(e.store().loaded().orders);
        assert_eq!(e.store().balance(), &balance);
        assert_eq!(e.store().position("BTCUSDT").unwrap().contracts, 0.01);
        ws(
            &mut e,
            s,
            &format!(
                r#"{{"type":"incremental","sequence":2,"orders_p":[{}],"positions_p":[{}]}}"#,
                order("New", 1),
                BTC.replace("0.01", "0.02")
                    .replace("1700000000000000000", "1700000000000000009")
            ),
        );
        assert_eq!(e.store().order("one").unwrap().status, OrderStatus::Open);
        assert_eq!(e.store().position("BTCUSDT").unwrap().contracts, 0.02);
    }
}

#[test]
fn stale_cumulative_row_with_new_outer_time_does_not_clear_fill_uncertainty() {
    let (mut e, a, s) = started();
    seed(&mut e, &a);
    authenticate(&mut e, s);
    push_orders(&mut e, s, "snapshot", 1, &order("New", 1));
    let sparse = order("PartiallyFilled", 20)
        .replace(
            "\"cumQty\":\"0\",",
            r#""execID":"sparse","execQty":"0.1","execPriceRp":"69000","tradeType":"Trade","#,
        )
        .replace("\"leavesQty\":\"0.3\",", "");
    push_orders(&mut e, s, "incremental", 2, &sparse);
    ws(
        &mut e,
        s,
        &format!(
            r#"{{"sequence":3,"timestamp":30,"orders_p":[{}]}}"#,
            order("New", 10)
        ),
    );
    assert!(requests(&amend(&mut e)).is_empty());
    let cumulative = order("PartiallyFilled", 20)
        .replace("\"cumQty\":\"0\"", "\"cumQty\":\"0.1\"")
        .replace("\"leavesQty\":\"0.3\"", "\"leavesQty\":\"0.2\"");
    push_orders(&mut e, s, "incremental", 4, &cumulative);
    assert!(!requests(&amend(&mut e)).is_empty());
}

#[test]
fn late_unique_execution_after_terminal_emits_fill_without_reopening_order() {
    let (mut e, _, s) = started();
    authenticate(&mut e, s);
    push_orders(&mut e, s, "snapshot", 1, "");
    let terminal = order("Filled", 20).replace("\"cumQty\":\"0\"",
        r#""cumQty":"0.3","execID":"second","execQty":"0.2","execPriceRp":"69100","tradeType":"Trade""#);
    push_orders(&mut e, s, "incremental", 2, &terminal);
    let late = terminal
        .replace("second", "first")
        .replace("Filled", "PartiallyFilled")
        .replace("\"execQty\":\"0.2\"", "\"execQty\":\"0.1\"")
        .replace("\"execPriceRp\":\"69100\"", "\"execPriceRp\":\"69000\"")
        .replace("\"transactTimeNs\":20", "\"transactTimeNs\":19");
    push_orders(&mut e, s, "incremental", 3, &late);
    push_orders(&mut e, s, "incremental", 4, &late);
    assert_eq!(e.store().order("one").unwrap().status, OrderStatus::Closed);
    // Fills travel with their orders: the book-cadence flush carries both.
    let frame = e.take_market_frame(NOW).unwrap();
    let data = execution_rows(frame, 2);
    assert_eq!(f64::from_le_bytes(data[..8].try_into().unwrap()), 69100.);
    assert_eq!(f64::from_le_bytes(data[8..16].try_into().unwrap()), 0.2);
    assert_eq!(f64::from_le_bytes(data[16..24].try_into().unwrap()), 69000.);
    assert_eq!(f64::from_le_bytes(data[24..].try_into().unwrap()), 0.1);
}

#[test]
fn rest_omission_fence_accepts_new_native_opening_when_exchange_clock_lags() {
    let (mut e, a, s) = started();
    seed(&mut e, &a);
    authenticate(&mut e, s);
    let a = refresh(&mut e, NOW + 2000.);
    response(
        &mut e,
        NOW + 2000.,
        request(&a, "currency=USDT").id,
        200,
        &envelope("USDT", 1000., 0., ""),
    );
    response(
        &mut e,
        NOW + 2000.,
        request(&a, "currency=USDC").id,
        200,
        &envelope("USDC", 200., 19., ETH),
    );
    assert!(e.store().position("BTCUSDT").is_none());
    let opening = BTC.replace("1700000000000000000", "1700000001500000000");
    e.handle(
        NOW + 2000.,
        Event::WsMessage {
            socket: s,
            text: &format!(r#"{{"sequence":1,"positions_p":[{opening}]}}"#),
        },
    );
    assert_eq!(e.store().position("BTCUSDT").unwrap().contracts, 0.01);
}

#[test]
fn rest_balance_accepts_new_native_version_behind_client_clock_and_fences_replay() {
    let (mut e, a, socket) = started();
    seed(&mut e, &a);
    authenticate(&mut e, socket);
    let initial = r#"{"timestamp":1700000001000000000,"accounts_p":[{"currency":"USDT","accountBalanceRv":"2000","totalUsedBalanceRv":"10"}]}"#;
    e.handle(
        NOW + 1000.,
        Event::WsMessage {
            socket,
            text: initial,
        },
    );
    let a = refresh(&mut e, NOW + 2000.);
    response(
        &mut e,
        NOW + 2000.,
        request(&a, "currency=USDT").id,
        200,
        &envelope("USDT", 3000., 20., BTC),
    );
    response(
        &mut e,
        NOW + 2000.,
        request(&a, "currency=USDC").id,
        200,
        &envelope("USDC", 200., 19., ETH),
    );
    let authoritative = e.store().balance().clone();
    assert_eq!(authoritative.total, 3090.);
    e.handle(
        NOW + 2000.,
        Event::WsMessage {
            socket,
            text: initial,
        },
    );
    assert_eq!(
        e.store().balance(),
        &authoritative,
        "equal native replay undid REST"
    );
    e.handle(NOW + 2000., Event::WsMessage { socket, text:
        r#"{"timestamp":1700000000999999999,"accounts_p":[{"currency":"USDT","accountBalanceRv":"100","totalUsedBalanceRv":"1"}]}"# });
    assert_eq!(
        e.store().balance(),
        &authoritative,
        "older native replay undid REST"
    );
    e.handle(NOW + 2000., Event::WsMessage { socket, text:
        r#"{"timestamp":1700000001500000000,"accounts_p":[{"currency":"USDT","accountBalanceRv":"4000","totalUsedBalanceRv":"30"}]}"# });
    assert_eq!(e.store().balance().used, 49.);
    assert_eq!(e.store().balance().total, 4090.);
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
            Action::Http(_) => panic!("policy updates must not issue account reads"),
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
    assert!(!engine.drain_actions().any(|a| matches!(a, Action::Http(_))));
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
    let (mut e, initial, _) = started();
    seed(&mut e, &initial);
    let engine = &mut e;
    let (now, mut reads) = policy_poll_read(engine, NOW, "accountPositions");
    for _ in 0..12 {
        if reads.is_empty() {
            break;
        }
        for r in reads {
            let body = if r.url.contains("USDT") {
                envelope("USDT", 1000., 69., BTC)
            } else {
                envelope("USDC", 200., 19., ETH)
            };
            engine.handle(
                now,
                safe_cex_engine::Event::HttpResponse {
                    request: r.id,
                    response: safe_cex_engine::Response {
                        status: 200,
                        headers: "",
                        body: &body,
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
    let (mut e, initial, _) = started();
    seed(&mut e, &initial);
    let engine = &mut e;
    let now = NOW;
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
    let output: Vec<_> = engine.drain_actions().collect();
    let reads: Vec<_> = output
        .iter()
        .filter_map(|a| match a {
            Action::Http(r) => Some(r.clone()),
            _ => None,
        })
        .collect();
    assert!(!reads.is_empty());
    // Keep any next periodic timer for a loop that rearms before HTTP completes.
    for r in reads {
        engine.handle(
            now + 1_500.0,
            Event::HttpFailed {
                request: r.id,
                error: "account unavailable",
            },
        );
    }
    engine.drain_actions().for_each(drop);
    // The jittered failure floor is fixed once and must survive every policy change.
    let mut floor = None;
    for (offset, interval_ms) in [(1.0, 1_000.0), (2.0, f64::INFINITY), (3.0, 1_200.0)] {
        engine.handle(
            now + 1_500.0 + offset,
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
            let delay = at - (now + 1_500.0);
            assert!(
                (0.75 * 2_000.0..=2_000.0).contains(&delay),
                "jittered failure backoff {delay}"
            );
            assert_eq!(*floor.get_or_insert(at), at);
        }
    }
}
#[test]
fn owned_position_outside_partial_catalogue_is_not_an_empty_success() {
    let mut e = support::prepared_engine(Options {
        key: Some("key".into()),
        secret: Some("secret".into()),
        ..Options::default()
    });
    e.start(NOW);
    let a: Vec<_> = e.drain_actions().collect();
    let partial = PRODUCTS.replace(
        r#"{"symbol":"ETHUSDC""#,
        r#"{"symbol":"MISSINGUSDT","type":"PerpetualV2","settleCurrency":"USDT"},{"symbol":"ETHUSDC""#,
    );
    response(&mut e, NOW, request(&a, "products").id, 200, &partial);
    let a: Vec<_> = e.drain_actions().collect();
    response(
        &mut e,
        NOW,
        request(&a, "currency=USDT").id,
        200,
        &envelope("USDT", 1000., 69., &BTC.replace("BTCUSDT", "MISSINGUSDT")),
    );
    assert!(!e.store().loaded().positions);
    assert!(e.drain_actions().any(|action| matches!(action,
        Action::Notice(safe_cex_engine::Notice::Event(safe_cex_engine::LogEvent { message, .. })) if message.contains("owned position market unavailable"))));
}

#[test]
fn owned_position_outside_settled_catalogue_is_skipped_and_named_as_missing() {
    let (mut e, actions, _) = started();
    response(
        &mut e,
        NOW,
        request(&actions, "currency=USDT").id,
        200,
        &envelope("USDT", 1000., 69., &BTC.replace("BTCUSDT", "MISSINGUSDT")),
    );
    assert!(e.store().positions().is_empty());
    assert!(e.drain_actions().any(|action| matches!(action,
        Action::Notice(safe_cex_engine::Notice::Event(safe_cex_engine::LogEvent { level: safe_cex_engine::Level::Warn, message, .. }))
            if message == "Phemex skipped MISSINGUSDT position on an unavailable market")));
    assert!(e.unreadable_events().is_empty());
}

#[test]
fn unknown_owned_live_position_cannot_grant_snapshot_authority_or_consume_sequence() {
    let (mut e, actions, socket) = started();
    seed(&mut e, &actions);
    authenticate(&mut e, socket);
    let before = e.store().positions().to_vec();
    let balance = e.store().balance().clone();
    ws(
        &mut e,
        socket,
        &format!(
            r#"{{"type":"snapshot","sequence":1,"orders_p":[],"positions_p":[{}]}}"#,
            BTC.replace("BTCUSDT", "MISSINGUSDT")
        ),
    );
    assert_eq!(e.store().positions(), before);
    assert_eq!(*e.store().balance(), balance);
    assert!(!e.store().loaded().orders);
    ws(
        &mut e,
        socket,
        &format!(r#"{{"type":"snapshot","sequence":1,"orders_p":[],"positions_p":[{BTC}]}}"#),
    );
    assert!(e.store().loaded().orders);
}

#[test]
fn unknown_working_live_order_cannot_clear_previous_snapshot_or_consume_sequence() {
    let (mut e, actions, socket) = started();
    seed(&mut e, &actions);
    authenticate(&mut e, socket);
    push_orders(&mut e, socket, "incremental", 1, &order("New", 1));
    let before = e.store().orders().to_vec();
    ws(
        &mut e,
        socket,
        &format!(
            r#"{{"type":"snapshot","sequence":2,"orders_p":[{}]}}"#,
            order("New", 2).replace("BTCUSDT", "MISSINGUSDT")
        ),
    );
    assert_eq!(e.store().orders(), before);
    assert!(!e.store().loaded().orders);
    assert!(e.drain_actions().any(|action| matches!(action,
        Action::Notice(safe_cex_engine::Notice::Event(safe_cex_engine::LogEvent { message, .. })) if message.contains("working order market unavailable"))));
    ws(
        &mut e,
        socket,
        &format!(
            r#"{{"type":"snapshot","sequence":2,"orders_p":[{}]}}"#,
            order("New", 2).replace("69000", "70000")
        ),
    );
    // The corrected same-sequence snapshot is accepted, while the newer
    // incremental row remains protected by the existing snapshot race fence.
    assert!(e.store().loaded().orders);
    assert_eq!(e.store().order("one").unwrap().price, 69000.0);
}

#[test]
fn unsupported_order_type_or_status_skips_only_that_row() {
    let (mut e, a, s) = started();
    seed(&mut e, &a);
    authenticate(&mut e, s);
    let site = order("New", 100)
        .replace("\"one\"", "\"site\"")
        .replace("\"Limit\"", "\"Bracket\"");
    ws(
        &mut e,
        s,
        &format!(
            r#"{{"type":"snapshot","sequence":1,"orders_p":[{},{site}],"positions_p":[{}]}}"#,
            order("New", 100),
            BTC.replace("0.01", "0.02")
        ),
    );
    assert!(e.store().loaded().orders);
    assert_eq!(e.store().order("one").unwrap().status, OrderStatus::Open);
    assert!(e.store().order("site").is_none());
    assert_eq!(e.store().position("BTCUSDT").unwrap().contracts, 0.02);
    let filled = order("Mystery", 200)
        .replace("\"cumQty\":\"0\"", r#""cumQty":"0.1","execID":"exec-x","execQty":"0.1","execPriceRp":"69000","tradeType":"Trade""#);
    ws(
        &mut e,
        s,
        &format!(
            r#"{{"type":"incremental","sequence":2,"orders_p":[{filled}],"positions_p":[{}]}}"#,
            BTC.replace("0.01", "0.03")
                .replace("1700000000000000000", "1700000000000000005")
        ),
    );
    assert_eq!(e.store().position("BTCUSDT").unwrap().contracts, 0.03);
    assert_eq!(e.store().order("one").unwrap().status, OrderStatus::Open);
    let frame = e.take_frame(NOW).unwrap();
    let data = execution_rows(frame, 1);
    assert_eq!(f64::from_le_bytes(data[8..16].try_into().unwrap()), 0.1);
}
#[test]
fn deactivated_or_expired_row_cancels_the_open_order_and_a_later_snapshot_cannot_revive_it() {
    for status in ["Deactivated", "Expired"] {
        let (mut e, a, s) = started();
        seed(&mut e, &a);
        authenticate(&mut e, s);
        push_orders(&mut e, s, "snapshot", 1, &order("New", 100));
        assert_eq!(e.store().order("one").unwrap().status, OrderStatus::Open);
        push_orders(&mut e, s, "incremental", 2, &order(status, 200));
        assert_eq!(
            e.store().order("one").unwrap().status,
            OrderStatus::Canceled,
            "{status} left the order open"
        );
        e.drain_actions().for_each(drop);
        e.handle(
            NOW + 200.,
            Event::WsClosed {
                socket: s,
                code: 1006,
            },
        );
        let (retry, at) = e
            .drain_actions()
            .find_map(|a| match a {
                Action::SetTimer { timer, at_ms } => Some((timer, at_ms)),
                _ => None,
            })
            .expect("reconnect timer");
        e.handle(at, Event::TimerFired { timer: retry });
        let fresh = e
            .drain_actions()
            .find_map(|a| match a {
                Action::WsConnect {
                    socket,
                    channel: Some(safe_cex_engine::SocketChannel::Private),
                    ..
                } => Some(socket),
                _ => None,
            })
            .expect("private reconnect");
        authenticate(&mut e, fresh);
        let other = order("New", 300).replace("\"one\"", "\"two\"");
        let rows = format!("{},{other}", order("New", 100));
        push_orders(&mut e, fresh, "snapshot", 1, &rows);
        assert!(e.store().order("two").is_some(), "snapshot did not apply");
        assert!(
            e.store()
                .order("one")
                .is_none_or(|o| o.status != OrderStatus::Open),
            "stale snapshot revived a {status} order"
        );
    }
}
#[test]
fn bad_stream_position_row_still_applies_the_frame_balance() {
    let (mut e, a, s) = started();
    seed(&mut e, &a);
    authenticate(&mut e, s);
    push_orders(&mut e, s, "snapshot", 1, "");
    let before = e.store().balance().used;
    ws(
        &mut e,
        s,
        &format!(
            r#"{{"type":"incremental","sequence":2,"timestamp":1700000000000000100,"positions_p":[{}],"accounts_p":[{{"currency":"USDT","accountBalanceRv":"1000","totalUsedBalanceRv":"80"}}]}}"#,
            BTC.replace("69000", "0")
        ),
    );
    assert_eq!(e.store().position("BTCUSDT").unwrap().contracts, 0.01);
    assert_ne!(e.store().balance().used, before);
    assert_eq!(e.store().balance().used, 80. + 19.);
}
#[test]
fn one_malformed_row_keeps_its_stored_leg_while_valid_peers_commit() {
    let short = ETH
        .replace("\"Long\"", "\"Short\"")
        .replace("\"Buy\"", "\"Sell\"")
        .replace("\"size\":\"1\"", "\"size\":\"2\"");
    let cycle = |e: &mut Engine<PhemexPerpetuals>, prior: &[Action], at: f64, usdc: &str| {
        e.handle(
            at,
            Event::TimerFired {
                timer: timer(prior, at),
            },
        );
        let actions: Vec<_> = e.drain_actions().collect();
        response(
            e,
            at,
            request(&actions, "currency=USDT").id,
            200,
            &envelope("USDT", 1000., 69., BTC),
        );
        response(
            e,
            at,
            request(&actions, "currency=USDC").id,
            200,
            &envelope("USDC", 200., 25., usdc),
        );
        let actions: Vec<_> = e.drain_actions().collect();
        let logs = actions
            .iter()
            .filter_map(|a| match a {
                Action::Notice(Notice::Event(event)) => Some((event.level, event.message.clone())),
                _ => None,
            })
            .collect::<Vec<_>>();
        (actions, logs)
    };
    let (mut e, a, socket) = started();
    response(
        &mut e,
        NOW,
        request(&a, "currency=USDT").id,
        200,
        &envelope("USDT", 1000., 69., BTC),
    );
    response(
        &mut e,
        NOW,
        request(&a, "currency=USDC").id,
        200,
        &envelope("USDC", 200., 19., &format!("{ETH},{short}")),
    );
    assert_eq!(e.store().position("ETHUSDC:short").unwrap().contracts, 2.);
    // BTC +10, ETH long +100, ETH short -200 at the seeded marks.
    assert_eq!(e.store().balance().upnl, -90.);
    authenticate(&mut e, socket);
    let seeded: Vec<_> = e.drain_actions().collect();

    // A zero entry is unmappable; an owned row off the market list has no stored copy.
    let long = ETH.replace("\"size\":\"1\"", "\"size\":\"3\"");
    let bad_short = short.replace("1900", "0");
    let missing = ETH.replace("ETHUSDC", "MISSINGUSDC");
    let (actions, logs) = cycle(
        &mut e,
        &seeded,
        NOW + 2_000.,
        &format!("{long},{bad_short},{missing}"),
    );
    assert_eq!(e.store().position("ETHUSDC:long").unwrap().contracts, 3.);
    assert_eq!(e.store().position("ETHUSDC:short").unwrap().contracts, 2.);
    assert_eq!(e.store().balance().used, 69. + 25.);
    // UPnL derives from the committed rows: the fresh long and the retained short.
    let derived = 10. + 300. - 200.;
    assert_eq!(e.store().balance().upnl, derived);
    assert_eq!(e.store().balance().total, 1000. + 200. - derived);
    for (level, message) in [
        (
            safe_cex_engine::Level::Warn,
            "Phemex skipped unmappable ETHUSDC position row",
        ),
        (
            safe_cex_engine::Level::Warn,
            "Phemex skipped MISSINGUSDC position on an unavailable market",
        ),
    ] {
        assert!(
            logs.iter().any(|(l, m)| *l == level && m == message),
            "{message}"
        );
    }
    assert!(logs.iter().any(|(_, m)| m == "Your ETHUSDC position can't be read right now, so what you see here may be out of date. Check it on the exchange."));
    assert!(
        !logs
            .iter()
            .any(|(_, l)| l.contains('{') || l.contains("1900"))
    );
    // A WS account push recomputes the same rule over the same rows.
    e.handle(NOW + 2_100., Event::WsMessage { socket, text:
        r#"{"timestamp":1700000002100000000,"accounts_p":[{"currency":"USDC","accountBalanceRv":"200","totalUsedBalanceRv":"25"}]}"# });
    assert_eq!(e.store().balance().upnl, derived);
    assert_eq!(e.store().balance().total, 1000. + 200. - derived);

    // The same skips on the next poll are not reported again.
    let skipped = |logs: &[(safe_cex_engine::Level, String)]| {
        logs.iter()
            .filter(|(_, m)| m.starts_with("Phemex skipped"))
            .count()
    };
    let rows = format!("{long},{bad_short},{missing}");
    let (actions, logs) = cycle(&mut e, &actions, NOW + 4_000., &rows);
    assert_eq!(skipped(&logs), 0);

    let (actions, _) = cycle(&mut e, &actions, NOW + 6_000., &long);
    assert!(e.store().position("ETHUSDC:short").is_none());
    assert_eq!(e.store().position("ETHUSDC:long").unwrap().contracts, 3.);
    // A clean slice re-arms them: a recurrence is reported again.
    let (_, logs) = cycle(&mut e, &actions, NOW + 8_000., &rows);
    assert_eq!(skipped(&logs), 2);
}

fn row_report_skips(actions: &[Action]) -> Vec<(safe_cex_engine::Level, String)> {
    actions
        .iter()
        .filter_map(|a| match a {
            Action::Notice(Notice::Event(event))
                if event.code == safe_cex_engine::log::code::ROW_SKIPPED =>
            {
                Some((event.level, event.message.clone()))
            }
            _ => None,
        })
        .collect()
}
fn row_report_cycle(
    e: &mut Engine<PhemexPerpetuals>,
    prior: &[Action],
    at: f64,
    usdt: &str,
    usdc: &str,
) -> Vec<Action> {
    e.handle(
        at,
        Event::TimerFired {
            timer: timer(prior, at),
        },
    );
    let reads: Vec<_> = e.drain_actions().collect();
    response(
        e,
        at,
        request(&reads, "currency=USDT").id,
        200,
        &envelope("USDT", 1000., 69., usdt),
    );
    response(
        e,
        at,
        request(&reads, "currency=USDC").id,
        200,
        &envelope("USDC", 200., 25., usdc),
    );
    e.drain_actions().collect()
}

#[test]
fn row_report_clean_currency_rearms_only_its_own_anonymous_key() {
    use safe_cex_engine::Level;
    let (mut e, reads, _) = started();
    seed(&mut e, &reads);
    let actions: Vec<_> = e.drain_actions().collect();
    let warning = (
        Level::Warn,
        "Phemex skipped an unreadable position row".to_owned(),
    );

    let actions = row_report_cycle(&mut e, &actions, NOW + 2_000., "{}", "{}");
    assert_eq!(
        row_report_skips(&actions),
        [warning.clone(), warning.clone()]
    );
    assert_eq!(e.store().positions().len(), 2);
    let actions = row_report_cycle(&mut e, &actions, NOW + 4_000., BTC, "{}");
    assert!(row_report_skips(&actions).is_empty());
    let actions = row_report_cycle(&mut e, &actions, NOW + 6_000., "{}", "{}");
    // The USDT clean read must not forget the identically labelled USDC row.
    assert_eq!(
        row_report_skips(&actions).as_slice(),
        std::slice::from_ref(&warning)
    );
    let actions = row_report_cycle(&mut e, &actions, NOW + 8_000., "{}", ETH);
    assert!(row_report_skips(&actions).is_empty());
    let actions = row_report_cycle(&mut e, &actions, NOW + 10_000., "{}", "{}");
    assert_eq!(row_report_skips(&actions), [warning]);
}

#[test]
fn row_report_duplicate_symbol_blocks_rearm_but_unrelated_rejection_does_not() {
    use safe_cex_engine::Level;
    let (mut e, reads, _) = started();
    seed(&mut e, &reads);
    let actions: Vec<_> = e.drain_actions().collect();
    let bad = ETH.replace("1900", "0");
    let foreign = ETH.replace("ETHUSDC", "MISSINGUSDC");
    let rejected = format!("{bad},{foreign}");
    let warning = (
        Level::Warn,
        "Phemex skipped unmappable ETHUSDC position row".to_owned(),
    );
    let missing = (
        Level::Warn,
        "Phemex skipped MISSINGUSDC position on an unavailable market".to_owned(),
    );
    let actions = row_report_cycle(&mut e, &actions, NOW + 2_000., BTC, &rejected);
    assert_eq!(row_report_skips(&actions), [warning.clone(), missing]);
    let actions = row_report_cycle(
        &mut e,
        &actions,
        NOW + 4_000.,
        BTC,
        &format!("{bad},{ETH},{foreign}"),
    );
    assert!(row_report_skips(&actions).is_empty());
    let actions = row_report_cycle(&mut e, &actions, NOW + 6_000., BTC, &rejected);
    assert!(row_report_skips(&actions).is_empty());
    assert_eq!(e.store().position("ETHUSDC:long").unwrap().contracts, 1.);

    // A named unrelated rejection keeps the slice partial while allowing the
    // mapped ETH leg to forget its symbol key. An anonymous row would not.
    let actions = row_report_cycle(
        &mut e,
        &actions,
        NOW + 8_000.,
        BTC,
        &format!("{ETH},{foreign}"),
    );
    assert!(row_report_skips(&actions).is_empty());
    let actions = row_report_cycle(&mut e, &actions, NOW + 10_000., BTC, &rejected);
    assert_eq!(row_report_skips(&actions), [warning]);
}

#[test]
fn row_report_stale_slice_does_not_rearm_but_a_current_clean_slice_does() {
    use safe_cex_engine::Level;
    let (mut e, reads, socket) = started();
    seed(&mut e, &reads);
    authenticate(&mut e, socket);
    let actions: Vec<_> = e.drain_actions().collect();
    let bad = format!("{},{{}}", ETH.replace("1900", "0"));
    let actions = row_report_cycle(&mut e, &actions, NOW + 2_000., BTC, &bad);
    let expected = [
        (
            Level::Warn,
            "Phemex skipped unmappable ETHUSDC position row".to_owned(),
        ),
        (
            Level::Warn,
            "Phemex skipped an unreadable position row".to_owned(),
        ),
    ];
    assert_eq!(row_report_skips(&actions), expected);

    e.handle(
        NOW + 4_000.,
        Event::TimerFired {
            timer: timer(&actions, NOW + 4_000.),
        },
    );
    let reads: Vec<_> = e.drain_actions().collect();
    // This accepted native push makes only the in-flight USDC slice stale.
    e.handle(NOW + 4_000., Event::WsMessage { socket, text:
        r#"{"timestamp":1700000004000000000,"accounts_p":[{"currency":"USDC","accountBalanceRv":"333","totalUsedBalanceRv":"25"}]}"# });
    response(
        &mut e,
        NOW + 4_000.,
        request(&reads, "currency=USDT").id,
        200,
        &envelope("USDT", 1000., 69., BTC),
    );
    response(
        &mut e,
        NOW + 4_000.,
        request(&reads, "currency=USDC").id,
        200,
        &envelope("USDC", 200., 25., ETH),
    );
    assert_eq!(
        e.store()
            .currency_balances()
            .unwrap()
            .iter()
            .find(|c| c.currency == "USDC")
            .unwrap()
            .balance
            .free,
        308.
    );
    let actions: Vec<_> = e.drain_actions().collect();
    assert!(row_report_skips(&actions).is_empty());
    let actions = row_report_cycle(&mut e, &actions, NOW + 6_000., BTC, &bad);
    assert!(row_report_skips(&actions).is_empty());
    let actions = row_report_cycle(&mut e, &actions, NOW + 8_000., BTC, ETH);
    assert!(row_report_skips(&actions).is_empty());
    let actions = row_report_cycle(&mut e, &actions, NOW + 10_000., BTC, &bad);
    assert_eq!(row_report_skips(&actions), expected);
}

// Row shape from deaws2's soak: a market buy of 14.4, a partial event then Filled.
fn execution(status: &str, cum: &str, leaves: &str, time: u64) -> String {
    order(status, time)
        .replace(r#""ordType":"Limit""#, r#""ordType":"Market""#)
        .replace(r#""orderQty":"0.3""#, r#""orderQty":"14.4""#)
        .replace(r#""cumQty":"0""#, &format!(r#""cumQty":"{cum}""#))
        .replace(
            r#""leavesQty":"0.3""#,
            &format!(r#""leavesQty":"{leaves}""#),
        )
}

#[test]
fn a_snapshot_with_a_later_filled_row_does_not_load_the_partial_as_open() {
    let (mut e, a, s) = started();
    seed(&mut e, &a);
    authenticate(&mut e, s);
    let rows = format!(
        "{},{}",
        execution("PartiallyFilled", "4", "10.4", 1_700_000_000_000_000_001),
        execution("Filled", "14.4", "0", 1_700_000_000_000_000_002)
    );
    push_orders(&mut e, s, "snapshot", 1, &rows);
    assert!(e.store().order("one").is_none());
}

#[test]
fn a_partial_snapshot_row_the_active_list_lacks_is_dropped() {
    let (mut e, a, s) = started();
    seed(&mut e, &a);
    authenticate(&mut e, s);
    let _: Vec<_> = e.drain_actions().collect();
    let rows = execution("PartiallyFilled", "4", "10.4", 1_700_000_000_000_000_001);
    push_orders(&mut e, s, "snapshot", 1, &rows);
    assert!(e.store().order("one").is_some());
    let a: Vec<_> = e.drain_actions().collect();
    let list = requests(&a)
        .into_iter()
        .find(|r| r.url.contains("/g-orders/activeList"))
        .expect("the row is checked");
    response(
        &mut e,
        10.0,
        list.id,
        200,
        r#"{"code":10002,"msg":"OM_ORDER_NOT_FOUND","data":null}"#,
    );
    assert!(e.store().order("one").is_none());
    push_orders(
        &mut e,
        s,
        "incremental",
        2,
        &execution("PartiallyFilled", "4", "10.4", 1_700_000_000_000_000_001),
    );
    assert!(e.store().order("one").is_none(), "cannot come back");
}

/// A row seen at one 60 s tick and read at the next; returns that read.
fn resting_read(rows: &str) -> (Engine<PhemexPerpetuals>, Option<HttpRequest>) {
    let (mut e, a, s) = started();
    seed(&mut e, &a);
    authenticate(&mut e, s);
    let _: Vec<_> = e.drain_actions().collect();
    push_orders(&mut e, s, "snapshot", 1, rows);
    let _: Vec<_> = e.drain_actions().collect();
    e.handle(
        NOW + 60_000.,
        Event::TimerFired {
            timer: timer(&a, NOW + 60_000.),
        },
    );
    let first: Vec<_> = e.drain_actions().collect();
    assert!(
        !requests(&first)
            .iter()
            .any(|r| r.url.contains("/g-orders/activeList")),
        "a row first seen at this tick is not checked yet"
    );
    e.handle(
        NOW + 120_000.,
        Event::TimerFired {
            timer: timer(&first, NOW + 120_000.),
        },
    );
    let second: Vec<_> = e.drain_actions().collect();
    let read = requests(&second)
        .into_iter()
        .find(|r| r.url.contains("/g-orders/activeList"));
    (e, read)
}

#[test]
fn the_periodic_read_removes_a_resting_row_the_list_lacks() {
    let (mut e, read) = resting_read(&order("New", 1_700_000_000_000_000_001));
    assert!(e.store().order("one").is_some());
    let body = r#"{"code":10002,"msg":"OM_ORDER_NOT_FOUND","data":null}"#;
    response(
        &mut e,
        NOW + 120_010.,
        read.expect("one read").id,
        200,
        body,
    );
    assert!(e.store().order("one").is_none());
}

#[test]
fn the_periodic_read_keeps_a_listed_row() {
    let rows = order("New", 1_700_000_000_000_000_001);
    let (mut e, read) = resting_read(&rows);
    let body = format!(r#"{{"code":0,"data":[{rows}]}}"#);
    response(
        &mut e,
        NOW + 120_010.,
        read.expect("one read").id,
        200,
        &body,
    );
    assert!(e.store().order("one").is_some());
}

#[test]
fn the_periodic_read_proves_nothing_from_a_possibly_cut_list() {
    let (mut e, read) = resting_read(&order("New", 1_700_000_000_000_000_001));
    let other = order("New", 1_700_000_000_000_000_002)
        .replace(r#""orderID":"one""#, r#""orderID":"other""#);
    let body = format!(r#"{{"code":0,"data":[{}]}}"#, vec![other; 20].join(","));
    response(
        &mut e,
        NOW + 120_010.,
        read.expect("one read").id,
        200,
        &body,
    );
    assert!(e.store().order("one").is_some());
}

// Phemex sends `leavesQtyRq: 0` for a trigger order that has not fired (live, TEAL-1175).
#[test]
fn an_untriggered_stop_still_has_its_whole_size_to_go() {
    for cumulative in [r#""cumQtyRq":"0","#, ""] {
        let (mut e, a, s) = started();
        seed(&mut e, &a);
        authenticate(&mut e, s);
        let row = format!(
            r#"{{"orderID":"one","symbol":"BTCUSDT","side":"Sell","posSide":"Merged","orderType":"Stop","ordStatus":"Untriggered","orderQtyRq":"204",{cumulative}"leavesQtyRq":"0","stopPxRp":"68000","reduceOnly":true,"transactTimeNs":1700000000000000001}}"#
        );
        push_orders(&mut e, s, "snapshot", 1, &row);
        let order = e.store().order("one").unwrap();
        assert_eq!(
            (order.amount, order.filled, order.remaining),
            (204., 0., 204.)
        );
    }
}

// A whole-position stop has no size of its own: Auto SL knows its stop by that zero (`is_full_stop`).
#[test]
fn an_untriggered_whole_position_stop_keeps_no_size() {
    let (mut e, a, s) = started();
    seed(&mut e, &a);
    authenticate(&mut e, s);
    let row = r#"{"orderID":"one","symbol":"BTCUSDT","side":"Sell","posSide":"Merged","orderType":"Stop","ordStatus":"Untriggered","orderQtyRq":"0","cumQtyRq":"0","leavesQtyRq":"0","stopPxRp":"58000","reduceOnly":true,"closeOnTrigger":true,"transactTimeNs":1700000000000000001}"#;
    push_orders(&mut e, s, "snapshot", 1, row);
    let order = e.store().order("one").unwrap();
    assert_eq!(
        (order.amount, order.filled, order.remaining, order.price),
        (0., 0., 0., 58_000.)
    );
    assert_eq!(order.kind, safe_cex_engine::model::OrderType::StopLoss);
    assert!(order.reduce_only);
}

#[test]
fn the_periodic_read_never_touches_a_stop() {
    let stop = order("Untriggered", 1_700_000_000_000_000_001)
        .replace(r#""ordType":"Limit""#, r#""ordType":"Stop""#)
        .replace(
            r#""priceRp":"69000""#,
            r#""priceRp":"0","stopPxRp":"68000""#,
        );
    let (e, read) = resting_read(&stop);
    assert!(e.store().order("one").is_some());
    assert!(read.is_none(), "no read for a symbol with only a stop");
}

#[test]
fn a_partial_snapshot_row_the_active_list_has_stays() {
    let (mut e, a, s) = started();
    seed(&mut e, &a);
    authenticate(&mut e, s);
    let _: Vec<_> = e.drain_actions().collect();
    let rows = execution("PartiallyFilled", "4", "10.4", 1_700_000_000_000_000_001);
    push_orders(&mut e, s, "snapshot", 1, &rows);
    let a: Vec<_> = e.drain_actions().collect();
    let list = requests(&a)
        .into_iter()
        .find(|r| r.url.contains("/g-orders/activeList"))
        .expect("the row is checked");
    let body = format!(r#"{{"code":0,"data":[{rows}]}}"#);
    response(&mut e, 10.0, list.id, 200, &body);
    assert_eq!(e.store().order("one").unwrap().status, OrderStatus::Open);
}

// deaws2's rows: same execSeq and transactTimeNs, PartiallyFilled first.
#[test]
fn a_real_partial_then_filled_snapshot_pair_loads_no_order() {
    let (mut e, a, s) = started();
    seed(&mut e, &a);
    authenticate(&mut e, s);
    let rows = r#"{"action":"New","execStatus":"TakerFill","ordStatus":"PartiallyFilled","ordType":"Market","orderID":"22415e50-29f7-4abf-9d68-f6ff1fbe46ad","orderQty":"14.4","execID":"8e23d83f-8f5b-5242-9ad5-651451c40cab","execQty":"4","execPriceRp":"1.2508","cumQty":"4","leavesQty":"10.4","execSeq":70812280657,"transactTimeNs":1793558364391933088,"symbol":"BTCUSDT","posSide":"Merged","timeInForce":"ImmediateOrCancel"},{"action":"New","execStatus":"TakerFill","ordStatus":"Filled","ordType":"Market","orderID":"22415e50-29f7-4abf-9d68-f6ff1fbe46ad","orderQty":"14.4","execID":"b2406367-02b1-5b14-8b21-6e0b6781b1d4","execQty":"10.4","execPriceRp":"1.251","cumQty":"14.4","leavesQty":"0","execSeq":70812280657,"transactTimeNs":1793558364391933088,"symbol":"BTCUSDT","posSide":"Merged","timeInForce":"ImmediateOrCancel"}"#;
    push_orders(&mut e, s, "snapshot", 1, rows);
    assert!(
        e.store()
            .order("22415e50-29f7-4abf-9d68-f6ff1fbe46ad")
            .is_none()
    );
}

#[test]
fn preset_legs_end_when_a_terminal_row_does_not_repeat_them() {
    let (mut e, a, s) = started();
    seed(&mut e, &a);
    authenticate(&mut e, s);
    push_orders(&mut e, s, "snapshot", 1, &order("New", 100));
    let mut leg = e.store().order("one").unwrap().clone();
    leg.id = "one__stop_loss".into();
    leg.parent_id = Some("one".into());
    leg.kind = safe_cex_engine::model::OrderType::StopLoss;
    e.store_mut().upsert_order(leg);
    push_orders(&mut e, s, "incremental", 2, &order("Canceled", 200));
    assert_eq!(
        e.store().order("one__stop_loss").unwrap().status,
        OrderStatus::Canceled
    );
}

// deaws2's load test: positions answered 401 Request IP mismatch, and the start ran to its timeout.
#[test]
fn an_ip_mismatch_on_positions_ends_the_start() {
    for (status, body) in [
        (401, "Request IP mismatch"),
        // deaws2's capture, direct signed REST on a refused key.
        (401, r#"{"code": "401","msg": "401 Request IP mismatch."}"#),
        (
            200,
            r#"{"code":401,"msg":"Request IP mismatch","data":null}"#,
        ),
        (401, r#"{"code":401,"msg":"Request IP mismatch"}"#),
    ] {
        let (mut e, a, _) = started();
        let read = request(&a, "currency=USDT");
        response(&mut e, NOW, read.id, status, body);
        let failed: Vec<_> = e
            .drain_actions()
            .filter_map(|a| match a {
                Action::Notice(Notice::StartupFailed { error, .. }) => Some(error),
                _ => None,
            })
            .collect();
        assert_eq!(failed.len(), 1, "{status} {body}");
        assert!(
            failed[0].message.contains("IP mismatch"),
            "{}",
            failed[0].message
        );
    }
}

#[test]
fn a_key_refusal_keeps_its_reason_in_one_clean_line() {
    let said = "Access denied for https://example.test/accounts?[redacted]";
    for (body, said) in [
        (
            "Access denied for https://example.test/accounts?made=up",
            said,
        ),
        (
            r#"{"code":401,"msg":"Access denied\nfor https://example.test/accounts?made=up"}"#,
            said,
        ),
        (
            "<html>\r\n<head><title>403 Forbidden</title></head>\r\n</html>",
            "an HTML page",
        ),
    ] {
        let (mut e, a, _) = started();
        let read = request(&a, "currency=USDT");
        response(&mut e, NOW, read.id, 403, body);
        let error = e
            .drain_actions()
            .find_map(|a| match a {
                Action::Notice(Notice::StartupFailed { error, .. }) => Some(error),
                _ => None,
            })
            .expect("the refusal ends the start");
        assert_eq!(error.venue_message.as_deref(), Some(said));
        assert_eq!(
            error.message,
            format!("Phemex refused the API key ({said})")
        );
    }
}

/// A started, authenticated source with an empty orders snapshot: no read is owed.
fn read_cover_source() -> (Engine<PhemexPerpetuals>, SocketId) {
    let (mut e, a, s) = started();
    seed(&mut e, &a);
    authenticate(&mut e, s);
    push_orders(&mut e, s, "snapshot", 1, "");
    let _: Vec<_> = e.drain_actions().collect();
    (e, s)
}
fn refresh_orders(e: &mut Engine<PhemexPerpetuals>, now: f64, command: u32) -> Vec<HttpRequest> {
    e.handle(
        now,
        Event::Command(Command::Venue {
            command,
            action: safe_cex_engine::VenueAction::RefreshOrders {
                symbols: Some(vec!["BTCUSDT".into()]),
            },
        }),
    );
    let actions: Vec<_> = e.drain_actions().collect();
    requests(&actions)
        .into_iter()
        .filter(|r| r.url.contains("/g-orders/activeList"))
        .collect()
}
/// The read covers the source's snapshot publishes, decoded as a page does.
fn read_covers(e: &mut Engine<PhemexPerpetuals>, now: f64) -> safe_cex_engine::ingest::ReadCovers {
    let frame = e.snapshot_frame(now).to_vec();
    let parsed = safe_cex_engine::ingest::parse(&frame).unwrap();
    let mut store = safe_cex_engine::Store::default();
    let mut state = safe_cex_engine::ingest::IngestState::default();
    safe_cex_engine::ingest::apply(&mut store, &mut state, &parsed, true)
        .unwrap()
        .orders_read
        .unwrap_or_default()
}
const NOT_FOUND: &str = r#"{"code":10002,"msg":"OM_ORDER_NOT_FOUND","data":null}"#;

/// Step 5 (docs/plans/RUST_FRAME_FED_READ_COVER.md §5.3): a page's refresh ask
/// becomes an owed read of each named symbol, whose send time is its cover.
#[test]
fn a_refresh_ask_reads_the_named_symbol_and_publishes_its_send_time() {
    let (mut e, _) = read_cover_source();
    let reads = refresh_orders(&mut e, NOW + 1_000., 90);
    assert_eq!(reads.len(), 1, "one read of the named symbol");
    assert!(reads[0].url.contains("symbol=BTCUSDT"), "{}", reads[0].url);
    response(&mut e, NOW + 1_500., reads[0].id, 200, NOT_FOUND);
    assert_eq!(
        read_covers(&mut e, NOW + 1_500.).cover("BTCUSDT"),
        Some(NOW + 1_000.)
    );
}

/// TEAL-1605, live 2027-01-02: an order this engine cannot read had rested on the symbol and was
/// gone, but the symbol stayed given up on. The page's asks read nothing, so its hold on every
/// order there, closes too, ended only with a page reload.
#[test]
fn a_symbol_given_up_on_is_read_again_for_every_ask() {
    const ODD: &str = r#"{"code":0,"data":{"rows":[{"orderID":"odd","symbol":"BTCUSDT","side":"Buy","orderType":"MarketIfTouchedAsLimit","priceRp":"1","orderQtyRq":"0.01","ordStatus":"Untriggered"}]}}"#;
    let told = |actions: &[Action]| {
        (actions.iter())
            .filter(|action| format!("{action:?}").contains("rows this engine cannot read"))
            .count()
    };
    let listed = |actions: &[Action]| {
        (requests(actions).into_iter())
            .filter(|r| r.url.contains("/g-orders/activeList"))
            .collect::<Vec<_>>()
    };
    let (mut e, _) = read_cover_source();
    let mut now = NOW + 1_000.;
    let mut reads = refresh_orders(&mut e, now, 90);
    let (mut answered, mut notices) = (0, 0);
    while let Some(read) = reads.pop() {
        answered += 1;
        assert!(answered <= 3, "it gives up after three reads");
        response(&mut e, now, read.id, 200, ODD);
        let actions: Vec<_> = e.drain_actions().collect();
        notices += told(&actions);
        reads = listed(&actions);
        let retry = actions.iter().find_map(|action| match action {
            Action::SetTimer { timer, at_ms } if *at_ms > now => Some((*timer, *at_ms)),
            _ => None,
        });
        if let (true, Some((timer, at_ms))) = (reads.is_empty(), retry) {
            now = at_ms;
            e.handle(now, Event::TimerFired { timer });
            reads = listed(&e.drain_actions().collect::<Vec<_>>());
        }
    }
    assert_eq!((answered, notices), (3, 1));

    now += 60_000.;
    let asked = refresh_orders(&mut e, now, 91);
    assert_eq!(asked.len(), 1, "the order may be gone by now");
    response(&mut e, now + 100., asked[0].id, 200, ODD);
    let still: Vec<_> = e.drain_actions().collect();
    assert_eq!(told(&still), 0, "said once");
    assert!(listed(&still).is_empty(), "one read for each ask");

    now += 60_000.;
    let asked = refresh_orders(&mut e, now, 92);
    assert_eq!(asked.len(), 1);
    response(&mut e, now + 100., asked[0].id, 200, NOT_FOUND);
    assert_eq!(read_covers(&mut e, now + 100.).cover("BTCUSDT"), Some(now));
}

/// H3 and H7: an ask while a read is out starts nothing, and that older read
/// cannot answer it, so exactly one read follows once it lands.
#[test]
fn an_ask_while_a_read_is_out_gets_one_read_after_it() {
    let (mut e, _) = read_cover_source();
    let first = refresh_orders(&mut e, NOW + 1_000., 90);
    assert_eq!(first.len(), 1);
    for command in 91..120 {
        assert!(
            refresh_orders(&mut e, NOW + 1_100., command).is_empty(),
            "H7"
        );
    }
    response(&mut e, NOW + 1_500., first[0].id, 200, NOT_FOUND);
    let after: Vec<_> = e.drain_actions().collect();
    let follow: Vec<_> = requests(&after)
        .into_iter()
        .filter(|r| r.url.contains("/g-orders/activeList"))
        .collect();
    assert_eq!(follow.len(), 1, "one follow-up read");
    response(&mut e, NOW + 2_000., follow[0].id, 200, NOT_FOUND);
    assert_eq!(
        read_covers(&mut e, NOW + 2_000.).cover("BTCUSDT"),
        Some(NOW + 1_500.)
    );
    let idle: Vec<_> = e.drain_actions().collect();
    assert!(
        !requests(&idle)
            .iter()
            .any(|r| r.url.contains("/g-orders/activeList"))
    );
}

/// H10: a stream row after the read's release keeps its row; the read proves nothing.
#[test]
fn a_stream_row_after_the_release_keeps_it_and_proves_no_cover() {
    let (mut e, s) = read_cover_source();
    let reads = refresh_orders(&mut e, NOW + 1_000., 90);
    push_orders(
        &mut e,
        s,
        "incremental",
        2,
        &order("New", 1_700_000_000_100_000_000),
    );
    assert!(e.store().order("one").is_some());
    response(&mut e, NOW + 1_500., reads[0].id, 200, NOT_FOUND);
    assert!(
        e.store().order("one").is_some(),
        "the read lacks a row the stream sent after it"
    );
    assert_eq!(read_covers(&mut e, NOW + 1_500.).cover("BTCUSDT"), None);
}

#[test]
fn phemex_advertises_read_covers() {
    let (mut e, _) = read_cover_source();
    let frame = e.snapshot_frame(NOW).to_vec();
    let (_, payload) = safe_cex_engine::wire::sections(&frame)
        .find(|(kind, _)| *kind == safe_cex_engine::wire::section::CAPABILITIES)
        .unwrap();
    let flags = u32::from_le_bytes(payload[..4].try_into().unwrap());
    assert_ne!(
        flags & 1 << safe_cex_engine::Capabilities::ORDER_READ_COVERS_BIT,
        0
    );
}

/// `resting_read` with the private stream alive (pongs) throughout.
fn live_resting_read(rows: &str) -> (Engine<PhemexPerpetuals>, HttpRequest, SocketId) {
    let (mut e, a, s) = started();
    seed(&mut e, &a);
    authenticate(&mut e, s);
    let _: Vec<_> = e.drain_actions().collect();
    push_orders(&mut e, s, "snapshot", 1, rows);
    let _: Vec<_> = e.drain_actions().collect();
    let pongs = |e: &mut Engine<PhemexPerpetuals>, from: u32, to: u32| {
        for at in (from..to).step_by(5_000) {
            e.handle(
                NOW + f64::from(at),
                Event::WsMessage {
                    socket: s,
                    text: r#"{"id":1201,"error":null,"result":"pong"}"#,
                },
            );
            e.drain_actions().for_each(drop);
        }
    };
    pongs(&mut e, 5_000, 60_000);
    e.handle(
        NOW + 60_000.,
        Event::TimerFired {
            timer: timer(&a, NOW + 60_000.),
        },
    );
    let first: Vec<_> = e.drain_actions().collect();
    pongs(&mut e, 65_000, 120_000);
    e.handle(
        NOW + 120_000.,
        Event::TimerFired {
            timer: timer(&first, NOW + 120_000.),
        },
    );
    let second: Vec<_> = e.drain_actions().collect();
    let read = requests(&second)
        .into_iter()
        .find(|r| r.url.contains("/g-orders/activeList"))
        .expect("the resting row is checked");
    (e, read, s)
}

/// codex-hcmq3f: the stream updates a resting row after the periodic read went
/// out; that read's older empty list must not delete the live order.
#[test]
fn a_stream_update_to_a_resting_row_survives_an_older_empty_read() {
    let (mut e, read, socket) = live_resting_read(&order("New", 1_700_000_000_000_000_001));
    let newer = order("New", 1_700_000_120_005_000_000).replace("69000", "69001");
    e.handle(
        NOW + 120_005.,
        Event::WsMessage {
            socket,
            text: &format!(r#"{{"type":"incremental","sequence":2,"orders_p":[{newer}]}}"#),
        },
    );
    assert_eq!(e.store().order("one").unwrap().price, 69001.);
    let body = r#"{"code":10002,"msg":"OM_ORDER_NOT_FOUND","data":null}"#;
    response(&mut e, NOW + 120_010., read.id, 200, body);
    assert_eq!(read_covers(&mut e, NOW + 120_010.).cover("BTCUSDT"), None);
    assert_eq!(
        e.store().order("one").map(|row| row.price),
        Some(69001.),
        "an older census cannot erase the newer stream row"
    );
}

/// codex-hcmq3f: a BTCUSDT read answered with only another symbol's rows does
/// not show BTCUSDT empty, so it proves no BTCUSDT cover.
#[test]
fn a_foreign_symbol_row_proves_no_requested_symbol_cover() {
    let (mut e, _) = read_cover_source();
    let reads = refresh_orders(&mut e, NOW + 1_000., 90);
    let foreign = order("New", 1_700_000_000_000_000_001).replace("BTCUSDT", "ETHUSDC");
    let body = format!(r#"{{"code":0,"data":[{foreign}]}}"#);
    response(&mut e, NOW + 1_500., reads[0].id, 200, &body);
    assert_eq!(
        read_covers(&mut e, NOW + 1_500.).cover("BTCUSDT"),
        None,
        "wrong-scope data cannot prove BTCUSDT absent"
    );
}

#[test]
fn a_wholly_unreadable_read_proves_no_cover() {
    let (mut e, _) = read_cover_source();
    let reads = refresh_orders(&mut e, NOW + 1_000., 90);
    let body = r#"{"code":0,"data":[{"broken":true}]}"#;
    response(&mut e, NOW + 1_500., reads[0].id, 200, body);
    assert_eq!(read_covers(&mut e, NOW + 1_500.).cover("BTCUSDT"), None);
}

fn later_clean_source(rows: &str) -> (Engine<PhemexPerpetuals>, HttpRequest, SocketId, TimerId) {
    let (mut e, a, s) = started();
    seed(&mut e, &a);
    authenticate(&mut e, s);
    let _: Vec<_> = e.drain_actions().collect();
    push_orders(&mut e, s, "snapshot", 1, rows);
    let _: Vec<_> = e.drain_actions().collect();
    let pongs = |e: &mut Engine<PhemexPerpetuals>, from: u32, to: u32| {
        for at in (from..to).step_by(5_000) {
            e.handle(
                NOW + f64::from(at),
                Event::WsMessage {
                    socket: s,
                    text: r#"{"id":1201,"error":null,"result":"pong"}"#,
                },
            );
            e.drain_actions().for_each(drop);
        }
    };
    pongs(&mut e, 5_000, 60_000);
    e.handle(
        NOW + 60_000.,
        Event::TimerFired {
            timer: timer(&a, NOW + 60_000.),
        },
    );
    let first: Vec<_> = e.drain_actions().collect();
    pongs(&mut e, 65_000, 120_000);
    e.handle(
        NOW + 120_000.,
        Event::TimerFired {
            timer: timer(&first, NOW + 120_000.),
        },
    );
    let second: Vec<_> = e.drain_actions().collect();
    let read = requests(&second)
        .into_iter()
        .find(|r| r.url.contains("/g-orders/activeList"))
        .expect("the resting row is checked");
    (e, read, s, timer(&second, NOW + 180_000.))
}

#[test]
fn a_later_clean_periodic_read_removes_the_row_saved_from_a_stale_read() {
    let (mut e, read, socket, next) = later_clean_source(&order("New", 1_700_000_000_000_000_001));
    let newer = order("New", 1_700_000_120_005_000_000).replace("69000", "69001");
    e.handle(
        NOW + 120_005.,
        Event::WsMessage {
            socket,
            text: &format!(r#"{{"type":"incremental","sequence":2,"orders_p":[{newer}]}}"#),
        },
    );
    assert_eq!(e.store().order("one").unwrap().price, 69001.);
    let empty = r#"{"code":10002,"msg":"OM_ORDER_NOT_FOUND","data":null}"#;
    response(&mut e, NOW + 120_010., read.id, 200, empty);
    assert_eq!(e.store().order("one").map(|row| row.price), Some(69001.));
    e.drain_actions().for_each(drop);
    for at in (125_000..180_000).step_by(5_000) {
        e.handle(
            NOW + at as f64,
            Event::WsMessage {
                socket,
                text: r#"{"id":1201,"error":null,"result":"pong"}"#,
            },
        );
        e.drain_actions().for_each(drop);
    }
    e.handle(NOW + 180_000., Event::TimerFired { timer: next });
    let actions: Vec<_> = e.drain_actions().collect();
    let clean: Vec<_> = requests(&actions)
        .into_iter()
        .filter(|r| r.url.contains("/g-orders/activeList"))
        .collect();
    assert_eq!(
        clean.len(),
        1,
        "the real next periodic read must not be lost"
    );
    response(&mut e, NOW + 180_010., clean[0].id, 200, empty);
    assert!(
        e.store().order("one").is_none(),
        "a fresh clean absence removes a genuinely gone order"
    );
}

#[test]
fn an_unconfirmed_market_row_outrun_by_the_stream_is_eventually_checked_again() {
    let (mut e, startup, socket) = started();
    seed(&mut e, &startup);
    authenticate(&mut e, socket);
    e.drain_actions().for_each(drop);
    push_orders(
        &mut e,
        socket,
        "snapshot",
        1,
        &execution("PartiallyFilled", "4", "10.4", 1_700_000_000_000_000_001),
    );
    let actions: Vec<_> = e.drain_actions().collect();
    let first = request(&actions, "/g-orders/activeList");
    let newer = execution("PartiallyFilled", "5", "9.4", 1_700_000_000_150_000_000);
    e.handle(
        NOW + 150.,
        Event::WsMessage {
            socket,
            text: &format!(r#"{{"type":"incremental","sequence":2,"orders_p":[{newer}]}}"#),
        },
    );
    assert_eq!(e.store().order("one").unwrap().filled, 5.);
    response(
        &mut e,
        NOW + 200.,
        first.id,
        200,
        r#"{"code":10002,"msg":"OM_ORDER_NOT_FOUND","data":null}"#,
    );
    assert_eq!(
        e.store().order("one").unwrap().filled,
        5.,
        "the first stale read must keep the live row"
    );
    let after: Vec<_> = e.drain_actions().collect();
    let mut later = requests(&after)
        .into_iter()
        .filter(|r| r.url.contains("/g-orders/activeList"))
        .count();
    let mut next = timer(&startup, NOW + 60_000.);
    for tick in [60_000, 120_000, 180_000] {
        for at in (tick - 55_000..tick).step_by(5_000) {
            e.handle(
                NOW + at as f64,
                Event::WsMessage {
                    socket,
                    text: r#"{"id":1201,"error":null,"result":"pong"}"#,
                },
            );
            let a: Vec<_> = e.drain_actions().collect();
            later += requests(&a)
                .iter()
                .filter(|r| r.url.contains("/g-orders/activeList"))
                .count();
        }
        e.handle(NOW + tick as f64, Event::TimerFired { timer: next });
        let a: Vec<_> = e.drain_actions().collect();
        later += requests(&a)
            .iter()
            .filter(|r| r.url.contains("/g-orders/activeList"))
            .count();
        next = timer(&a, NOW + tick as f64 + 60_000.);
    }
    assert!(
        later > 0,
        "a saved unconfirmed Market row must not be forgotten forever; no later activeList read was issued"
    );
}

fn subscription_receipts(frame: &[u8]) -> Vec<(String, u32, f64)> {
    use safe_cex_engine::wire::{section, sections};
    let stats = sections(frame)
        .find(|(kind, _)| *kind == section::MESSAGE_HANDLER_STATS)
        .unwrap()
        .1;
    let strings = sections(frame)
        .find(|(kind, _)| *kind == section::STRINGS)
        .unwrap()
        .1;
    let count = u32::from_le_bytes(strings[..4].try_into().unwrap()) as usize;
    let text = |index: usize| {
        let start =
            u32::from_le_bytes(strings[4 + index * 4..8 + index * 4].try_into().unwrap()) as usize;
        let end =
            u32::from_le_bytes(strings[8 + index * 4..12 + index * 4].try_into().unwrap()) as usize;
        let base = 4 + (count + 1) * 4;
        std::str::from_utf8(&strings[base + start..base + end])
            .unwrap()
            .to_owned()
    };
    let rows: Vec<_> = stats[8..]
        .as_chunks::<24>()
        .0
        .iter()
        .map(|row| {
            (
                text(u32::from_le_bytes(row[4..8].try_into().unwrap()) as usize),
                u32::from_le_bytes(row[8..12].try_into().unwrap()),
                f64::from_le_bytes(row[16..24].try_into().unwrap()),
            )
        })
        .collect();
    assert_eq!(
        rows.len(),
        u32::from_le_bytes(stats[..4].try_into().unwrap()) as usize
    );
    rows
}

#[test]
fn subscription_receipt_observes_authenticated_aop_data_but_not_pongs() {
    let (mut e, actions, socket) = started();
    seed(&mut e, &actions);
    authenticate(&mut e, socket);
    assert!(
        e.drain_actions()
            .any(|a| matches!(a, Action::WsSend { text, .. } if text.contains("aop_p.subscribe")))
    );
    let receipt = |rows: &[(String, u32, f64)]| {
        let row = rows
            .iter()
            .find(|(topic, _, _)| topic.ends_with(".aop_p.subscribe"))
            .unwrap();
        (row.1, row.2)
    };
    let rows = subscription_receipts(e.snapshot_frame(NOW + 1.));
    let untouched = receipt(&rows);
    assert_eq!(untouched.0, 1);
    assert!(untouched.1.is_nan());
    push_orders(
        &mut e,
        socket,
        "snapshot",
        1,
        &order("New", 1_700_000_000_000_000_001),
    );
    assert_eq!(e.store().order("one").unwrap().status, OrderStatus::Open);
    let rows = subscription_receipts(e.snapshot_frame(NOW + 101.));
    assert_eq!(receipt(&rows), (3, 1.));
    e.handle(
        NOW + 200.,
        Event::WsMessage {
            socket,
            text: r#"{"result":"pong"}"#,
        },
    );
    let rows = subscription_receipts(e.snapshot_frame(NOW + 201.));
    assert_eq!(receipt(&rows), (3, 101.));
}

#[test]
fn review_b_a_lost_row_a_snapshot_reports_filled_is_not_cancelled() {
    let (mut e, a, s) = started();
    seed(&mut e, &a);
    authenticate(&mut e, s);
    push_orders(&mut e, s, "snapshot", 1, &order("New", 1));
    assert!(e.store().order("one").is_some());
    // A stale read drops the resting row; the store keeps its open copy.
    e.store_mut().set_orders(vec![]);
    let filled = order("Filled", 2)
        .replace(r#""cumQty":"0""#, r#""cumQty":"0.3""#)
        .replace(r#""leavesQty":"0.3""#, r#""leavesQty":"0""#);
    push_orders(&mut e, s, "snapshot", 2, &filled);
    assert!(e.store().order("one").is_none());
    e.drain_actions().for_each(drop);
    e.handle(
        NOW + 200.,
        Event::Command(Command::CancelOrders {
            command: 9,
            ids: vec!["one".into()],
        }),
    );
    let sent: Vec<_> = requests(&e.drain_actions().collect::<Vec<_>>())
        .into_iter()
        .filter(|r| r.url.contains("/g-orders"))
        .map(|r| r.url)
        .collect();
    assert!(
        sent.is_empty(),
        "a snapshot said the order filled, yet its stale copy reached the wire: {sent:?}"
    );
}

/// Sends a cancel for `id` and returns the g-orders requests it put on the wire.
fn review_b_c_cancel_requests(e: &mut Engine<PhemexPerpetuals>, id: &str) -> Vec<String> {
    e.drain_actions().for_each(drop);
    e.handle(
        NOW + 300.,
        Event::Command(Command::CancelOrders {
            command: 19,
            ids: vec![id.into()],
        }),
    );
    requests(&e.drain_actions().collect::<Vec<_>>())
        .into_iter()
        .filter(|r| r.url.contains("/g-orders"))
        .map(|r| r.url)
        .collect()
}

#[test]
fn review_b_c_a_lost_row_an_unapplied_incremental_row_reports_filled_is_forgotten() {
    let (mut e, a, s) = started();
    seed(&mut e, &a);
    authenticate(&mut e, s);
    push_orders(&mut e, s, "snapshot", 1, &order("New", 5));
    e.store_mut().set_orders(vec![]);
    // An out-of-order Filled row is not applied as the row, yet the order is over.
    let filled = order("Filled", 2)
        .replace(r#""cumQty":"0""#, r#""cumQty":"0.3""#)
        .replace(r#""leavesQty":"0.3""#, r#""leavesQty":"0""#);
    push_orders(&mut e, s, "incremental", 2, &filled);
    assert!(e.store().order("one").is_none());
    assert!(e.store().lost_order("one").is_none());
    let sent = review_b_c_cancel_requests(&mut e, "one");
    assert!(
        sent.is_empty(),
        "a filled order's stale copy reached the wire: {sent:?}"
    );
}

/// CodeRabbit (#4482): an unreadable finished row older than the order's native version
/// keeps its lost copy, which may be the only evidence a cancel by id can route on.
#[test]
fn an_older_unreadable_cancel_keeps_the_lost_copy_a_cancel_needs() {
    let (mut e, a, s) = started();
    seed(&mut e, &a);
    authenticate(&mut e, s);
    push_orders(&mut e, s, "snapshot", 1, &order("New", 5));
    e.store_mut().set_orders(vec![]);
    let older = order("Canceled", 2).replace("Limit", "FutureKind");
    push_orders(&mut e, s, "incremental", 2, &older);
    assert!(e.store().lost_order("one").is_some());
    let sent = review_b_c_cancel_requests(&mut e, "one");
    assert_eq!(
        sent.len(),
        1,
        "the live order's cancel never reached the wire"
    );
}

#[test]
fn review_b_c_a_lost_bracket_finished_on_a_discarded_snapshot_forgets_its_legs() {
    let (mut e, a, s) = started();
    seed(&mut e, &a);
    authenticate(&mut e, s);
    let bracket = |status: &str, time: u64| {
        order(status, time).replace(
            r#""priceRp":"69000""#,
            r#""priceRp":"69000","stopLossRp":"68000","takeProfitRp":"70000""#,
        )
    };
    push_orders(&mut e, s, "snapshot", 1, &bracket("New", 1));
    assert!(e.store().order("one__stop_loss").is_some());
    e.store_mut().set_orders(vec![]);
    assert!(e.store().lost_order("one__stop_loss").is_some());
    push_orders(&mut e, s, "snapshot", 2, &bracket("Canceled", 2));
    for leg in ["one__stop_loss", "one__take_profit"] {
        assert!(e.store().lost_order(leg).is_none(), "{leg} kept");
    }
}

#[test]
fn review_a_a_lost_row_a_snapshot_after_reconnect_reports_filled_is_forgotten() {
    let (mut e, a, s) = started();
    seed(&mut e, &a);
    authenticate(&mut e, s);
    push_orders(&mut e, s, "snapshot", 1, &order("New", 1));
    // A stale read drops the resting row; the store keeps its open copy.
    e.store_mut().set_orders(vec![]);
    assert!(e.store().lost_order("one").is_some());
    e.drain_actions().for_each(drop);
    e.handle(
        NOW + 200.,
        Event::WsClosed {
            socket: s,
            code: 1006,
        },
    );
    let (retry, at) = e
        .drain_actions()
        .find_map(|a| match a {
            Action::SetTimer { timer, at_ms } => Some((timer, at_ms)),
            _ => None,
        })
        .expect("reconnect timer");
    e.handle(at, Event::TimerFired { timer: retry });
    let fresh = e
        .drain_actions()
        .find_map(|a| match a {
            Action::WsConnect {
                socket,
                channel: Some(safe_cex_engine::SocketChannel::Private),
                ..
            } => Some(socket),
            _ => None,
        })
        .expect("private reconnect");
    authenticate(&mut e, fresh);
    // The new connection's snapshot, applied in full, reports the order filled.
    let filled = order("Filled", 2)
        .replace(r#""cumQty":"0""#, r#""cumQty":"0.3""#)
        .replace(r#""leavesQty":"0.3""#, r#""leavesQty":"0""#);
    let other = order("New", 3).replace("\"one\"", "\"two\"");
    push_orders(&mut e, fresh, "snapshot", 1, &format!("{filled},{other}"));
    assert!(e.store().order("two").is_some(), "snapshot did not apply");
    assert!(e.store().order("one").is_none());
    assert!(e.store().lost_order("one").is_none());
    let sent = review_b_c_cancel_requests(&mut e, "one");
    assert!(
        sent.is_empty(),
        "a filled order's stale copy reached the wire: {sent:?}"
    );
}

#[test]
fn rejected_first_stream_position_fences_both_older_rest_slices() {
    let (mut e, actions, socket) = started();
    seed(&mut e, &actions);
    authenticate(&mut e, socket);
    assert!(e.store().positions_complete());
    let held = refresh(&mut e, NOW + 2000.0);
    e.handle(
        NOW + 2100.0,
        Event::WsMessage {
            socket,
            text: r#"{"positions_p":[{"symbol":"BTCUSDT","size":"bad"}]}"#,
        },
    );
    assert!(!e.store().positions_complete());
    for currency in ["USDT", "USDC"] {
        let request = request(&held, &format!("currency={currency}"));
        response(
            &mut e,
            NOW + 2200.0,
            request.id,
            200,
            &envelope(currency, 1000.0, 0.0, ""),
        );
    }
    assert!(!e.store().positions_complete());
}

/// TEAL-1133: a currency not read yet is no zero balance.
#[test]
fn a_slow_currency_leaves_the_balance_unloaded_and_unlisted() {
    use safe_cex_engine::model::Balance;
    for (first, last) in [("USDT", "USDC"), ("USDC", "USDT")] {
        let (mut e, a, _) = started();
        let answer = |e: &mut Engine<PhemexPerpetuals>, currency: &str| {
            let body = if currency == "USDT" {
                envelope("USDT", 1000., 69., BTC)
            } else {
                envelope("USDC", 200., 19., ETH)
            };
            let query = format!("currency={currency}");
            response(e, NOW, request(&a, &query).id, 200, &body);
        };
        answer(&mut e, first);
        let listed = e.store().currency_balances().unwrap();
        assert_eq!(listed.len(), 1, "{last} is not read yet: {listed:?}");
        assert_eq!(listed[0].currency, first);
        assert!(listed[0].balance.total > 0.);
        assert!(!e.store().loaded().balance, "{last} is not read yet");
        assert_eq!(e.store().balance(), &Balance::default());

        answer(&mut e, last);
        assert!(e.store().loaded().balance);
        assert_eq!(e.store().currency_balances().unwrap().len(), 2);
        assert_eq!(e.store().balance().total, 1090.);
    }
}

/// The next cycle's reads, whenever its backoff lets it start, that time, and what was logged.
fn next_cycle(
    e: &mut Engine<PhemexPerpetuals>,
    mut actions: Vec<Action>,
) -> (f64, Vec<Action>, Vec<String>) {
    let mut timers: Vec<_> = actions
        .iter()
        .filter_map(|a| match a {
            Action::SetTimer { timer, at_ms } => Some((*at_ms, *timer)),
            _ => None,
        })
        .collect();
    timers.sort_by(|a, b| a.0.total_cmp(&b.0));
    let mut logs = Vec::new();
    for (at, timer) in timers {
        logs.extend(actions.iter().filter_map(|a| match a {
            Action::Notice(Notice::Event(event)) => Some(event.message.clone()),
            _ => None,
        }));
        e.handle(at, Event::TimerFired { timer });
        actions = e.drain_actions().collect();
        if requests(&actions)
            .iter()
            .any(|r| r.url.contains("accountPositions"))
        {
            logs.extend(actions.iter().filter_map(|a| match a {
                Action::Notice(Notice::Event(event)) => Some(event.message.clone()),
                _ => None,
            }));
            return (at, actions, logs);
        }
    }
    panic!("no further account read");
}

const NO_WALLET: &str =
    r#"{"code":11097,"msg":"TE_CANNOT_FIND_WALLET_OF_THIS_CURRENCY","data":null}"#;

fn read_ok(e: &mut Engine<PhemexPerpetuals>, a: &[Action], now: f64, currency: &str) {
    let body = match currency {
        "USDT" => envelope("USDT", 1000., 69., BTC),
        _ => envelope("USDC", 200., 19., ETH),
    };
    let id = request(a, &format!("currency={currency}")).id;
    response(e, now, id, 200, &body);
}

/// TEAL-1133: a currency that keeps failing is no reading, never 0, and stops holding back
/// the other after three misses. Each miss is reported, and it is asked until it answers.
#[test]
fn a_currency_that_keeps_failing_holds_back_only_itself() {
    for (status, body) in [
        (503, "unavailable"),
        (429, "slow down"),
        (429, NO_WALLET),
        (
            200,
            r#"{"code":11028,"msg":"TE_CURRENCY_INVALID","data":null}"#,
        ),
        (400, r#"{"code":99999,"msg":"unknown","data":null}"#),
    ] {
        for (good, bad) in [("USDT", "USDC"), ("USDC", "USDT")] {
            let (mut e, mut a, _) = started();
            let mut now = NOW;
            for miss in 1..=4 {
                read_ok(&mut e, &a, now, good);
                let id = request(&a, &format!("currency={bad}")).id;
                response(&mut e, now, id, status, body);
                assert!(listed(&e, good).unwrap().total > 0.);
                assert_eq!(e.store().loaded().balance, miss >= 3, "{status} {body}");
                match listed(&e, bad) {
                    None => assert!(miss < 3),
                    Some(row) => assert!(miss >= 3 && row.total.is_nan() && row.free.is_nan()),
                }
                if miss >= 3 {
                    assert_eq!(e.store().balance().total, listed(&e, good).unwrap().total);
                }
                let drained: Vec<_> = e.drain_actions().collect();
                let (at, reads, logs) = next_cycle(&mut e, drained);
                let named = format!("Phemex {bad} account read");
                assert!(logs.iter().any(|m| m.contains(&named)), "{logs:?}");
                (now, a) = (at, reads);
            }
            read_ok(&mut e, &a, now, bad);
            read_ok(&mut e, &a, now, good);
            assert_eq!(e.store().balance().total, 1090.);
            assert!(listed(&e, bad).unwrap().total > 0.);
        }
    }
}

/// Unanswered reads count as misses too, but only for the currency that did not answer.
#[test]
fn a_currency_that_never_answers_holds_back_only_itself() {
    let (mut e, mut a, _) = started();
    let mut now = NOW;
    for miss in 1..=3 {
        read_ok(&mut e, &a, now, "USDT");
        a.extend(e.drain_actions());
        let deadline = timer(&a, now + 20_000.);
        now += 20_000.;
        assert!(!e.store().loaded().balance);
        e.handle(now, Event::TimerFired { timer: deadline });
        assert_eq!(e.store().loaded().balance, miss == 3);
        let drained: Vec<_> = e.drain_actions().collect();
        (now, a, _) = next_cycle(&mut e, drained);
    }
    assert!(listed(&e, "USDC").unwrap().total.is_nan());
    assert_eq!(e.store().balance().total, 990.);
}

/// With nothing read at all there is no balance, however often the reads fail.
#[test]
fn no_currency_read_never_loads_a_balance() {
    let (mut e, mut a, _) = started();
    e.set_account_startup(true); // As every host does for an account.
    let mut now = NOW;
    let mut watched = false;
    while !watched {
        assert!(now < NOW + 120_000., "the wait was never reported");
        for (currency, status, body) in [("USDT", 503, "down"), ("USDC", 200, NO_WALLET)] {
            let id = request(&a, &format!("currency={currency}")).id;
            response(&mut e, now, id, status, body);
        }
        assert!(!e.store().loaded().balance);
        assert_eq!(e.store().currency_balances(), None);
        let drained: Vec<_> = e.drain_actions().collect();
        let (at, reads, logs) = next_cycle(&mut e, drained);
        watched = logs
            .iter()
            .any(|m| m.starts_with("Startup incomplete") && m.contains("balance"));
        (now, a) = (at, reads);
    }
}

/// A definite "no such wallet" is a read with nothing in it: not listed, not waited for, not a
/// failure. A wallet opened later is listed from its first read.
#[test]
fn a_currency_with_no_wallet_is_read_and_left_out() {
    for status in [200, 400] {
        for first in ["USDT", "USDC"] {
            let (mut e, a, _) = started();
            for currency in [first, if first == "USDT" { "USDC" } else { "USDT" }] {
                if currency == "USDT" {
                    read_ok(&mut e, &a, NOW, "USDT");
                } else {
                    let id = request(&a, "currency=USDC").id;
                    response(&mut e, NOW, id, status, NO_WALLET);
                }
            }
            assert!(e.store().loaded().balance);
            assert_eq!(e.store().balance().total, 990.);
            assert_eq!(listed(&e, "USDC"), None);
            assert_eq!(e.store().positions().len(), 1);
            let drained: Vec<_> = e.drain_actions().collect();
            let (now, a, logs) = next_cycle(&mut e, drained);
            assert!(!logs.iter().any(|m| m.contains("account read")), "{logs:?}");
            assert!(now <= NOW + 2_000., "no failure backoff");
            read_ok(&mut e, &a, now, "USDC");
            assert_eq!(e.store().balance().total, 1090.);
            assert!(listed(&e, "USDC").is_some());
        }
    }
}

/// After a stream gap a "no such wallet" answer relists its own currency only: the positions
/// stay stale until the other one is listed again too.
#[test]
fn no_wallet_ends_a_positions_gap_for_its_own_currency_only() {
    for first in ["USDC", "USDT"] {
        let (mut e, a, s) = started();
        read_ok(&mut e, &a, NOW, "USDT");
        let id = request(&a, "currency=USDC").id;
        response(&mut e, NOW, id, 200, NO_WALLET);
        authenticate(&mut e, s);
        e.handle(
            NOW,
            Event::WsClosed {
                socket: s,
                code: 1006,
            },
        );
        assert!(e.store().loaded().positions_stale);
        let drained: Vec<_> = a.into_iter().chain(e.drain_actions()).collect();
        let (now, a, _) = next_cycle(&mut e, drained);
        for currency in [first, if first == "USDT" { "USDC" } else { "USDT" }] {
            assert!(e.store().loaded().positions_stale, "{currency} not listed");
            if currency == "USDT" {
                read_ok(&mut e, &a, now, "USDT");
            } else {
                let id = request(&a, "currency=USDC").id;
                response(&mut e, now, id, 200, NO_WALLET);
            }
        }
        assert!(!e.store().loaded().positions_stale);
    }
}

/// A position proves the wallet: until its balance is read its currency is no reading, and a
/// later "no such wallet" changes nothing.
#[test]
fn a_position_overrules_no_wallet() {
    let (mut e, a, s) = started();
    read_ok(&mut e, &a, NOW, "USDT");
    let id = request(&a, "currency=USDC").id;
    response(&mut e, NOW, id, 200, NO_WALLET);
    authenticate(&mut e, s);
    ws(
        &mut e,
        s,
        &format!(r#"{{"type":"incremental","sequence":1,"positions_p":[{ETH}]}}"#),
    );
    assert!(e.store().position("ETHUSDC:long").is_some());
    assert!(listed(&e, "USDC").unwrap().total.is_nan());
    assert_eq!(e.store().balance().total, 990.);

    let (mut e, a, _) = started();
    seed(&mut e, &a);
    let drained: Vec<_> = e.drain_actions().collect();
    let (now, a, _) = next_cycle(&mut e, drained);
    let id = request(&a, "currency=USDC").id;
    response(&mut e, now, id, 200, NO_WALLET);
    assert!(e.store().position("ETHUSDC:long").is_some());
    assert_eq!(e.store().balance().total, 1090.);
}

#[test]
fn private_pushes_load_the_balance_only_with_every_currency() {
    let (mut e, _, s) = started();
    authenticate(&mut e, s);
    // A position push says nothing about any balance.
    ws(
        &mut e,
        s,
        &format!(r#"{{"type":"incremental","sequence":1,"positions_p":[{BTC}]}}"#),
    );
    assert_eq!(e.store().positions().len(), 1);
    assert!(!e.store().loaded().balance);
    assert_eq!(e.store().currency_balances(), None);
    let account = |sequence: u64, currency: &str| {
        format!(
            r#"{{"type":"incremental","sequence":{sequence},"timestamp":{},"accounts_p":[{{"currency":"{currency}","accountBalanceRv":"200","totalUsedBalanceRv":"19"}}]}}"#,
            1_700_000_001_000_000_000 + sequence
        )
    };
    ws(&mut e, s, &account(2, "USDT"));
    assert!(!e.store().loaded().balance);
    assert_eq!(listed(&e, "USDT").unwrap().used, 19.);
    assert_eq!(listed(&e, "USDC"), None);
    ws(&mut e, s, &account(3, "USDC"));
    assert!(e.store().loaded().balance);
    assert_eq!(e.store().balance().used, 38.);
}

/// A dropped private stream neither stands in for the missing currency nor loses a read one,
/// and an engine for the next session starts from nothing.
#[test]
fn a_reconnect_does_not_load_a_half_read_balance() {
    let (mut e, a, s) = started();
    let usdt = request(&a, "currency=USDT").id;
    response(&mut e, NOW, usdt, 200, &envelope("USDT", 1000., 69., BTC));
    authenticate(&mut e, s);
    e.handle(
        NOW,
        Event::WsClosed {
            socket: s,
            code: 1006,
        },
    );
    assert!(!e.store().loaded().balance);
    assert_eq!(listed(&e, "USDT").unwrap().total, 990.);
    let usdc = request(&a, "currency=USDC").id;
    response(&mut e, NOW, usdc, 200, &envelope("USDC", 200., 19., ETH));
    assert!(e.store().loaded().balance);

    let (next, _, _) = started();
    assert!(!next.store().loaded().balance);
    assert_eq!(next.store().currency_balances(), None);
}
