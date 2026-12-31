//! TEAL-244: WEEX has no regular-order modify, so a limit amend cancels and then places.
//! A replacement past the published `buyLimitPriceRatio`/`sellLimitPriceRatio` band would
//! be refused after the cancel had landed; the amend now refuses it before any write.
mod support;

use safe_cex_engine::model::*;
use safe_cex_engine::store::MarketSetting;
use safe_cex_engine::{Action, Command, Engine, Event, HttpRequest, Method, Notice, Response};
use safe_cex_venue_weex::WeexFutures;
use serde_json::{Value, json};
use support::PreparedActions;
use support::setup::Options;

const NOW: f64 = 1_773_295_700_000.0;
/// BTCUSDT as live `exchangeInfo` publishes it (weex-public tape), ratios included.
const BANDED: &str = r#"{"symbols":[{"symbol":"BTCUSDT","baseAsset":"BTC","quoteAsset":"USDT","marginAsset":"USDT","contractType":"PERPETUAL","pricePrecision":1,"quantityPrecision":4,"contractVal":0.0001,"forwardContractFlag":true,"minLeverage":1,"maxLeverage":400,"buyLimitPriceRatio":0.01,"sellLimitPriceRatio":0.01,"makerFeeRate":0.0002,"takerFeeRate":0.0008,"minOrderSize":0.0001,"maxOrderSize":2000}]}"#;
const UNBANDED: &str = r#"{"symbols":[{"symbol":"BTCUSDT","baseAsset":"BTC","quoteAsset":"USDT","marginAsset":"USDT","pricePrecision":1,"quantityPrecision":4,"contractVal":0.0001,"minOrderSize":0.0001,"maxOrderSize":2000,"maxLeverage":400}]}"#;

fn respond(e: &mut Engine<WeexFutures>, request: &HttpRequest, body: &str) -> Vec<Action> {
    e.handle(
        NOW,
        Event::HttpResponse {
            request: request.id,
            response: Response {
                status: 200,
                headers: "",
                body,
            },
        },
    );
    e.prepared_actions(NOW).collect()
}
fn find(actions: &[Action], path: &str) -> HttpRequest {
    actions
        .iter()
        .find_map(|a| match a {
            Action::Http(r) if r.url.contains(path) => Some(r.clone()),
            _ => None,
        })
        .unwrap_or_else(|| panic!("no {path} request"))
}
/// A started engine whose catalogue is `info` and whose BTCUSDT mark, last and index are set.
fn engine(info: &str, (mark, last, index): (f64, f64, f64)) -> Engine<WeexFutures> {
    let mut e = support::setup::engine(Options {
        key: Some("key".into()),
        secret: Some("secret".into()),
        passphrase: Some("passphrase".into()),
        ..Options::default()
    });
    e.start(NOW);
    let actions: Vec<_> = e.prepared_actions(NOW).collect();
    let actions = respond(&mut e, &find(&actions, "exchangeInfo"), info);
    let book = find(&actions, "bookTicker");
    respond(
        &mut e,
        &find(&actions, "24hr"),
        r#"[{"symbol":"BTCUSDT","lastPrice":"100000","priceChangePercent":"0","volume":"1","quoteVolume":"1"}]"#,
    );
    respond(
        &mut e,
        &book,
        r#"[{"symbol":"BTCUSDT","bidPrice":"99999.9","askPrice":"100000"}]"#,
    );
    e.drain_actions().for_each(drop);
    e.store_mut().update_ticker("BTCUSDT", |t| {
        t.mark = mark;
        t.last = last;
        t.index = index;
    });
    e.store_mut().update_setting("BTCUSDT", |s| {
        *s = MarketSetting {
            leverage: 20.0,
            margin_type: Some(MarginType::Cross),
            ..MarketSetting::default()
        }
    });
    e
}
fn resting(side: OrderSide, price: f64) -> Order {
    Order {
        id: "1".into(),
        parent_id: None,
        status: OrderStatus::Open,
        symbol: "BTCUSDT".into(),
        kind: OrderType::Limit,
        side,
        price,
        amount: 0.2,
        filled: 0.0,
        remaining: 0.2,
        reduce_only: false,
        close: None,
        client_order_id: None,
        time_in_force: Some(TimeInForce::GoodTillCancel),
        last_update: 0.0,
        trigger_type: None,
        take_profit: None,
        stop_loss: None,
        extra: None,
    }
}
fn amend(e: &mut Engine<WeexFutures>, price: Option<f64>, amount: Option<f64>) -> Vec<Action> {
    e.handle(
        NOW,
        Event::Command(Command::AmendOrder {
            command: 1,
            id: "1".into(),
            price,
            amount,
        }),
    );
    e.prepared_actions(NOW).collect()
}
fn writes(actions: &[Action]) -> Vec<HttpRequest> {
    actions
        .iter()
        .filter_map(|a| match a {
            Action::Http(r) if r.method != Method::Get => Some(r.clone()),
            _ => None,
        })
        .collect()
}
fn failure(actions: &[Action]) -> &safe_cex_engine::VenueError {
    actions
        .iter()
        .find_map(|a| match a {
            Action::Notice(Notice::CommandFailed { error, .. }) => Some(error),
            _ => None,
        })
        .expect("failed command")
}
/// The amend's first write, which on the cancel-then-place path is the cancel.
fn cancel(actions: &[Action]) -> HttpRequest {
    let write = writes(actions).into_iter().next().expect("a write");
    assert_eq!(write.method, Method::Delete, "{}", write.url);
    write
}
fn refused_untouched(e: &Engine<WeexFutures>, actions: &[Action]) -> String {
    assert!(writes(actions).is_empty(), "{:?}", writes(actions));
    let error = failure(actions);
    assert_eq!(error.outcome, Some(safe_cex_engine::Outcome::NotSent));
    assert_eq!(e.store().order("1").unwrap().status, OrderStatus::Open);
    error.legacy_text()
}

