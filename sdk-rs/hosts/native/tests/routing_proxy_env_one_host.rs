//! The live exchange boxes point both proxy overrides at the fleet's load balancer,
//! which admits by network and forwards every header: no route to it, private or
//! public, may carry our proxy JWT.
//! Its own binary: the overrides are read once, before the table first loads.
use safe_cex_native::resolve::{
    AccountTransport, Provider, account_transport, resolve_routing_plan,
};

const FLEET: &str = "https://proxies.tyo.tealstreet.io";

#[test]
fn no_route_to_the_fleet_carries_our_token() {
    // SAFETY: the only test in this binary, before any thread reads the process variables.
    unsafe {
        std::env::set_var("PROXY_PRIVATE_URL", FLEET);
        std::env::set_var("PROXY_PUBLIC_URL", FLEET);
    }
    let account = AccountTransport {
        tealstreet_proxy: Some(true),
        ..Default::default()
    };
    let inputs = account_transport("binancespot", &account).unwrap();
    let plan = resolve_routing_plan(
        "binancespot",
        &inputs,
        "https://api.binance.com",
        Provider::Tealstreet,
    )
    .unwrap();
    assert_eq!(plan.http.prefix, FLEET);
    assert!(!plan.http.authorize);
    // Binance's public CORS reads go to the same host, so they carry no token either.
    let public = plan.public_http.unwrap();
    assert_eq!(public.prefix, FLEET);
    assert!(!public.authorize);

    // OKX read our Bearer as an OAuth token on third-party-app keys (53000).
    let inputs = account_transport("okx", &account).unwrap();
    let plan =
        resolve_routing_plan("okx", &inputs, "https://www.okx.com", Provider::Tealstreet).unwrap();
    assert_eq!(plan.http.prefix, FLEET);
    assert!(!plan.http.authorize);

    let inputs = account_transport(
        "mexc",
        &AccountTransport {
            tealstreet_tunnel: Some(true),
            ..account
        },
    )
    .unwrap();
    let base = safe_cex_native::resolve::rest_base_url("mexc", false).unwrap();
    let plan = resolve_routing_plan("mexc", &inputs, base, Provider::Tealstreet).unwrap();
    assert_eq!(plan.http.prefix, FLEET);
    assert!(!plan.http.authorize);
    assert_eq!(plan.http.authorization_header, "Tealstreet-Authorization");
    assert!(plan.http.header_aliases.is_empty());

    every_venue_route_is_unauthorized();
}

/// Every venue, account kind and route choice, so a new venue cannot add an exception.
fn every_venue_route_is_unauthorized() {
    let table: serde_json::Value =
        serde_json::from_str(include_str!("../src/routing/table.json")).unwrap();
    let mut on_fleet = std::collections::BTreeSet::new();
    for venue in table["exchanges"].as_object().unwrap().keys() {
        for bits in 0..16 {
            let flag = |bit: u8| bits & (1 << bit) != 0;
            let account = AccountTransport {
                tealstreet_proxy: Some(flag(0)),
                tealstreet_tunnel: Some(flag(1)),
                testnet: Some(flag(2)),
                ..Default::default()
            };
            let (Ok(mut inputs), Ok(base)) = (
                account_transport(venue, &account),
                safe_cex_native::resolve::rest_base_url(venue, flag(2)),
            ) else {
                continue;
            };
            inputs.has_key = !flag(3);
            inputs.public_data_only = Some(flag(3));
            let Ok(plan) = resolve_routing_plan(venue, &inputs, base, Provider::Tealstreet) else {
                continue;
            };
            for route in [
                Some(&plan.http),
                plan.public_http.as_ref(),
                plan.read_http.as_ref(),
                plan.read_public_http.as_ref(),
                plan.public_read_http.as_ref(),
                plan.public_cors_http.as_ref(),
            ]
            .into_iter()
            .flatten()
            {
                assert!(!route.authorize, "{venue} {account:?} public={}", flag(3));
                if route.prefix == FLEET {
                    on_fleet.insert(venue.clone());
                }
            }
        }
    }
    assert!(on_fleet.len() > 10, "{on_fleet:?}");
    println!("{} venues reach the fleet: {on_fleet:?}", on_fleet.len());
}
