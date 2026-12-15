//! Web and mobile read TypeScript generated from `src/v1.rs`; this test is the
//! generator and the drift gate. Regenerate with
//! `UPDATE_EVENTS_TS=1 cargo test -p tealstreet-events --test generated`.
use std::{fs, path::Path};
use tealstreet_events::v1::{
    AccountEventV1, AccountKind, MarketEventV1, OrderType, WidgetClientFrame, WidgetServerFrame,
    WidgetSummaryV1,
};
use ts_rs::{Config, TS};

const COMMITTED: &str = "../../packages/safe-cex/src/generated/events";

fn export_all(out: &Path) {
    let config = Config::new().with_out_dir(out).with_large_int("number");
    AccountEventV1::export_all(&config).unwrap();
    AccountKind::export_all(&config).unwrap();
    MarketEventV1::export_all(&config).unwrap();
    WidgetClientFrame::export_all(&config).unwrap();
    WidgetServerFrame::export_all(&config).unwrap();
    WidgetSummaryV1::export_all(&config).unwrap();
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
}

/// The events crate restates safe-cex's order type spellings so the gateway's
/// copy stays self-contained; this exhaustive match fails to compile on drift.
#[test]
fn order_type_spellings_are_safe_cex_types() {
    use safe_cex_types::OrderType as Theirs;
    let pairs = |theirs: Theirs| match theirs {
        Theirs::Market => OrderType::Market,
        Theirs::Limit => OrderType::Limit,
        Theirs::Conditional => OrderType::Conditional,
        Theirs::StopLoss => OrderType::StopLoss,
        Theirs::TakeProfit => OrderType::TakeProfit,
        Theirs::TrailingStopLoss => OrderType::TrailingStopLoss,
    };
    for theirs in [
        Theirs::Market,
        Theirs::Limit,
        Theirs::Conditional,
        Theirs::StopLoss,
        Theirs::TakeProfit,
        Theirs::TrailingStopLoss,
    ] {
        assert_eq!(
            serde_json::to_value(theirs).unwrap(),
            serde_json::to_value(pairs(theirs)).unwrap()
        );
    }
}
