//! Retained entry executions stay bounded (Codex #3989 round 6, finding 2), an
//! evicted one leaves doubt scoped to its order (round 7), and a forgotten
//! native-ID mapping still names a held entry (round 9).
use super::*;
use crate::trading::cascade::Evidence;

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
/// unreadable client IDs, or by its link under distinct native IDs. Evicting
/// them doubts only that order, never the account.
#[test]
fn reports_naming_one_live_order_stay_capped_and_doubt_only_it() {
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
        assert_eq!(account.missed, None);
        assert!(account.doubted.contains(ENTRY));
        assert!(account.doubted.iter().all(|id| id == ENTRY || id == NATIVE));
    }
}

/// An evicted execution's doubt ends when a report names its order again, or
/// once nothing holds it: not its row, nor its native-ID mapping. The flood
/// names another order.
#[test]
fn evicted_doubt_ends_only_by_report_or_order_gone() {
    const OTHER: &str = "7112345678901234613";
    const OTHER_NATIVE: &str = "0x01010104037b0e3a0000000137dc0002";
    let (mut account, mut store) = live();
    let mut other = store.order(ENTRY).unwrap().clone();
    other.id = OTHER.into();
    other.client_order_id = Some(OTHER.into());
    store.upsert_order(other);
    account.native_ids.insert(OTHER.into(), OTHER_NATIVE.into());
    let flood = |account: &mut Account, store: &Store, from: usize| {
        for n in from..from + ENTRY_FILLS_CAP {
            account.sighted(store, report(format!("x{n}"), OTHER_NATIVE.into()));
        }
    };

    account.sighted(&store, report(ENTRY.into(), NATIVE.into()));
    flood(&mut account, &store, 0);
    assert!(account.doubted.contains(ENTRY));
    assert!(account.doubted.contains(NATIVE));
    account.sighted(&store, report(ENTRY.into(), NATIVE.into()));
    assert!(!account.doubted.contains(ENTRY));
    assert!(!account.doubted.contains(NATIVE));

    flood(&mut account, &store, ENTRY_FILLS_CAP);
    assert!(account.doubted.contains(ENTRY));
    store.remove_orders(&[ENTRY]);
    account.prune_doubted(&store);
    assert!(account.doubted.contains(ENTRY));
    account.native_ids.remove(ENTRY);
    account.prune_doubted(&store);
    assert!(!account.doubted.contains(ENTRY));
    assert!(!account.doubted.contains(NATIVE));
    assert!(account.doubted.contains(OTHER));
    assert_eq!(account.missed, None);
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
    assert!(account.doubted.is_empty());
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

/// Forgets `ENTRY`'s native-ID mapping behind `RECENT_LIMIT` newer identities.
fn evict_mapping(account: &mut Account, store: &Store) {
    account.identity_queue.push_back(ENTRY.into());
    for n in 0..RECENT_LIMIT {
        account.identity_queue.push_back(format!("{n}"));
    }
    account.trim_identities(store);
    assert!(!account.native_ids.contains_key(ENTRY));
}

/// Codex #3989 round 9: a held entry whose native-ID mapping was forgotten keeps
/// its native ID held, so its native-only report, received before or after,
/// outlives a flood of unattributed ones. Once nothing holds the entry, neither
/// is held and no doubt is left behind.
#[test]
fn an_unmapped_entry_keeps_its_native_only_report() {
    let fill = Evidence {
        client: String::new(),
        native: NATIVE.into(),
        proven: true,
    };
    for before in [true, false] {
        let (mut account, mut store) = live();
        if before {
            account.sighted(&store, report(String::new(), NATIVE.into()));
        }
        evict_mapping(&mut account, &store);
        assert_eq!(account.unmapped_native(ENTRY), Some(NATIVE));
        if !before {
            account.sighted(&store, report(String::new(), NATIVE.into()));
        }
        for n in 0..6_000 {
            account.sighted(&store, report(String::new(), format!("0x09{n:030}")));
            assert!(account.entry_fills.len() <= ENTRY_FILLS_CAP);
        }
        assert!(account.entry_fills.contains(&fill), "before {before}");
        assert!(account.doubted.is_empty(), "before {before}");

        store.remove_orders(&[ENTRY]);
        for n in 6_000..6_000 + ENTRY_FILLS_CAP {
            account.sighted(&store, report(String::new(), format!("0x09{n:030}")));
        }
        assert!(!account.entry_fills.contains(&fill), "before {before}");
        assert!(account.doubted.is_empty(), "before {before}");
    }
}

/// Unmapped entries stay bounded: unheld ones are pruned without doubt, and
/// past 1,024 held ones the oldest go, each doubted instead.
#[test]
fn unmapped_entries_stay_bounded() {
    for held in [false, true] {
        let (mut account, mut store) = live();
        let template = store.order(ENTRY).unwrap().clone();
        let ids: Vec<String> = (0..4_000).map(|n| format!("71{n:015}13")).collect();
        for (n, id) in ids.iter().enumerate() {
            if held {
                store.upsert_order(Order {
                    id: id.clone(),
                    client_order_id: Some(id.clone()),
                    ..template.clone()
                });
            }
            account.native_ids.insert(id.clone(), format!("0x{n:032x}"));
            account.identity_queue.push_back(id.clone());
            account.trim_identities(&store);
            assert!(account.unmapped.len() <= 2 * ENTRY_FILLS_CAP);
        }
        // The newest stay unmapped either way.
        assert!(account.unmapped_native(&ids[2_999]).is_some());
        assert_eq!(account.doubted.contains(&ids[0]), held);
        assert!(account.doubted.len() <= 2 * ENTRY_FILLS_CAP);
        assert!(account.doubted.iter().all(|id| ids.contains(id)));
    }
}
