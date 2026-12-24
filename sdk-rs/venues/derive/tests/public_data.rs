use safe_cex_engine::model::{Candle, Interval, Ticker};
use safe_cex_venue_derive::public_data::{CandleRow, Instrument, SlimTicker, period};

const INSTRUMENT: &str = r#"{"instrument_type":"perp","instrument_name":"ETH-PERP","is_active":true,"tick_size":"0.01","minimum_amount":"0.1","maximum_amount":"10000","amount_step":"0.001","maker_fee_rate":"0.0001","taker_fee_rate":"0.0003","base_fee":"0.01","base_currency":"ETH","quote_currency":"USDC","perp_details":{"srm_perp_margin_requirements":{"im_perp_req":"0.066","max_leverage":"15.15"}},"base_asset_address":"0xAf65752C4643E25C02F693f9D4FE19cF23a095E3","base_asset_sub_id":"0"}"#;

#[test]
fn market_and_identity_from_live_instrument() {
    let row: Instrument<'_> = serde_json::from_str(INSTRUMENT).unwrap();
    let (market, identity) = row.project().unwrap();
    assert_eq!(
        (&*market.id, &*market.symbol, &*market.base, &*market.quote),
        ("ETH-PERP", "ETHUSDC", "ETH", "USDC")
    );
    assert_eq!(
        (market.precision.amount, market.precision.price),
        (0.001, 0.01)
    );
    assert_eq!(
        (
            market.limits.amount.min,
            market.limits.amount.max,
            market.limits.leverage.max
        ),
        (0.1, 10000., 15.15)
    );
    assert_eq!(
        (
            market.is_perpetual,
            market.is_spot,
            market.is_inverse,
            market.is_expiring
        ),
        (Some(true), Some(false), Some(false), Some(false))
    );
    assert_eq!(
        (identity.base_asset_sub_id.as_str(), identity.base_fee),
        ("0", Some(0.01))
    );
    let suffixed = INSTRUMENT.replace("ETH-PERP\"", "ETH-PERP-42\"");
    assert!(
        serde_json::from_str::<Instrument<'_>>(&suffixed)
            .unwrap()
            .project()
            .is_none()
    );
    let invalid = INSTRUMENT.replace("\"0.001\"", "\"0\"");
    assert!(
        serde_json::from_str::<Instrument<'_>>(&invalid)
            .unwrap()
            .project()
            .is_none()
    );
    let fallback = INSTRUMENT.replace(",\"max_leverage\":\"15.15\"", "");
    let (m, _) = serde_json::from_str::<Instrument<'_>>(&fallback)
        .unwrap()
        .project()
        .unwrap();
    assert_eq!(m.limits.leverage.max, 1. / 0.066);
}

#[test]
fn sparse_ticker_updates_keep_previous_values() {
    let row: SlimTicker = serde_json::from_str(r#"{"t":1796221963877,"a":"1669.58","b":"1669.57","f":"0.000012500","I":"1669.61","M":"1669","stats":{"c":"3409.306","v":"5712189.964","oi":"16133.661","p":"-0.018"}}"#).unwrap();
    let mut ticker = Ticker::default();
    row.apply(&mut ticker);
    assert_eq!(
        (
            ticker.bid,
            ticker.ask,
            ticker.last,
            ticker.mark,
            ticker.index
        ),
        (1669.57, 1669.58, 1669., 1669., 1669.61)
    );
    assert_eq!(
        (ticker.open_interest, ticker.volume, ticker.quote_volume),
        (16133.661, 3409.306, 5712189.964)
    );
    assert!((ticker.percentage + 1.8).abs() < 1e-12);
    assert_eq!(ticker.funding_time, 1796223600000.);
    let update: SlimTicker = serde_json::from_str(r#"{"b":"1670","M":null,"f":null}"#).unwrap();
    update.apply(&mut ticker);
    assert_eq!(
        (ticker.bid, ticker.mark, ticker.funding_rate),
        (1670., 1669., 0.)
    );
}

#[test]
fn candle_seconds_and_supported_periods() {
    let row: CandleRow = serde_json::from_str(r#"{"open_price":"1682.05","high_price":"1682.05","low_price":"1682.05","close_price":"1682.05","volume_contracts":"0.384","timestamp":1796214780}"#).unwrap();
    let candle: Candle = row.into();
    assert_eq!(
        (candle.timestamp, candle.open, candle.volume),
        (1796214780., 1682.05, 0.384)
    );
    assert_eq!(
        Interval::ALL
            .iter()
            .filter(|i| period(**i).is_some())
            .count(),
        9
    );
    assert_eq!(period(Interval::H8), Some("28800"));
    assert_eq!(period(Interval::M3), None);
}
