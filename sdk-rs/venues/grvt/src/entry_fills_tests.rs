//! Retained entry executions stay bounded (Codex #3989 round 6, finding 2).
use super::*;
use crate::trading::cascade::{CROWDED, Evidence};

const ENTRY: &str = "7112345678901234513";
const NATIVE: &str = "0x01010104037b0e3a0000000137dc9494";

/// One live linked order, mapped to its native ID.
fn live() -> (Account, Store) {
    let mut store = Store::default();
    store.upsert_order(Order {
        id: ENTRY.into(),
        parent_id: None,
        status: OrderStatus::Open,
        symbol: "BTC_USDT_PERP".into(),
        kind: OrderType::Limit,
        side: OrderSide::Buy,
        price: 100.,
        amount: 1.,
        filled: 0.,
        remaining: 1.,
        reduce_only: false,
        close: None,
        client_order_id: Some(ENTRY.into()),
        time_in_force: Some(TimeInForce::GoodTillCancel),
        last_update: 0.,
        trigger_type: None,
        take_profit: None,
        stop_loss: None,
        extra: None,
    });
    let mut account = Account::default();
    account.native_ids.insert(ENTRY.into(), NATIVE.into());
    (account, store)
}
fn report(client: String, native: String) -> Sighting {
    Sighting::Execution(Evidence {
        client,
        native,
        proven: true,
    })
}

/// Codex's probe: distinct reports naming one live order, by its native ID under
/// unreadable client IDs, or by its link under distinct native IDs.
#[test]
fn reports_naming_one_live_order_stay_capped_and_latch_doubt() {
    let variants: [fn(usize) -> Sighting; 2] = [
        |n| report(format!("x{n}"), NATIVE.into()),
        |n| report(ENTRY.into(), format!("0x09{n:030}")),
    ];
    for variant in variants {
        let (mut account, store) = live();
        for n in 0..6_000 {
            account.sighted(&store, variant(n));
            assert!(account.entry_fills.len() <= ENTRY_FILLS_CAP);
        }
        assert_eq!(account.entry_fills.len(), ENTRY_FILLS_CAP);
        // Oldest first: the newest report is kept.
        let Sighting::Execution(newest) = variant(5_999) else {
            unreachable!()
        };
        assert!(account.entry_fills.contains(&newest));
        assert_eq!(account.missed, Some(CROWDED));
    }
}

/// Reports no known order holds are pruned, never latching doubt.
#[test]
fn unheld_reports_are_pruned_without_doubt() {
    let (mut account, store) = live();
    account.sighted(&store, report(ENTRY.into(), NATIVE.into()));
    for n in 0..6_000 {
        account.sighted(&store, report(String::new(), format!("0x09{n:030}")));
        assert!(account.entry_fills.len() <= ENTRY_FILLS_CAP);
    }
    assert!(account.entry_fills.contains(&Evidence {
        client: ENTRY.into(),
        native: NATIVE.into(),
        proven: true,
    }));
    assert_eq!(account.missed, None);
}

/// One record per identity pair; a proven report upgrades an unproven one.
#[test]
fn a_repeated_report_keeps_one_record() {
    let (mut account, store) = live();
    let unproven = Evidence {
        client: ENTRY.into(),
        native: NATIVE.into(),
        proven: false,
    };
    account.sighted(&store, Sighting::Execution(unproven.clone()));
    account.sighted(&store, Sighting::Execution(unproven));
    account.sighted(&store, report(ENTRY.into(), NATIVE.into()));
    account.sighted(&store, report(ENTRY.into(), NATIVE.into()));
    assert_eq!(account.entry_fills.len(), 1);
    assert!(account.entry_fills[0].proven);
}
