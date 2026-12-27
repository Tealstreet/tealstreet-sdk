//! Options list and expire while the account runs (TEAL-425): the option listing
//! refreshes two minutes after each expiry, hourly and for a stale chain view,
//! appending new rows and turning expired ones inactive in their slots, with no
//! restart. Perp rows and the explicit `refreshMarkets` path are unchanged.
mod support;
use safe_cex_engine::model::{OptionChainQuery, OptionSettlementStatus};
use safe_cex_engine::{Command, Event, VenueAction};
use support::{Harness, Options};

const EMPTY: &str = r#"{"retCode":0,"retMsg":"OK","result":{"list":[],"nextPageCursor":""}}"#;
/// Expires ten minutes into the session; the harness clock starts at 1 s.
const SOON: &str = "BTC-1JAN70-100-C-USDT";
const LATER: &str = "BTC-25DEC26-100000-C-USDT";
const NEW: &str = "BTC-25DEC26-110000-C-USDT";
const SOON_EXPIRY: f64 = 600_000.;

fn option(symbol: &str, delivery: &str) -> String {
    format!(
        r#"{{"symbol":"{symbol}","status":"Trading","baseCoin":"BTC","quoteCoin":"USDT","settleCoin":"USDT","optionsType":"Call","deliveryTime":"{delivery}","lotSizeFilter":{{"qtyStep":"0.01","minOrderQty":"0.01","maxOrderQty":"100"}},"priceFilter":{{"tickSize":"5","minPrice":"5"}}}}"#
    )
}

fn listing(rows: &[(&str, &str)]) -> String {
    let rows: Vec<_> = rows.iter().map(|(s, d)| option(s, d)).collect();
    format!(
        r#"{{"retCode":0,"retMsg":"OK","result":{{"category":"option","list":[{}],"nextPageCursor":""}}}}"#,
        rows.join(",")
    )
}

fn startup_listing() -> String {
    listing(&[(SOON, "600000"), (LATER, "1798185600000")])
}

fn options(private: bool) -> Options {
    Options {
        enable_option_markets: true,
        public_data_only: !private,
        key: private.then(|| "key".into()),
        secret: private.then(|| "secret".into()),
        ..Options::default()
    }
}

fn respond(h: &mut Harness, path: &str, category: &str, extra: Option<&str>, body: &str) {
    let index = h
        .requests
        .iter()
        .position(|request| {
            request.url.contains(path)
                && request.url.contains(&format!("category={category}"))
                && extra.is_none_or(|extra| request.url.contains(extra))
        })
        .unwrap_or_else(|| panic!("missing {path} {category} {extra:?}"));
    let request = h.requests.remove(index);
    h.reply(request.id, 200, body);
}

fn option_listings(h: &Harness) -> usize {
    h.requests
        .iter()
        .filter(|request| {
            request.url.contains("instruments-info") && request.url.contains("category=option")
        })
        .count()
}

fn ready(private: bool) -> Harness {
    ready_with(
        private,
        &support::untimed(support::INSTRUMENTS),
        &startup_listing(),
    )
}

