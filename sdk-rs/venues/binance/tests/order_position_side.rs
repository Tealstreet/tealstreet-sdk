//! TEAL-487: Binance hedge mode never marks a closer reduce-only, so the row's own `positionSide`
//! (`ps` on the stream) is the only word on which leg it closes. Every mapped row carries LONG or
//! SHORT; BOTH, a missing or an unknown value stays unset.
mod support;

use safe_cex_engine::Event;
use safe_cex_engine::model::{Order, OrderSide, PositionSide};
use safe_cex_venue_binance::Variant;
use support::{Harness, Options};

const LONG: Option<PositionSide> = Some(PositionSide::Long);
const SHORT: Option<PositionSide> = Some(PositionSide::Short);
/// The order's side, the native position side and the leg its row must name.
const CASES: [(&str, &str, Option<PositionSide>); 5] = [
    ("SELL", r#""LONG""#, LONG),
    ("BUY", r#""SHORT""#, SHORT),
    ("SELL", r#""BOTH""#, None),
    ("SELL", "null", None),
    ("SELL", r#""SIDEWAYS""#, None),
];

#[derive(Clone, Copy, PartialEq)]
enum Market {
    UsdM,
    CoinM,
    Pm,
}

impl Market {
    fn api(self) -> &'static str {
        match self {
            Self::UsdM => "/fapi/v1",
            Self::CoinM => "/dapi/v1",
            Self::Pm => "/papi/v1/um",
        }
    }
    fn socket(self) -> &'static str {
        match self {
            Self::UsdM => "/private/ws",
            Self::CoinM => "/ws/private-key",
            Self::Pm => "/pm/ws",
        }
    }
    fn symbol(self) -> &'static str {
        if self == Self::CoinM {
            "BTCUSD_PERP"
        } else {
            "BTCUSDT"
        }
    }
}

fn rows(row: impl Fn(usize, &str, &str) -> String) -> String {
    let rows: Vec<String> = CASES
        .iter()
        .enumerate()
        .map(|(i, (side, leg, _))| row(i, side, leg))
        .collect();
    format!("[{}]", rows.join(","))
}

/// The account's order census answered with one limit and one stop per case.
fn listed(market: Market) -> Harness {
    let mut h = Harness::started(Options {
        variant: if market == Market::CoinM {
            Variant::CoinM
        } else {
            Variant::default()
        },
        portfolio_margin: market == Market::Pm,
        key: Some("api-key".into()),
        secret: Some("secret".into()),
        ..Options::default()
    });
    let (api, symbol) = (market.api(), market.symbol());
    if market == Market::CoinM {
        h.respond("/dapi/v1/exchangeInfo", 200, r#"{"symbols":[{"symbol":"BTCUSD_PERP","status":"TRADING","baseAsset":"BTC","quoteAsset":"USD","marginAsset":"BTC","contractType":"PERPETUAL","contractSize":100,"filters":[{"filterType":"PRICE_FILTER","tickSize":"0.1"},{"filterType":"LOT_SIZE","stepSize":"1","minQty":"1","maxQty":"100"},{"filterType":"MARKET_LOT_SIZE","stepSize":"1","minQty":"1","maxQty":"100"}]}]}"#);
        h.respond("/dapi/v2/leverageBracket", 200, "[]");
        h.respond("/dapi/v1/ticker/24hr", 200, "[]");
        h.respond("/dapi/v1/ticker/bookTicker", 200, "[]");
        h.respond("/dapi/v1/premiumIndex", 200, "[]");
    } else {
        h.load_public();
    }
    let listen = if market == Market::Pm {
        "/papi/v1/listenKey".to_owned()
    } else {
        format!("{api}/listenKey")
    };
    h.respond(&listen, 200, r#"{"listenKey":"private-key"}"#);
    h.respond(
        &format!("{api}/positionSide/dual"),
        200,
        r#"{"dualSidePosition":true}"#,
    );
    let limits = rows(|i, side, leg| {
        format!(
            r#"{{"symbol":"{symbol}","orderId":{},"clientOrderId":"limit{i}","price":"100","origQty":"3","executedQty":"1","type":"LIMIT","side":"{side}","positionSide":{leg},"status":"PARTIALLY_FILLED","reduceOnly":false,"timeInForce":"GTC"}}"#,
            10 + i
        )
    });
    h.respond(&format!("{api}/openOrders"), 200, &limits);
    let algo = if market == Market::Pm {
        "/papi/v1/um/algo/openAlgoOrders".to_owned()
    } else {
        format!("{api}/openAlgoOrders")
    };
    let stops = rows(|i, side, leg| {
        format!(
            r#"{{"algoId":{},"clientAlgoId":"stop{i}","algoType":"CONDITIONAL","orderType":"STOP_MARKET","symbol":"{symbol}","side":"{side}","positionSide":{leg},"quantity":"3","algoStatus":"NEW","triggerPrice":"90","price":"0","reduceOnly":false,"closePosition":false}}"#,
            20 + i
        )
    });
    h.respond(&algo, 200, &stops);
    assert!(h.engine.store().loaded().orders);
    let socket = h.socket(market.socket()).unwrap();
    h.event(Event::WsOpened { socket });
    h
}

fn leg(order: &Order) -> Option<PositionSide> {
    order.extra.as_ref().and_then(|extra| extra.position_side)
}

/// The case `i` row `id`: a plain closer of its leg, and its coin-margined leaves kept beside it.
fn check(h: &Harness, market: Market, id: &str, i: usize, leaves: f64) {
    let order = h.engine.store().order(id).unwrap_or_else(|| panic!("{id}"));
    let (side, _, expected) = CASES[i];
    assert_eq!(leg(order), expected, "{id}");
    assert_eq!(order.side == OrderSide::Buy, side == "BUY", "{id}");
    assert!(!order.reduce_only, "{id}");
    let native = order
        .extra
        .as_ref()
        .and_then(|extra| extra.remaining_native);
    assert_eq!(native, (market == Market::CoinM).then_some(leaves), "{id}");
}

fn id(market: Market, native: usize, client: String) -> String {
    if market == Market::Pm {
        client
    } else {
        native.to_string()
    }
}

#[test]
fn listed_orders_and_stops_carry_their_hedge_leg() {
    for market in [Market::UsdM, Market::CoinM, Market::Pm] {
        let h = listed(market);
        for i in 0..CASES.len() {
            check(&h, market, &id(market, 10 + i, format!("limit{i}")), i, 2.0);
            let stop = id(market, 20 + i, format!("stop{i}"));
            check(&h, market, &stop, i, 3.0);
            let extra = h.engine.store().order(&stop).unwrap().extra.as_ref();
            assert_eq!(
                extra.is_some_and(|extra| extra.native_algo),
                market == Market::CoinM
            );
        }
    }
}

#[test]
fn streamed_orders_and_stops_carry_their_hedge_leg_through_a_fill() {
    for market in [Market::UsdM, Market::CoinM, Market::Pm] {
        let mut h = listed(market);
        let symbol = market.symbol();
        for (i, (side, ps, expected)) in CASES.into_iter().enumerate() {
            let native = 30 + i;
            let limit = |status: &str, execution: &str, filled: &str, ps: &str| {
                format!(
                    r#"{{"e":"ORDER_TRADE_UPDATE","fs":"UM","o":{{"s":"{symbol}","c":"live{i}","i":{native},"S":"{side}","o":"LIMIT","ot":"LIMIT","f":"GTC","q":"3","p":"100","x":"{execution}","X":"{status}","l":"{filled}","z":"{filled}","L":"100","t":{i},"R":false,"ps":{ps}}}}}"#
                )
            };
            h.message(market.socket(), &limit("NEW", "NEW", "0", ps));
            let row = id(market, native, format!("live{i}"));
            check(&h, market, &row, i, 3.0);
            h.message(
                market.socket(),
                &limit("PARTIALLY_FILLED", "TRADE", "1", ps),
            );
            check(&h, market, &row, i, 2.0);

            let native = 40 + i;
            let stop = if market == Market::Pm {
                format!(
                    r#"{{"e":"CONDITIONAL_ORDER_TRADE_UPDATE","fs":"UM","so":{{"s":"{symbol}","c":"trigger{i}","si":{native},"S":"{side}","st":"STOP_MARKET","q":"3","p":"0","sp":"90","os":"NEW","R":false,"wt":"MARK_PRICE","ps":{ps},"cp":false}}}}"#
                )
            } else {
                format!(
                    r#"{{"e":"ALGO_UPDATE","o":{{"aid":{native},"caid":"trigger{i}","at":"CONDITIONAL","o":"STOP_MARKET","s":"{symbol}","S":"{side}","ps":{ps},"q":"3","X":"NEW","tp":"90","p":"0","wt":"MARK_PRICE","R":false,"cp":false}}}}"#
                )
            };
            h.message(market.socket(), &stop);
            let row = id(market, native, format!("trigger{i}"));
            check(&h, market, &row, i, 3.0);
            assert_eq!(leg(h.engine.store().order(&row).unwrap()), expected);
        }
    }
}
