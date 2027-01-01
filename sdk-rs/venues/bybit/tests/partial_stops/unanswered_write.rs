//! What waits behind an opening order that is never answered (TEAL-1372).
use super::*;
use safe_cex_engine::Method;
use safe_cex_engine::test_support::{Held, assert_gets_out, getting_out};

fn coins(profile: Profile) -> [Held<'static>; 2] {
    let (first, second) = if profile.inverse() {
        ("BTCUSD", "ETHUSD")
    } else {
        ("BTCUSDT", "ETHUSDT")
    };
    let coin = |symbol, resting| Held {
        symbol,
        size: 20.,
        price: 100.,
        resting,
    };
    [coin(first, "501"), coin(second, "502")]
}

#[test]
fn every_way_out_passes_an_unanswered_opening() {
    for profile in PROFILES
        .into_iter()
        .filter(|profile| profile.variant != Variant::Hyrotrader)
    {
        let seen = getting_out(
            coins(profile),
            || {
                let mut h = ready(profile);
                h.advance(5_000.0);
                while !h.requests.is_empty() {
                    let path = h.requests[0].url.clone();
                    h.respond(&path, 200, EMPTY);
                }
                assert!(h.prepared_routes.is_empty(), "{profile:?}");
                (h.engine, h.now)
            },
            |r| {
                if r.method != Method::Get {
                    return None;
                }
                let symbol = coins(profile)
                    .into_iter()
                    .find(|coin| r.url.contains(&format!("symbol={}", coin.symbol)));
                Some(match symbol {
                    Some(coin) if r.url.contains("/v5/position/list") => format!(
                        r#"{{"retCode":0,"retMsg":"OK","result":{{"list":[{{"symbol":"{}","positionIdx":0}}]}}}}"#,
                        coin.symbol
                    ),
                    _ => EMPTY.into(),
                })
            },
        );
        let seen: Vec<_> = (seen.into_iter())
            .map(|(way, behind)| (format!("{profile:?} {way}"), behind))
            .collect();
        assert_gets_out(&seen);
    }
}
