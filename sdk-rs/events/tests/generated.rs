//! Web and mobile read TypeScript generated from `src/v1.rs`; this test is the
//! generator and the drift gate. Regenerate with
//! `UPDATE_EVENTS_TS=1 cargo test -p tealstreet-events --test generated`.
use std::{fs, path::Path};
use tealstreet_events::v1::{
    AccountEventV1, AccountKind, AccountRef, ConsumerEventV1, Freshness, MarketEventV1, OrderSide,
    OrderType, PositionRowT0, PositionRowT1, PositionSide, PositionsT0, PositionsT1, StoredEventV1,
    T1, Totals, V1, WidgetAccountV1, WidgetClientFrame, WidgetServerFrame, WidgetSummaryV1,
};
use ts_rs::{Config, TS};

const COMMITTED: &str = "../../packages/safe-cex/src/generated/events";
/// Example values for decoders that cannot import TypeScript (the iOS widget's
/// Swift `Decodable`): serialized from Rust, gated like the `.ts` files.
const FIXTURE: &str = "fixtures/WidgetSummaryV1.json";

fn export_all(out: &Path) {
    let config = Config::new().with_out_dir(out).with_large_int("number");
    AccountEventV1::export_all(&config).unwrap();
    ConsumerEventV1::export_all(&config).unwrap();
    StoredEventV1::export_all(&config).unwrap();
    AccountKind::export_all(&config).unwrap();
    MarketEventV1::export_all(&config).unwrap();
    WidgetClientFrame::export_all(&config).unwrap();
    WidgetServerFrame::export_all(&config).unwrap();
    WidgetSummaryV1::export_all(&config).unwrap();
}

fn account(digest: char, venue: &str) -> AccountRef {
    AccountRef {
        digest: digest.to_string().repeat(64),
        venue: venue.into(),
    }
}

fn row(symbol: &str, side: PositionSide, upnl: &str, size: &str) -> PositionRowT0 {
    PositionRowT0 {
        symbol: symbol.into(),
        side,
        upnl_currency: Some(upnl.into()),
        size_currency: Some(size.into()),
    }
}

fn amounts(size: f64, upnl: f64) -> PositionRowT1 {
    PositionRowT1 {
        size: Some(size),
        entry_price: Some(100_000.0),
        mark_price: Some(101_000.0),
        upnl: Some(upnl),
        liquidation_price: None,
    }
}

fn summary(privacy_mode: bool, accounts: Vec<WidgetAccountV1>) -> WidgetSummaryV1 {
    WidgetSummaryV1 {
        v: V1,
        server_time: 1_765_800_000_000,
        privacy_mode,
        accounts,
    }
}

/// One case per state the widget renders (`WIDGET_DEVICE.md`).
fn widget_summary_cases() -> serde_json::Value {
    let open = PositionsT0 {
        loaded: true,
        rows: vec![row("BTCUSDT", PositionSide::Long, "USDT", "BTC")],
        row_count: 1,
    };
    let fresh = |positions, amounts| WidgetAccountV1 {
        account: account('a', "bybit"),
        freshness: Freshness::Fresh,
        observed_at: Some(1_765_799_990_000),
        positions: Some(positions),
        amounts,
    };
    let cases = [
        (
            "freshWithAmountsAndTotals",
            summary(
                false,
                vec![fresh(
                    open.clone(),
                    T1::Present(PositionsT1 {
                        rows: vec![amounts(0.25, 250.0)],
                        totals: Some(Totals {
                            upnl: Some(250.0),
                            currency: Some("USDT".into()),
                        }),
                    }),
                )],
            ),
        ),
        (
            "freshFlat",
            summary(
                false,
                vec![fresh(
                    PositionsT0 {
                        loaded: true,
                        rows: vec![],
                        row_count: 0,
                    },
                    T1::Present(PositionsT1 {
                        rows: vec![],
                        totals: Some(Totals {
                            upnl: Some(0.0),
                            currency: None,
                        }),
                    }),
                )],
            ),
        ),
        (
            "delayedWithRows",
            summary(
                false,
                vec![WidgetAccountV1 {
                    freshness: Freshness::Delayed,
                    ..fresh(
                        open.clone(),
                        T1::Present(PositionsT1 {
                            rows: vec![amounts(0.25, 250.0)],
                            totals: Some(Totals {
                                upnl: Some(250.0),
                                currency: Some("USDT".into()),
                            }),
                        }),
                    )
                }],
            ),
        ),
        (
            "unknown",
            summary(
                false,
                vec![WidgetAccountV1 {
                    account: account('b', "okx"),
                    freshness: Freshness::Unknown,
                    observed_at: None,
                    positions: None,
                    amounts: T1::NotCaptured,
                }],
            ),
        ),
        (
            "privacyMode",
            summary(true, vec![fresh(open.clone(), T1::NotCaptured)]),
        ),
        (
            "inverseRow",
            summary(
                false,
                vec![fresh(
                    PositionsT0 {
                        loaded: true,
                        rows: vec![row("BTCUSD", PositionSide::Short, "BTC", "USD")],
                        row_count: 1,
                    },
                    T1::Present(PositionsT1 {
                        rows: vec![amounts(5_000.0, 0.0021)],
                        totals: Some(Totals {
                            upnl: Some(0.0021),
                            currency: Some("BTC".into()),
                        }),
                    }),
                )],
            ),
        ),
        (
            "totalsNull",
            summary(
                false,
                vec![fresh(
                    PositionsT0 {
                        loaded: false,
                        rows: vec![row("BTCUSDT", PositionSide::Long, "USDT", "BTC")],
                        row_count: 1,
                    },
                    T1::Present(PositionsT1 {
                        rows: vec![amounts(0.25, 250.0)],
                        totals: None,
                    }),
                )],
            ),
        ),
    ];
    let mut object = serde_json::Map::new();
    for (name, value) in cases {
        object.insert(name.into(), serde_json::to_value(value).unwrap());
    }
    serde_json::Value::Object(object)
}

