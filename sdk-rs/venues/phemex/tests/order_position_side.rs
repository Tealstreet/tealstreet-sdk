//! TEAL-487: Phemex reports a hedged closer with `reduceOnly: false`, so only the row's own
//! `posSide` says which leg it closes. One-way rows name `Merged`.
#[path = "../../../algos/enforced-risk/tests/support/hedge_closer.rs"]
mod hedge_closer;
mod support;

use safe_cex_engine::model::{OrderSide, PositionSide};
use safe_cex_engine::{Action, Event, Response, SocketChannel};
use support::Options;

const NOW: f64 = 1_700_000_000_000.;
const PRODUCTS: &str = r#"{"code":0,"data":{"perpProductsV2":[{"symbol":"BTCUSDT","type":"PerpetualV2","settleCurrency":"USDT","baseCurrency":"BTC","quoteCurrency":"USDT","qtyStepSize":"0.001","tickSize":"0.1","maxOrderQtyRq":"1000","maxLeverage":"100"}]}}"#;
const LONG: Option<PositionSide> = Some(PositionSide::Long);
const SHORT: Option<PositionSide> = Some(PositionSide::Short);

#[test]
fn a_hedge_closer_names_its_leg_and_does_not_block_the_other_legs_stop() {
    let mut e = support::prepared_engine(Options {
        key: Some("key".into()),
        secret: Some("secret".into()),
        ..Options::default()
    });
    e.start(NOW);
    let mut private = None;
    let mut products = None;
    for action in e.drain_actions() {
        if let Action::Http(request) = action
            && request.url.contains("products")
        {
            products = Some(request.id);
        }
    }
    e.handle(
        NOW,
        Event::HttpResponse {
            request: products.unwrap(),
            response: Response {
                status: 200,
                headers: "",
                body: PRODUCTS,
            },
        },
    );
    for action in e.drain_actions() {
        if let Action::WsConnect {
            socket,
            channel: Some(SocketChannel::Private),
            ..
        } = action
        {
            private = Some(socket);
        }
    }
    let socket = private.unwrap();
    e.handle(NOW, Event::WsOpened { socket });
    let login = r#"{"id":999,"error":null,"result":{"status":"success"}}"#;
    e.handle(
        NOW,
        Event::WsMessage {
            socket,
            text: login,
        },
    );
    let cases = [
        ("longTp", "Sell", r#","posSide":"Long""#, LONG),
        ("shortTp", "Buy", r#","posSide":"Short""#, SHORT),
        ("oneway", "Sell", r#","posSide":"Merged""#, None),
        ("unknown", "Sell", r#","posSide":"Sideways""#, None),
        ("missing", "Sell", "", None),
    ];
    let mut rows = Vec::new();
    for (id, side, leg, _) in cases {
        let price = if side == "Sell" { "60500" } else { "59500" };
        for (id, shape) in [
            (
                id.to_owned(),
                format!(r#""ordType":"Limit","priceRp":"{price}""#),
            ),
            (
                format!("{id}-stop"),
                r#""ordType":"StopLimit","priceRp":"58000","stopPxRp":"58100""#.to_owned(),
            ),
        ] {
            rows.push(format!(r#"{{"orderID":"{id}","symbol":"BTCUSDT","side":"{side}",{shape},"ordStatus":"New","orderQty":"0.05","cumQty":"0","leavesQty":"0.05","timeInForce":"GoodTillCancel","reduceOnly":false,"transactTimeNs":1700000000000000001{leg}}}"#));
        }
    }
    // A long entry with a bracket: its stop leg closes the same long.
    rows.push(r#"{"orderID":"entry","symbol":"BTCUSDT","side":"Buy","posSide":"Long","ordType":"Limit","priceRp":"59000","stopLossRp":"58000","ordStatus":"New","orderQty":"0.05","cumQty":"0","leavesQty":"0.05","timeInForce":"GoodTillCancel","reduceOnly":false,"transactTimeNs":1700000000000000001}"#.into());
    let text = format!(
        r#"{{"type":"incremental","sequence":1,"orders_p":[{}]}}"#,
        rows.join(",")
    );
    e.handle(
        NOW + 100.,
        Event::WsMessage {
            socket,
            text: &text,
        },
    );
    let named = |id: &str| {
        let order = e.store().order(id).unwrap_or_else(|| panic!("{id}"));
        order.extra.as_ref().and_then(|extra| extra.position_side)
    };
    for (id, _, _, expected) in cases {
        assert_eq!(named(id), expected, "{id}");
        let stop = format!("{id}-stop");
        assert_eq!(named(&stop), expected, "{stop}");
        let extra = e.store().order(&stop).unwrap().extra.as_ref().unwrap();
        assert_eq!(extra.conditional_order_price, Some(58_000.), "{stop}");
    }
    assert_eq!(named("entry"), LONG);
    let bracket = e.store().order("entry__stop_loss").unwrap();
    assert_eq!((bracket.side, named(&bracket.id)), (OrderSide::Sell, LONG));
    hedge_closer::assert_leg_unblocks_the_other_stop(e.store(), "longTp", PositionSide::Long);
    hedge_closer::assert_leg_unblocks_the_other_stop(e.store(), "shortTp", PositionSide::Short);
}