fn ready_with(private: bool, linear: &str, option: &str) -> Harness {
    let mut h = Harness::started(options(private));
    if private {
        h.respond(
            "/v5/account/info",
            200,
            &support::untimed(support::ACCOUNT_INFO),
        );
        respond(&mut h, "fee-rate", "linear", None, EMPTY);
    }
    respond(
        &mut h,
        "instruments-info",
        "linear",
        Some("status=PreLaunch"),
        EMPTY,
    );
    respond(&mut h, "instruments-info", "option", None, option);
    respond(&mut h, "instruments-info", "linear", None, linear);
    assert!(h.engine.store().loaded().markets);
    respond(
        &mut h,
        "tickers",
        "linear",
        None,
        &support::untimed(support::TICKERS),
    );
    respond(&mut h, "tickers", "option", Some("baseCoin=BTC"), EMPTY);
    assert!(h.engine.store().loaded().tickers);
    for category in ["linear", "option"] {
        let socket = h.socket(&format!("public/{category}")).unwrap();
        h.event(Event::WsOpened { socket });
    }
    if private {
        let socket = h.socket("/private").unwrap();
        h.event(Event::WsOpened { socket });
        h.message("/private", r#"{"op":"auth","success":true}"#);
        h.message("/private", r#"{"op":"subscribe","success":true}"#);
    }
    h.flush_subscriptions();
    h
}

fn symbols(h: &Harness) -> Vec<String> {
    h.engine
        .store()
        .markets()
        .iter()
        .map(|market| market.symbol.clone())
        .collect()
}

fn settlement(h: &Harness) -> Option<OptionSettlementStatus> {
    let options = h.engine.store().position_options().unwrap();
    assert_eq!(options.len(), 1);
    options[0].settlement.as_ref().map(|state| state.status)
}

fn active(h: &Harness, symbol: &str) -> bool {
    h.engine.store().market(symbol).unwrap().active
}

fn chains(h: &mut Harness, command: u32) -> serde_json::Value {
    h.command(Command::FetchOptionChains { command });
    serde_json::from_str(h.result(command).unwrap().as_ref().unwrap()).unwrap()
}

#[test]
fn a_new_option_appends_and_an_expired_one_goes_inactive_in_its_slot_without_restart() {
    let mut h = ready(false);
    let before = symbols(&h);
    let perps: Vec<_> = h.engine.store().markets()[..2].to_vec();
    assert_eq!(&before[2..], [SOON, LATER]);
    assert_eq!(option_listings(&h), 0);
    assert_eq!(
        chains(&mut h, 1)[0]["expiries"],
        serde_json::json!([SOON_EXPIRY, 1798185600000.0])
    );

    // Two minutes after the first expiry the option listing alone refreshes.
    h.advance(SOON_EXPIRY + 120_000. - h.now - 1.);
    assert_eq!(option_listings(&h), 0, "not before expiry plus two minutes");
    h.advance(1.);
    assert_eq!(option_listings(&h), 1);
    assert!(
        !h.requests
            .iter()
            .any(|request| request.url.contains("category=linear")
                && request.url.contains("instruments-info")),
        "perps are never relisted on the option schedule"
    );
    respond(
        &mut h,
        "instruments-info",
        "option",
        None,
        &listing(&[(LATER, "1798185600000"), (NEW, "1798185600000")]),
    );

    assert_eq!(&symbols(&h)[..4], &before[..], "no slot moved");
    assert_eq!(symbols(&h)[4], NEW, "a new option appends");
    assert_eq!(&h.engine.store().markets()[..2], perps.as_slice());
    assert!(!active(&h, SOON), "an expired option stays, inactive");
    assert!(active(&h, LATER) && active(&h, NEW));
    let products = h.engine.store().derivative_products().unwrap();
    assert_eq!(products.len(), 3, "the expired row keeps its terms");
    assert!(!h.deactivated);
    assert_eq!(
        chains(&mut h, 2)[0]["expiries"],
        serde_json::json!([1798185600000.0]),
        "no chain lists an expired option"
    );
    assert!(
        h.engine
            .store()
            .tickers()
            .iter()
            .any(|ticker| ticker.symbol == NEW),
        "a new option gains its ticker row"
    );

    // Then hourly, measured from the last listing.
    h.advance(3_600_000. - 1.);
    assert_eq!(option_listings(&h), 0);
    h.advance(1.);
    assert_eq!(option_listings(&h), 1);
}

#[test]
fn an_option_past_expiry_goes_inactive_before_its_listing_answers() {
    let mut h = ready(false);
    let index = h.engine.store().market_index(SOON).unwrap();
    h.advance(SOON_EXPIRY + 120_000. - h.now);
    assert_eq!(option_listings(&h), 1, "the listing is still in flight");
    assert_eq!(h.engine.store().market_index(SOON), Some(index));
    assert!(!active(&h, SOON));
    assert!(active(&h, LATER));
}

#[test]
fn a_held_expired_option_still_resolves_its_market() {
    let mut h = ready(true);
    for path in ["order/realtime", "position/list"] {
        while h.requests.iter().any(|request| request.url.contains(path)) {
            let request = h.take(path);
            h.reply(request.id, 200, EMPTY);
        }
    }
    let position = format!(
        r#"{{"topic":"position","data":[{{"category":"option","symbol":"{SOON}","side":"Buy","size":"0.2","avgPrice":"10","positionValue":"2","unrealisedPnl":"0","delta":"0.4"}}]}}"#
    );
    h.message("/private", &position);
    assert_eq!(h.engine.store().positions().len(), 1);
    let index = h.engine.store().market_index(SOON).unwrap();

    h.advance(SOON_EXPIRY + 120_000. - h.now);
    respond(
        &mut h,
        "instruments-info",
        "option",
        None,
        &listing(&[(LATER, "1798185600000")]),
    );
    let held = &h.engine.store().positions()[0];
    assert_eq!(held.symbol, SOON);
    assert_eq!(h.engine.store().market_index(&held.symbol), Some(index));
    assert!(!h.engine.store().market(&held.symbol).unwrap().active);
    assert!(
        h.engine
            .store()
            .derivative_products()
            .unwrap()
            .iter()
            .any(|product| product.market == index && product.strike == Some(100.))
    );
    let settlement = h.engine.store().option_settlement(SOON, h.now).unwrap();
    assert_eq!(settlement.status, OptionSettlementStatus::Pending);
    assert!(!h.deactivated);
}

#[test]
fn a_position_awaits_settlement_on_the_venue_clock_that_expires_its_market() {
    let mut h = ready(true);
    let position = format!(
        r#"{{"topic":"position","data":[{{"category":"option","symbol":"{SOON}","side":"Buy","size":"0.2","avgPrice":"10","positionValue":"2","unrealisedPnl":"0"}}]}}"#
    );
    h.message("/private", &position);
    assert_eq!(settlement(&h), None, "live");
    // Bybit's clock is past the expiry while this host's is minutes short of it.
    let request = h.take("position/list");
    let answered = EMPTY.replacen('{', &format!(r#"{{"time":{},"#, SOON_EXPIRY + 60_000.), 1);
    h.reply(request.id, 200, &answered);
    assert!(h.now < SOON_EXPIRY);
    h.message("/private", &position);
    assert_eq!(settlement(&h), Some(OptionSettlementStatus::Pending));
}

#[test]
fn a_chain_view_refreshes_a_listing_older_than_a_minute() {
    let mut h = ready(false);
    let query = || OptionChainQuery {
        underlying: "BTC".into(),
        ..serde_json::from_str(r#"{"underlying":"BTC"}"#).unwrap()
    };
    h.command(Command::FetchOptionChain {
        command: 1,
        query: query(),
    });
    assert_eq!(option_listings(&h), 0, "a fresh listing answers as it is");
    h.advance(60_000.);
    h.command(Command::FetchOptionChain {
        command: 2,
        query: query(),
    });
    assert_eq!(option_listings(&h), 1);
    h.command(Command::FetchOptionChain {
        command: 3,
        query: query(),
    });
    assert_eq!(option_listings(&h), 1, "one walk at a time");
    respond(
        &mut h,
        "instruments-info",
        "option",
        None,
        &listing(&[
            (SOON, "600000"),
            (LATER, "1798185600000"),
            (NEW, "1798185600000"),
        ]),
    );
    assert_eq!(symbols(&h).last().map(String::as_str), Some(NEW));
}

#[test]
fn a_failed_or_empty_option_listing_keeps_the_catalogue_and_retries_in_a_minute() {
    for body in [EMPTY, r#"{"retCode":10016,"retMsg":"server error"}"#] {
        let mut h = ready(false);
        let before = h.engine.store().markets().to_vec();
        h.advance(SOON_EXPIRY + 120_000. - h.now);
        respond(&mut h, "instruments-info", "option", None, body);
        assert_eq!(h.engine.store().markets()[..2], before[..2]);
        assert!(h.engine.store().market(LATER).unwrap().active);
        // The listed catalogue survives too: a chain view still answers from it.
        h.command(Command::FetchOptionChains { command: 7 });
        assert!(h.result(7).unwrap().is_ok());
        assert_eq!(option_listings(&h), 0);
        h.advance(60_000.);
        assert_eq!(option_listings(&h), 1, "{body}");
    }
}

#[test]
fn refresh_markets_supersedes_a_running_option_walk_and_lists_everything() {
    let mut h = ready(false);
    h.advance(SOON_EXPIRY + 120_000. - h.now);
    let stale = h.take("category=option");
    h.command(Command::Venue {
        command: 9,
        action: VenueAction::RefreshMarkets,
    });
    h.reply(stale.id, 200, &listing(&[(NEW, "1798185600000")]));
    assert!(
        h.engine.store().market(NEW).is_none(),
        "the superseded walk never commits"
    );
    respond(
        &mut h,
        "instruments-info",
        "linear",
        Some("status=PreLaunch"),
        EMPTY,
    );
    respond(
        &mut h,
        "instruments-info",
        "linear",
        None,
        &support::untimed(support::INSTRUMENTS),
    );
    respond(
        &mut h,
        "instruments-info",
        "option",
        None,
        &listing(&[(LATER, "1798185600000"), (NEW, "1798185600000")]),
    );
    assert!(h.result(9).unwrap().is_ok(), "{:?}", h.result(9));
    assert_eq!(symbols(&h)[2..], [SOON, LATER, NEW]);
    assert!(!active(&h, SOON));
}

#[test]
fn a_shared_feed_account_refreshes_options_while_refresh_markets_still_refuses() {
    use safe_cex_engine::{ErrorKind, Notice, PublicFeedPolicy};
    let mut engine = support::engine(options(false));
    engine
        .set_public_feed_policy(PublicFeedPolicy::Shared)
        .unwrap();
    let mut h = Harness::started_engine(engine);
    respond(
        &mut h,
        "instruments-info",
        "linear",
        Some("status=PreLaunch"),
        EMPTY,
    );
    respond(
        &mut h,
        "instruments-info",
        "option",
        None,
        &startup_listing(),
    );
    respond(
        &mut h,
        "instruments-info",
        "linear",
        None,
        &support::untimed(support::INSTRUMENTS),
    );
    assert!(h.engine.store().loaded().markets);
    h.notices.clear();
    h.command(Command::Venue {
        command: 5,
        action: VenueAction::RefreshMarkets,
    });
    assert!(h.notices.iter().any(|notice| matches!(notice, Notice::CommandFailed { command: 5, error } if error.kind == Some(ErrorKind::Unsupported))));
    h.advance(SOON_EXPIRY + 120_000. - h.now);
    respond(
        &mut h,
        "instruments-info",
        "option",
        None,
        &listing(&[(LATER, "1798185600000"), (NEW, "1798185600000")]),
    );
    assert_eq!(symbols(&h)[2..], [SOON, LATER, NEW]);
    assert!(!active(&h, SOON));
}

#[test]
fn a_frame_fed_engine_lists_and_expires_options_from_its_own_instrument_read() {
    // The page engine that signs LOCAL and COSIGNED writes keeps its own market rows.
    let mut engine = support::engine(Options {
        enable_option_markets: true,
        key: Some("fixture-public".into()),
        secret: Some("fixture-provider".into()),
        ..Options::default()
    });
    engine.set_frame_fed().unwrap();
    let mut h = Harness::started_engine(engine);
    respond(
        &mut h,
        "instruments-info",
        "linear",
        Some("status=PreLaunch"),
        EMPTY,
    );
    respond(
        &mut h,
        "instruments-info",
        "option",
        None,
        &startup_listing(),
    );
    respond(
        &mut h,
        "instruments-info",
        "linear",
        None,
        &support::untimed(support::INSTRUMENTS),
    );
    assert!(h.engine.store().loaded().markets);
    h.advance(SOON_EXPIRY + 120_000. - h.now);
    assert!(
        !active(&h, SOON),
        "an expired option goes inactive in place"
    );
    respond(
        &mut h,
        "instruments-info",
        "option",
        None,
        &listing(&[(LATER, "1798185600000"), (NEW, "1798185600000")]),
    );
    assert_eq!(symbols(&h)[2..], [SOON, LATER, NEW]);
    assert!(h.sockets.is_empty(), "still no sockets");
}

#[test]
fn a_scheduled_refresh_during_a_failed_full_walk_retries_in_a_minute() {
    let mut h = ready(false);
    h.advance(SOON_EXPIRY + 120_000. - h.now - 5_000.);
    h.command(Command::Venue {
        command: 9,
        action: VenueAction::RefreshMarkets,
    });
    // The option schedule fires while the full walk is still in flight.
    h.advance(5_000.);
    assert_eq!(
        option_listings(&h),
        1,
        "only the full walk's option listing"
    );
    let full = h.take("category=option");
    h.reply(full.id, 200, r#"{"retCode":10016,"retMsg":"server error"}"#);
    assert!(h.result(9).unwrap().is_err());
    h.requests.clear();
    h.advance(60_000.);
    assert_eq!(
        option_listings(&h),
        1,
        "the schedule survives the failed walk"
    );
}

#[test]
fn refresh_markets_refuses_an_empty_option_listing_instead_of_expiring_every_option() {
    let mut h = ready(false);
    h.command(Command::Venue {
        command: 9,
        action: VenueAction::RefreshMarkets,
    });
    respond(
        &mut h,
        "instruments-info",
        "linear",
        Some("status=PreLaunch"),
        EMPTY,
    );
    respond(
        &mut h,
        "instruments-info",
        "linear",
        None,
        &support::untimed(support::INSTRUMENTS),
    );
    respond(&mut h, "instruments-info", "option", None, EMPTY);
    assert!(h.result(9).unwrap().is_err());
    assert!(active(&h, LATER));
}

#[test]
fn a_chain_view_waits_a_minute_after_a_failed_listing_before_trying_again() {
    let mut h = ready(false);
    let query = || -> OptionChainQuery { serde_json::from_str(r#"{"underlying":"BTC"}"#).unwrap() };
    h.advance(60_000.);
    h.command(Command::FetchOptionChain {
        command: 1,
        query: query(),
    });
    assert_eq!(option_listings(&h), 1);
    respond(
        &mut h,
        "instruments-info",
        "option",
        None,
        r#"{"retCode":10016,"retMsg":"server error"}"#,
    );
    for command in 2..12 {
        h.advance(2_000.);
        h.command(Command::FetchOptionChain {
            command,
            query: query(),
        });
    }
    assert_eq!(
        option_listings(&h),
        0,
        "a failing listing is not retried per chain view"
    );
    h.advance(40_000.);
    h.command(Command::FetchOptionChain {
        command: 20,
        query: query(),
    });
    assert_eq!(
        option_listings(&h),
        1,
        "a minute after the attempt, it tries again"
    );
}

#[test]
fn an_unreleased_listing_expires_and_retries_options_without_a_restart() {
    use safe_cex_engine::Action;
    use safe_cex_engine::request_context::HttpAction;

    for full in [false, true] {
        let mut h = ready(false);
        h.advance(60_000.);
        let command = if full {
            Command::Venue {
                command: 1,
                action: VenueAction::RefreshMarkets,
            }
        } else {
            Command::FetchOptionChain {
                command: 1,
                query: serde_json::from_str(r#"{"underlying":"BTC"}"#).unwrap(),
            }
        };
        h.engine.handle_command(h.now, command, None).unwrap();
        h.engine.prepare_dispatch(h.now);
        let mut held = Vec::new();
        for action in h.engine.drain_actions() {
            match action {
                Action::ManagedHttp(action) => {
                    if let HttpAction::Prepare {
                        preparation,
                        request,
                        ..
                    } = *action
                        && request.url.contains("instruments-info")
                    {
                        held.push(preparation);
                    }
                }
                Action::SetTimer { timer, at_ms } => h.timers.push((timer, at_ms)),
                Action::ClearTimer { timer } => h.timers.retain(|(id, _)| *id != timer),
                _ => {}
            }
        }
        assert_eq!(held.len(), if full { 3 } else { 1 });
        let before = symbols(&h);
        h.advance(30_001.);
        assert!(
            held.iter()
                .all(|token| !h.engine.http_preparation_pending(*token))
        );
        assert_eq!(
            symbols(&h),
            before,
            "a timed out walk cannot edit the catalogue"
        );
        assert_eq!(option_listings(&h), 0);
        h.advance(60_000.);
        assert_eq!(
            option_listings(&h),
            1,
            "the retired walk no longer blocks discovery"
        );
        assert!(
            h.requests
                .iter()
                .all(|request| request.url.contains("category=option"))
        );
        respond(
            &mut h,
            "instruments-info",
            "option",
            None,
            &listing(&[(LATER, "1798185600000"), (NEW, "1798185600000")]),
        );
        assert!(active(&h, NEW));
        h.advance(60_000.);
        assert_eq!(
            option_listings(&h),
            0,
            "successful retry clears its deadline timer"
        );
        if full {
            assert!(h.result(1).unwrap().is_err());
            assert_eq!(
                h.done.iter().filter(|(command, _)| *command == 1).count(),
                1
            );
        }
    }
}

#[test]
fn an_expired_option_book_does_not_resubscribe_after_refresh() {
    let mut h = ready(false);
    h.command(Command::SubscribeOrderBook {
        symbol: SOON.into(),
    });
    h.flush_subscriptions();
    assert!(h.sent_on("public/option").iter().any(|frame| {
        frame.contains("subscribe") && frame.contains(&format!("orderbook.25.{SOON}"))
    }));
    let refresh_at = SOON_EXPIRY + 120_000.;
    while h.now + 10_000. < refresh_at {
        h.advance(10_000.);
        for (path, symbol) in [("public/linear", "BTCUSDT"), ("public/option", LATER)] {
            h.message(path, &format!(
                r#"{{"topic":"tickers.{symbol}","type":"delta","data":{{"symbol":"{symbol}","lastPrice":"100"}}}}"#
            ));
        }
    }
    h.advance(refresh_at - h.now);
    h.flush_subscriptions();
    assert!(
        h.sent_on("public/option").iter().any(|frame| {
            frame.starts_with(r#"{"op":"unsubscribe""#)
                && frame.contains(&format!("orderbook.25.{SOON}"))
        }),
        "expiry stops the book before the listing answers"
    );
    h.sent.clear();
    respond(
        &mut h,
        "instruments-info",
        "option",
        None,
        &listing(&[(LATER, "1798185600000")]),
    );
    h.flush_subscriptions();
    assert!(!active(&h, SOON));
    assert!(!h.sent_on("public/option").iter().any(|frame| {
        frame.starts_with(r#"{"op":"subscribe""#) && frame.contains(&format!("orderbook.25.{SOON}"))
    }));
}

#[test]
fn a_chain_quote_response_omits_inactive_retained_options() {
    let mut h = ready(false);
    h.advance(SOON_EXPIRY + 120_000. - h.now);
    assert!(!active(&h, SOON));
    h.command(Command::FetchOptionChain {
        command: 1,
        query: serde_json::from_str(r#"{"underlying":"BTC"}"#).unwrap(),
    });
    respond(
        &mut h,
        "tickers",
        "option",
        None,
        &format!(
            r#"{{"retCode":0,"result":{{"list":[{{"symbol":"{SOON}"}},{{"symbol":"{LATER}"}}]}}}}"#
        ),
    );
    let rows: serde_json::Value =
        serde_json::from_str(h.result(1).unwrap().as_ref().unwrap()).unwrap();
    assert_eq!(rows.as_array().unwrap().len(), 1);
    assert_eq!(rows[0]["market"]["symbol"], LATER);
}

/// The fixture's second perp, made a dated future delivered five minutes in.
const DATED: &str = "ETHUSDT-1JAN70";

fn delivering_catalogue() -> String {
    let mut body: serde_json::Value =
        serde_json::from_str(&support::untimed(support::INSTRUMENTS)).unwrap();
    let row = &mut body["result"]["list"][1];
    row["symbol"] = DATED.into();
    row["contractType"] = "LinearFutures".into();
    row["deliveryTime"] = "300000".into();
    body.to_string()
}

#[test]
fn an_option_expires_on_time_when_a_failed_listing_defers_the_refresh() {
    let mut h = ready(false);
    h.advance(SOON_EXPIRY - h.now - 10_000.);
    h.command(Command::Venue {
        command: 9,
        action: VenueAction::RefreshMarkets,
    });
    h.advance(9_000.);
    let full = h.take("category=option");
    h.reply(full.id, 200, r#"{"retCode":10016,"retMsg":"server error"}"#);
    assert!(h.result(9).unwrap().is_err());
    h.requests.clear();
    assert!(active(&h, SOON));
    h.advance(1_000.);
    assert!(
        !active(&h, SOON),
        "the expiry wake survives the listing retry"
    );
    assert_eq!(option_listings(&h), 0, "expiry alone sends no listing");
    h.advance(59_000.);
    assert_eq!(
        option_listings(&h),
        1,
        "the retry is still a minute after failure"
    );
}

#[test]
fn refresh_markets_refuses_an_empty_listing_after_expiry_turned_the_last_option_inactive() {
    let mut h = ready_with(
        false,
        &support::untimed(support::INSTRUMENTS),
        &listing(&[(SOON, "600000")]),
    );
    h.advance(SOON_EXPIRY - h.now - 5_000.);
    h.command(Command::Venue {
        command: 9,
        action: VenueAction::RefreshMarkets,
    });
    respond(
        &mut h,
        "instruments-info",
        "linear",
        Some("status=PreLaunch"),
        EMPTY,
    );
    respond(
        &mut h,
        "instruments-info",
        "linear",
        None,
        &support::untimed(support::INSTRUMENTS),
    );
    h.advance(5_000.);
    assert!(!active(&h, SOON));
    respond(&mut h, "instruments-info", "option", None, EMPTY);
    assert!(h.result(9).unwrap().is_err(), "{:?}", h.result(9));
}

#[test]
fn an_option_only_catalogue_keeps_listing_options() {
    let linear = r#"{"retCode":0,"retMsg":"OK","result":{"category":"linear","list":[],"nextPageCursor":""}}"#;
    let mut h = ready_with(false, linear, &startup_listing());
    assert_eq!(symbols(&h), [SOON, LATER]);
    h.advance(SOON_EXPIRY + 120_000. - h.now);
    respond(
        &mut h,
        "instruments-info",
        "option",
        None,
        &listing(&[(LATER, "1798185600000"), (NEW, "1798185600000")]),
    );
    assert_eq!(symbols(&h), [SOON, LATER, NEW]);
}

#[test]
fn an_option_listing_leaves_a_delivered_future_for_its_usual_paths() {
    // Removing a non-option row would close every shared-feed client on the option schedule.
    let mut h = ready_with(false, &delivering_catalogue(), &startup_listing());
    assert!(symbols(&h).iter().any(|symbol| symbol == DATED));
    h.advance(SOON_EXPIRY + 120_000. - h.now);
    respond(
        &mut h,
        "instruments-info",
        "option",
        None,
        &listing(&[(LATER, "1798185600000"), (NEW, "1798185600000")]),
    );
    assert_eq!(symbols(&h).last().map(String::as_str), Some(NEW));
    assert!(symbols(&h).iter().any(|symbol| symbol == DATED));
}
