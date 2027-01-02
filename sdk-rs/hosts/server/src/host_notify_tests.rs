use super::*;
use serde_json::json;
use std::collections::BTreeSet;
use tealstreet_events::v1::{FillT0, FillVerb, OrderSide, T1};

fn scope() -> Scope {
    Scope::new("auth0|u1", "bybit", "synthetic-main", "venue-account")
}

fn draft(natural_key: &str) -> Draft {
    Draft::new(
        AccountBody::Fill {
            t0: FillT0 {
                symbol: "BTCUSDT".into(),
                side: OrderSide::Buy,
                verb: FillVerb::Filled,
                algo: None,
                fill_key: "f".repeat(64),
                placed_here: true,
            },
            t1: T1::Absent,
        },
        natural_key.into(),
        Source::Venue,
    )
}

fn notification(natural_key: &str) -> AccountEventV1 {
    draft(natural_key).build(&scope(), false, 1_795_100_000_000)
}

#[test]
fn unset_url_is_off_and_a_set_url_requires_token_and_box() {
    assert!(
        Config::parse(None, Some("t"), Some("exchange-01"), None)
            .unwrap()
            .is_none()
    );
    let config = Config::parse(
        Some("https://news.tealstreet.io/internal/host-notifications"),
        Some("secret-token"),
        None,
        Some("01"),
    )
    .unwrap()
    .unwrap();
    assert_eq!(
        config.box_id, "01",
        "router box id is the fallback identity"
    );
    let shown = format!("{config:?}");
    assert!(!shown.contains("secret-token") && shown.contains("<redacted>"));
    let labelled = Config::parse(
        Some("https://g/x"),
        Some("t"),
        Some("exchange-01"),
        Some("01"),
    )
    .unwrap()
    .unwrap();
    assert_eq!(labelled.box_id, "exchange-01");
    for (url, token, label) in [
        ("http://gateway.example/x", Some("t"), Some("exchange-01")),
        ("https://user:pw@g/x", Some("t"), Some("exchange-01")),
        ("not a url", Some("t"), Some("exchange-01")),
        ("https://g/x", None, Some("exchange-01")),
        ("https://g/x", Some("has space"), Some("exchange-01")),
        ("https://g/x", Some("t"), None),
        ("https://g/x", Some("t"), Some("bad box")),
    ] {
        assert!(
            Config::parse(Some(url), token, label, None).is_err(),
            "{url} {token:?} {label:?}"
        );
    }
    assert!(Config::parse(Some("http://127.0.0.1:9/x"), Some("t"), Some("b"), None).is_ok());
}

#[test]
fn ids_follow_the_contract_hash_and_are_deterministic() {
    assert_eq!(
        notification_id(
            "auth0|u1",
            &"ab".repeat(32),
            AccountKind::Fill,
            "order-1\0filled"
        ),
        "cb6db82fb69385b8ae8c728d7925b827f64bd1edc6e1fc4deb78a89de070f0db"
    );
    assert_eq!(notification("k").meta.id, notification("k").meta.id);
    assert_ne!(notification("k").meta.id, notification("k2").meta.id);
    let other_user = draft("k").build(
        &Scope::new("auth0|u2", "bybit", "synthetic-main", "venue-account"),
        false,
        1,
    );
    assert_ne!(other_user.meta.id, notification("k").meta.id);
    assert_ne!(other_user.meta.account, notification("k").meta.account);
    // Retries resend the identical event, so the presence/clock never change the id.
    assert_eq!(
        draft("k").build(&scope(), true, 2).meta.id,
        notification("k").meta.id
    );
}

#[test]
fn a_draft_builds_a_v1_transition_and_labels_never_leave_the_box() {
    let [built, last] = WARNING_LEADS.map(|lead| {
        shutdown_warning(false, 1_795_103_600_000, lead).build(&scope(), true, 1_795_100_000_000)
    });
    assert_ne!(built.meta.id, last.meta.id, "the second is no repeat");
    assert_eq!(built.body, last.body, "a reader of one reads both");
    tealstreet_events::v1::BoxFrame::Events {
        events: vec![built.clone()],
    }
    .validate()
    .unwrap();
    let value = serde_json::to_value(&built).unwrap();
    let keys: BTreeSet<_> = value.as_object().unwrap().keys().cloned().collect();
    let allowed: BTreeSet<String> = [
        "owner",
        "v",
        "id",
        "class",
        "account",
        "observedAt",
        "source",
        "clientPresent",
        "collapseKey",
        "kind",
        "t0",
    ]
    .map(String::from)
    .into();
    assert_eq!(keys, allowed);
    assert_eq!(value["kind"], "delegated.shutdownWarning");
    assert_eq!(
        value["t0"],
        json!({"cause":"noClient48h","deadline":1_795_103_600_000u64})
    );
    assert_eq!(value["source"], "system");
    assert_eq!(value["clientPresent"], true);
    assert_eq!(value["observedAt"], 1_795_100_000_000u64);
    let text = value.to_string();
    assert!(
        !text.contains("synthetic-main"),
        "account label must never serialize"
    );
    let digest = value["account"]["digest"].as_str().unwrap();
    assert_eq!(digest.len(), 64);
    assert_eq!(
        value["collapseKey"],
        format!("delegated-shutdownWarning:{}", &digest[..16])
    );

    let mut opaque = retention_shutdown(true, 9);
    opaque.collapse = Some("opaque".into());
    opaque.job = Some("not a job id".into());
    let bare = serde_json::to_value(opaque.build(&scope(), false, 1)).unwrap();
    assert_eq!(bare["t0"], json!({"cause":"proxyTokenExpired"}));
    assert_eq!(bare["collapseKey"], "delegated-shutdown:opaque");
    assert!(
        bare.get("correlation").is_none(),
        "free text never correlates"
    );
    let mut job = draft("j");
    job.job = Some("chase-1".into());
    let correlated = serde_json::to_value(job.build(&scope(), false, 1)).unwrap();
    assert_eq!(correlated["correlation"], json!({"jobId":"chase-1"}));
}

#[test]
fn symbols_and_venues_that_are_not_plain_names_are_omitted() {
    for bad in [
        "",
        "BTC USDT",
        "BTCUSDT\n",
        "{\"key\":1}",
        &"A".repeat(41),
        "ключ",
    ] {
        assert_eq!(plain_symbol(bad), None, "{bad:?}");
    }
    for good in ["BTCUSDT", "BTC-USDT-SWAP", "BTC/USDT:USDT", "1000PEPE_USDT"] {
        assert_eq!(plain_symbol(good).as_deref(), Some(good));
    }
    assert_eq!(Scope::new("u", "by bit", "a", "v").venue, "unknown");
    assert_eq!(
        Scope::new("u", "lighter-robinhood", "a", "v").venue,
        "lighter-robinhood"
    );
}

#[test]
fn the_restart_shutdown_is_keyed_by_this_boot() {
    let restart = restart_shutdown().build(&scope(), false, 1);
    assert_eq!(
        restart.meta.id,
        notification_id(
            &scope().user,
            &scope().account_digest,
            AccountKind::Shutdown,
            &format!("serverRestart:{}", crate::state::boot_id())
        )
    );
    assert!(
        restart.stored().is_none(),
        "serverRestart stays a diagnostic"
    );
}
