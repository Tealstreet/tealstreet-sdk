//! TEAL-51: cancelReplace keeps nothing when its replacement is refused, so a LIMIT
//! price move that breaks the tradingRules band is refused before anything is sent.
use super::*;

const RULES: &str = r#"{"code":0,"msg":"","data":{"minSizeCoin":"0.0001","minSizeUsd":"2.0","maxNumOrder":"200","protectionThreshold":"0.05","buyMaxPrice":"1.1","buyMinPrice":"0.2","sellMaxPrice":"5","sellMinPrice":"0.9","marketRatio":"0.005"}}"#;

fn premium(mark: f64, index: f64) -> String {
    format!(
        r#"{{"code":0,"msg":"","data":{{"symbol":"BTC-USDT","markPrice":"{mark}","indexPrice":"{index}","lastFundingRate":"0.0001","nextFundingTime":1796140800000}}}}"#
    )
}
fn daily(last: f64) -> String {
    format!(
        r#"{{"code":0,"msg":"","data":{{"symbol":"BTC-USDT","lastPrice":"{last}","priceChangePercent":"1","volume":"1","quoteVolume":"1"}}}}"#
    )
}

fn move_to(h: &mut Harness, price: f64) {
    h.command(Command::AmendOrder {
        command: 1,
        id: order().id,
        price: Some(price),
        amount: None,
    });
}
fn sell() -> Order {
    Order {
        side: OrderSide::Sell,
        price: 105.0,
        ..order()
    }
}
fn assert_refused_unchanged(h: &Harness, words: &str) {
    assert!(h.requests.is_empty(), "nothing may be sent: {:?}", h.sent);
    let error = &h.failures[0];
    assert_eq!(
        error.outcome,
        Some(safe_cex_engine::Outcome::NotSent),
        "{error:?}"
    );
    assert!(error.message.contains(words), "{error:?}");
    assert_eq!(
        h.engine.store().order(&order().id).unwrap().status,
        OrderStatus::Open
    );
}
fn assert_replace(h: &Harness) {
    assert!(
        h.requests[0].url.contains("/trade/cancelReplace"),
        "{}",
        h.requests[0].url
    );
}

#[test]
fn a_buy_above_the_band_for_every_reference_is_refused_before_any_write() {
    let mut h = Harness::new(Some((order(), "LIMIT")));
    move_to(&mut h, 110.1);
    assert_refused_unchanged(&h, "outside BingX's allowed buy price range of 20 to 110");
}

#[test]
fn a_buy_on_the_band_edge_is_sent() {
    let mut h = Harness::new(Some((order(), "LIMIT")));
    move_to(&mut h, 110.0);
    assert_replace(&h);
}

#[test]
fn a_move_inside_the_band_for_any_one_reference_is_sent() {
    for (last, mark, index) in [
        (Some(105.0), None, None),
        (None, Some(105.0), None),
        (None, None, Some(105.0)),
    ] {
        let mut h = Harness::new(Some((order(), "LIMIT")));
        h.quote_all(last, mark, index);
        move_to(&mut h, 115.0);
        assert_replace(&h);
    }
}

#[test]
fn a_sell_below_the_band_is_refused_and_its_edge_is_sent() {
    let mut h = Harness::new(Some((sell(), "LIMIT")));
    move_to(&mut h, 89.9);
    assert_refused_unchanged(&h, "sell price range of 90 to 500");
    let mut h = Harness::new(Some((sell(), "LIMIT")));
    move_to(&mut h, 90.0);
    assert_replace(&h);
}

#[test]
fn a_closing_limit_outside_the_band_cancels_nothing() {
    let mut o = order();
    o.reduce_only = true;
    let mut h = Harness::new(Some((o, "LIMIT")));
    let mut p = position();
    p.side = PositionSide::Short;
    h.engine.store_mut().set_positions(vec![p]);
    move_to(&mut h, 110.1);
    assert_refused_unchanged(&h, "outside BingX's allowed buy price range");
}