fn fixture_text() -> String {
    serde_json::to_string_pretty(&widget_summary_cases()).unwrap() + "\n"
}

fn files(dir: &Path) -> Vec<(String, String)> {
    let mut found: Vec<_> = fs::read_dir(dir)
        .map(|entries| {
            entries
                .map(|entry| entry.unwrap().path())
                .filter(|path| path.extension().is_some_and(|ext| ext == "ts"))
                .map(|path| {
                    let name = path.file_name().unwrap().to_string_lossy().into_owned();
                    (name, fs::read_to_string(&path).unwrap())
                })
                .collect()
        })
        .unwrap_or_default();
    found.sort();
    found
}

#[test]
fn committed_typescript_matches_the_rust_contract() {
    let fresh = std::env::temp_dir().join(format!("tealstreet-events-ts-{}", std::process::id()));
    let _ = fs::remove_dir_all(&fresh);
    export_all(&fresh);
    let committed = Path::new(env!("CARGO_MANIFEST_DIR")).join(COMMITTED);
    if std::env::var_os("UPDATE_EVENTS_TS").is_some() {
        let _ = fs::remove_dir_all(&committed);
        fs::create_dir_all(&committed).unwrap();
        for (name, source) in files(&fresh) {
            fs::write(committed.join(name), source).unwrap();
        }
        fs::create_dir_all(committed.join("fixtures")).unwrap();
        fs::write(committed.join(FIXTURE), fixture_text()).unwrap();
    }
    let (generated, on_disk) = (files(&fresh), files(&committed));
    let _ = fs::remove_dir_all(&fresh);
    assert!(!generated.is_empty());
    assert_eq!(
        generated.iter().map(|(name, _)| name).collect::<Vec<_>>(),
        on_disk.iter().map(|(name, _)| name).collect::<Vec<_>>(),
        "regenerate packages/safe-cex/src/generated/events (see this file's header)"
    );
    for ((name, fresh), (_, disk)) in generated.iter().zip(&on_disk) {
        assert_eq!(fresh, disk, "{name}: regenerate it from src/v1.rs");
    }
    assert_eq!(
        fs::read_to_string(committed.join(FIXTURE)).ok(),
        Some(fixture_text()),
        "{FIXTURE}: regenerate it from tests/generated.rs"
    );
}

#[test]
fn every_widget_fixture_decodes_as_the_contract() {
    let cases = widget_summary_cases();
    for (name, value) in cases.as_object().unwrap() {
        serde_json::from_value::<WidgetSummaryV1>(value.clone())
            .unwrap_or_else(|error| panic!("{name}: {error}"));
    }
    let privacy = &cases["privacyMode"];
    assert_eq!(privacy["privacyMode"], true);
    assert_eq!(
        privacy["accounts"][0].get("amounts"),
        Some(&serde_json::Value::Null)
    );
    assert_eq!(
        cases["unknown"]["accounts"][0]["positions"],
        serde_json::Value::Null
    );
}

/// The events crate restates safe-cex's enums so the gateway's copy stays
/// self-contained. Each pin lists the variants once and matches them in both
/// directions, so a variant added or removed on either side fails to compile,
/// and a respelling fails the serialization comparison.
macro_rules! pin_restated_enum {
    ($test:ident, $theirs:path, $ours:path, [$($variant:ident),+ $(,)?]) => {
        #[test]
        fn $test() {
            use $theirs as Theirs;
            use $ours as Ours;
            let forward = |theirs: Theirs| match theirs {
                $(Theirs::$variant => Ours::$variant,)+
            };
            let backward = |ours: Ours| match ours {
                $(Ours::$variant => Theirs::$variant,)+
            };
            for theirs in [$(Theirs::$variant),+] {
                let ours = forward(theirs);
                assert_eq!(
                    serde_json::to_value(theirs).unwrap(),
                    serde_json::to_value(ours).unwrap()
                );
                assert_eq!(
                    serde_json::to_value(backward(ours)).unwrap(),
                    serde_json::to_value(theirs).unwrap()
                );
            }
        }
    };
}

pin_restated_enum!(
    order_type_spellings_are_safe_cex_types,
    safe_cex_types::OrderType,
    OrderType,
    [
        Market,
        Limit,
        Conditional,
        StopLoss,
        TakeProfit,
        TrailingStopLoss
    ]
);
pin_restated_enum!(
    order_side_spellings_are_safe_cex_types,
    safe_cex_types::OrderSide,
    OrderSide,
    [Buy, Sell]
);
pin_restated_enum!(
    position_side_spellings_are_safe_cex_types,
    safe_cex_types::PositionSide,
    PositionSide,
    [Long, Short]
);
