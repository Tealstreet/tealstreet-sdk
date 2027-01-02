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

/// An account whose first reads are all done.
fn quiet(
    profile: Profile,
) -> (
    safe_cex_engine::Engine<safe_cex_venue_bybit::BybitLinear>,
    f64,
) {
    let mut h = ready(profile);
    h.advance(5_000.0);
    while !h.requests.is_empty() {
        let path = h.requests[0].url.clone();
        h.respond(&path, 200, EMPTY);
    }
    assert!(h.prepared_routes.is_empty(), "{profile:?}");
    (h.engine, h.now)
}

fn read(profile: Profile, r: &HttpRequest) -> Option<String> {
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
}

fn profiles() -> impl Iterator<Item = Profile> {
    (PROFILES.into_iter()).filter(|profile| profile.variant != Variant::Hyrotrader)
}

#[test]
fn every_way_out_passes_an_unanswered_opening() {
    for profile in profiles() {
        let seen = getting_out(coins(profile), || quiet(profile), |r| read(profile, r));
        let seen: Vec<_> = (seen.into_iter())
            .map(|(way, behind)| (format!("{profile:?} {way}"), behind))
            .collect();
        for (way, behind) in seen.iter().filter(|(way, _)| way.contains("cancel all")) {
            let sent: Vec<_> = behind.later.iter().map(|(_, line)| line).collect();
            let all = |line: &&String| line.contains("/v5/order/cancel-all");
            assert!(sent.iter().all(all), "{way}: {sent:?}");
        }
        assert_gets_out(&seen);
    }
}

/// The cancel-all goes out as it came. The opening may reach Bybit after it, so once that has had
/// no answer it goes out once more, and the whole stays unconfirmed.
#[test]
fn a_cancel_all_goes_out_again_for_an_opening_without_an_answer() {
    for profile in profiles() {
        let mut sent = Vec::new();
        let seen = getting_out(
            coins(profile),
            || quiet(profile),
            |r| {
                if !r.url.contains("/v5/order/cancel-all") {
                    return read(profile, r);
                }
                sent.push(body(r).to_owned());
                Some(r#"{"retCode":0,"retMsg":"OK","result":{"list":[],"success":"1"}}"#.into())
            },
        );
        for (coin, times) in coins(profile).into_iter().zip([2, 1]) {
            let named = format!(r#""symbol":"{}""#, coin.symbol);
            let count = sent.iter().filter(|body| body.contains(&named)).count();
            assert_eq!(count, times, "{profile:?}: {sent:?}");
            let way = format!("cancel all {}", coin.symbol);
            let (_, behind) = seen.iter().find(|(own, _)| *own == way).unwrap();
            assert!(
                behind.later.is_empty(),
                "{profile:?} {way}: {:?}",
                behind.later
            );
            let end = behind.ended.iter().find(|(command, ..)| *command == 2);
            let (_, _, result) = end.expect("the cancel-all ends");
            match times {
                1 => assert!(result.is_ok(), "{profile:?} {way}"),
                _ => assert_eq!(
                    result.as_ref().unwrap_err().outcome,
                    Some(safe_cex_engine::Outcome::Unknown),
                    "{profile:?} {way}"
                ),
            }
        }
    }
}
