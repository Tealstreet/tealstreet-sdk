//! What waits behind an opening order that is never answered (TEAL-1372).
#[allow(dead_code)]
mod support;
use safe_cex_engine::test_support::{Held, assert_gets_out, getting_out};
use safe_cex_engine::{Command, Method, RequestId};
use serde_json::{Value, json};
use support::Harness;

const COINS: [Held<'static>; 2] = [
    Held {
        symbol: "BTCUSDT",
        size: 1.,
        price: 100.,
        resting: "501",
    },
    Held {
        symbol: "ETHUSDT",
        size: 1.,
        price: 100.,
        resting: "502",
    },
];
#[test]
fn every_way_out_passes_an_unanswered_opening() {
    let seen = getting_out(
        COINS,
        || {
            let h = support::Harness::classic();
            (h.engine, h.now)
        },
        |r| {
            if r.method != Method::Get {
                return None;
            }
            let coin = COINS
                .iter()
                .find(|coin| r.url.contains(&format!("symbol={}", coin.symbol)));
            Some(match coin {
                Some(coin) if r.url.contains("/mix/account/account") => format!(
                    r#"{{"code":"00000","data":{{"symbol":"{}","marginMode":"crossed","posMode":"one_way_mode"}}}}"#,
                    coin.symbol
                ),
                _ => r#"{"code":"00000","data":{"entrustedList":[]}}"#.into(),
            })
        },
    );
    assert_gets_out(&seen);
}

fn place(h: &mut Harness, command: u32, order: Value) -> RequestId {
    h.command(Command::PlaceOrders {
        command,
        orders: vec![serde_json::from_value(order).unwrap()],
    });
    h.take("/batch-place-order").id
}

fn accept(h: &mut Harness, request: RequestId, id: &str) {
    let reply = json!({"code":"00000","data":{"successList":[{"orderId":id}],"failureList":[]}});
    h.reply(request, 200, &reply.to_string());
}

fn position(h: &mut Harness, total: &str, at: &str) {
    let row = json!({
        "symbol":"BTCUSDT","holdSide":"long","total":total,"openPriceAvg":"90",
        "posMode":"one_way_mode","marginMode":"crossed","uTime":at
    });
    let rows = json!({"arg":{"channel":"positions"},"action":"update","data":[row]});
    h.private_message(&rows.to_string());
}

#[test]
fn a_late_answer_goes_to_the_opening_that_a_close_has_passed() {
    let mut h = Harness::classic();
    let opening = place(
        &mut h,
        1,
        json!({"symbol":"BTCUSDT","type":"limit","side":"buy","amount":0.002,"price":90}),
    );
    let close = place(
        &mut h,
        2,
        json!({"symbol":"BTCUSDT","type":"market","side":"sell","amount":1,"reduceOnly":true}),
    );
    accept(&mut h, close, "close");
    assert_eq!(h.done, [(2, Ok(r#"["close"]"#.into()))]);
    position(&mut h, "0", "200");

    accept(&mut h, opening, "late");
    assert_eq!(h.done[1..], [(1, Ok(r#"["late"]"#.into()))]);
    position(&mut h, "0.002", "300");
    let held: Vec<_> = (h.engine.store().positions().iter())
        .filter(|position| position.contracts > 0.)
        .map(|position| (position.symbol.as_str(), position.contracts))
        .collect();
    assert_eq!(held, [("BTCUSDT", 0.002)]);
}

#[test]
fn a_second_close_of_the_same_size_waits_for_the_first() {
    let mut h = Harness::classic();
    let close =
        json!({"symbol":"BTCUSDT","type":"market","side":"sell","amount":1,"reduceOnly":true});
    let first = place(&mut h, 1, close.clone());
    h.command(Command::PlaceOrders {
        command: 2,
        orders: vec![serde_json::from_value(close).unwrap()],
    });
    assert!(!h.requests.iter().any(|r| r.method == Method::Post));
    accept(&mut h, first, "close");
    let second = h.take("/batch-place-order");
    assert!(second.body.unwrap().contains(r#""side":"sell""#));
}