#[test]
fn an_uncached_band_is_read_before_anything_is_cancelled() {
    let mut h = Harness::with_band(Some((order(), "LIMIT")), "NEW", None, None);
    move_to(&mut h, 110.1);
    let url = &h.requests[0].url;
    assert!(url.contains("/openApi/swap/v1/tradingRules?"), "{url}");
    assert!(url.contains("symbol=BTC-USDT"), "{url}");
    assert!(url.contains("timestamp="), "{url}");
    h.reply(RULES);
    assert_refused_unchanged(&h, "outside BingX's allowed buy price range");

    let mut h = Harness::with_band(Some((order(), "LIMIT")), "NEW", None, None);
    move_to(&mut h, 105.0);
    h.reply(RULES);
    assert_replace(&h);
    // The band stays cached for the next move.
    h.reply(r#"{"code":0,"data":{"cancelResult":"true","replaceResult":"true","newOrderResponse":{"orderId":9223372036854775807}}}"#);
    assert!(h.done[0].is_ok(), "{:?}", h.done);
}

#[test]
fn stale_references_are_read_before_the_band_is_judged() {
    let mut h = Harness::new(Some((order(), "LIMIT")));
    h.now += 6_000.0;
    move_to(&mut h, 105.0);
    assert!(
        h.requests[0]
            .url
            .contains("/quote/premiumIndex?symbol=BTC-USDT"),
        "{}",
        h.requests[0].url
    );
    h.reply(&premium(100.0, 100.0));
    assert!(
        h.requests[0].url.contains("/quote/ticker?symbol=BTC-USDT"),
        "{}",
        h.requests[0].url
    );
    h.reply(&daily(100.0));
    assert_replace(&h);

    let mut h = Harness::new(Some((order(), "LIMIT")));
    h.now += 6_000.0;
    move_to(&mut h, 115.0);
    h.reply(&premium(100.0, 100.0));
    h.reply(&daily(100.0));
    assert_refused_unchanged(&h, "outside BingX's allowed buy price range");
}

#[test]
fn an_unusable_band_or_reference_refuses_without_writing() {
    for body in [
        r#"{"code":100500,"msg":"busy","data":{}}"#.to_string(),
        RULES.replace(r#""buyMaxPrice":"1.1""#, r#""buyMaxPrice":"0""#),
        RULES.replace(r#""buyMaxPrice":"1.1""#, r#""buyMaxPrice":"0.1""#),
        RULES.replace(r#""buyMaxPrice":"1.1","#, ""),
    ] {
        let mut h = Harness::with_band(Some((order(), "LIMIT")), "NEW", None, None);
        move_to(&mut h, 105.0);
        h.reply(&body);
        assert_refused_unchanged(&h, "price band unavailable");
    }
    let mut h = Harness::new(Some((order(), "LIMIT")));
    h.now += 6_000.0;
    move_to(&mut h, 105.0);
    h.reply(&premium(100.0, 100.0).replace("BTC-USDT", "ETH-USDT"));
    assert_refused_unchanged(&h, "price band unavailable");
    let mut h = Harness::new(Some((order(), "LIMIT")));
    h.now += 6_000.0;
    move_to(&mut h, 105.0);
    h.failed();
    assert_refused_unchanged(&h, "price band unavailable");
}

#[test]
fn a_closing_limit_reads_stale_references_then_rejudges_its_position() {
    for closed in [false, true] {
        let mut o = order();
        o.reduce_only = true;
        let mut h = Harness::new(Some((o, "LIMIT")));
        let mut p = position();
        p.side = PositionSide::Short;
        h.engine.store_mut().set_positions(vec![p]);
        h.now += 6_000.0;
        move_to(&mut h, 105.0);
        h.reply(&premium(100.0, 100.0));
        if closed {
            h.engine.store_mut().set_positions(vec![]);
        }
        h.reply(&daily(100.0));
        if closed {
            assert_refused_unchanged(&h, "no longer on that side");
        } else {
            assert_stop_cancel_request(&h);
        }
    }
}

/// Review B on #3947: the band admitted the move, then the references fell (or aged)
/// before the destructive write was claimed; its final Claim must refuse it.
#[test]
fn the_first_destructive_write_rejudges_the_band_at_release() {
    for closing in [false, true] {
        for aged in [false, true] {
            let mut o = order();
            o.reduce_only = closing;
            let mut h = Harness::new(Some((o, "LIMIT")));
            let mut p = position();
            p.side = PositionSide::Short;
            h.engine.store_mut().set_positions(vec![p]);
            h.engine.handle(
                h.now,
                Event::Command(Command::AmendOrder {
                    command: 1,
                    id: order().id,
                    price: Some(105.0),
                    amount: None,
                }),
            );
            if aged {
                h.now += 5_001.0;
            } else {
                h.quote_all(Some(90.0), Some(90.0), Some(90.0));
            }
            h.collect();
            assert_refused_unchanged(&h, if aged { "reference stale" } else { "outside" });
        }
    }
}