#[test]
fn a_buy_moved_past_the_band_is_refused_before_the_cancel() {
    let mut e = engine(BANDED, (100_000.0, 100_000.0, 100_000.0));
    e.store_mut()
        .upsert_order(resting(OrderSide::Buy, 99_000.0));
    let actions = amend(&mut e, Some(101_000.1), None);
    assert_eq!(
        refused_untouched(&e, &actions),
        "Your BTCUSDT order was not changed: WEEX refuses a buy limit above 101000 (1% from the current price)"
    );
}

#[test]
fn a_sell_moved_past_the_band_is_refused_before_the_cancel() {
    let mut e = engine(BANDED, (100_000.0, 100_000.0, 100_000.0));
    e.store_mut()
        .upsert_order(resting(OrderSide::Sell, 101_000.0));
    let actions = amend(&mut e, Some(98_999.9), None);
    assert_eq!(
        refused_untouched(&e, &actions),
        "Your BTCUSDT order was not changed: WEEX refuses a sell limit below 99000 (1% from the current price)"
    );
}

#[test]
fn a_move_on_the_band_edge_cancels_then_places() {
    for (side, from, to) in [
        (OrderSide::Buy, 99_000.0, 101_000.0),
        (OrderSide::Sell, 101_000.0, 99_000.0),
    ] {
        let mut e = engine(BANDED, (100_000.0, 100_000.0, 100_000.0));
        e.store_mut().upsert_order(resting(side, from));
        let actions = amend(&mut e, Some(to), None);
        let cancel = cancel(&actions);
        let actions = respond(
            &mut e,
            &cancel,
            &json!([{"orderId":"1","success":true}]).to_string(),
        );
        let replacement = writes(&actions).pop().expect("replacement");
        let body: Value = serde_json::from_str(replacement.body.as_deref().unwrap()).unwrap();
        assert_eq!(body["batchOrders"][0]["price"], to.to_string(), "{side:?}");
    }
}

#[test]
fn the_tick_rounded_price_is_what_is_checked() {
    // 101000.04 is sent as 101000, inside the band.
    let mut e = engine(BANDED, (100_000.0, 100_000.0, 100_000.0));
    e.store_mut()
        .upsert_order(resting(OrderSide::Buy, 99_000.0));
    cancel(&amend(&mut e, Some(101_000.04), None));
}

#[test]
fn the_strictest_live_reference_sets_the_edge() {
    // WEEX does not name the band's reference price; the lowest buy edge and the highest
    // sell edge across mark, last and index are used.
    let mut e = engine(BANDED, (100_000.0, 100_500.0, 99_500.0));
    e.store_mut()
        .upsert_order(resting(OrderSide::Buy, 99_000.0));
    let actions = amend(&mut e, Some(100_500.0), None);
    let error = refused_untouched(&e, &actions);
    assert!(error.contains("above 100495"), "{error}");

    let mut e = engine(BANDED, (100_000.0, 100_500.0, 99_500.0));
    e.store_mut()
        .upsert_order(resting(OrderSide::Sell, 101_000.0));
    let actions = amend(&mut e, Some(99_400.0), None);
    let error = refused_untouched(&e, &actions);
    assert!(error.contains("below 99495"), "{error}");
}

#[test]
fn a_resize_is_checked_at_the_order_own_price() {
    // The market moved away from a resting buy; replacing it, even unchanged in price,
    // would be refused after the cancel.
    let mut e = engine(BANDED, (90_000.0, 90_000.0, 90_000.0));
    e.store_mut()
        .upsert_order(resting(OrderSide::Buy, 99_000.0));
    let actions = amend(&mut e, None, Some(0.3));
    let error = refused_untouched(&e, &actions);
    assert!(error.contains("above 90900"), "{error}");
}

#[test]
fn nothing_is_guessed_without_a_published_ratio_or_a_live_price() {
    let mut e = engine(UNBANDED, (100_000.0, 100_000.0, 100_000.0));
    e.store_mut()
        .upsert_order(resting(OrderSide::Buy, 99_000.0));
    cancel(&amend(&mut e, Some(150_000.0), None));

    let mut e = engine(BANDED, (0.0, 0.0, f64::NAN));
    e.store_mut()
        .upsert_order(resting(OrderSide::Buy, 99_000.0));
    cancel(&amend(&mut e, Some(150_000.0), None));
}

#[test]
fn a_conditional_trigger_move_is_not_band_checked() {
    let mut e = engine(BANDED, (100_000.0, 100_000.0, 100_000.0));
    let mut conditional = resting(OrderSide::Buy, 99_000.0);
    conditional.kind = OrderType::Conditional;
    e.store_mut().upsert_order(conditional);
    cancel(&amend(&mut e, Some(150_000.0), None));
}
