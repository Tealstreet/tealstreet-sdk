//! Retained entry executions stay bounded (Codex #3989 round 6, finding 2), one
//! dropped for contradicting reports leaves doubt scoped to its order (round 7),
//! a forgotten native-ID mapping still names a held entry (round 9) without
//! ever doubting one by count (Claude, after round 9), and evidence lost while
//! nothing held its order doubts only an entry associated after it (round 12).
use super::*;
use crate::trading::cascade::Evidence;

const ENTRY: &str = "7112345678901234513";
const NATIVE: &str = "0x01010104037b0e3a0000000137dc9494";
/// The GRVT time every report here carries; entries created by then may own one.
const AT: u64 = 1_700_000_000_002_000_000;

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
    account.associations.insert(ENTRY.into(), NATIVE.into());
    (account, store)
}
fn report(client: String, native: String) -> Sighting {
    Sighting::Execution(Evidence {
        client,
        native,
        proven: true,
        at: AT,
    })
}

/// Codex's probe: distinct reports naming one live order, by its native ID under
/// unreadable client IDs, or by its link under distinct native IDs. They
/// contradict each other, so only the newest two naming it are kept, and no
/// order loses a report no other kept one replaces.
#[test]
fn contradicting_reports_naming_one_live_order_keep_the_newest_two() {
    let variants: [fn(usize) -> Sighting; 2] = [
        |n| report(format!("x{n}"), NATIVE.into()),
        |n| report(ENTRY.into(), format!("0x09{n:030}")),
    ];
    for variant in variants {
        let (mut account, store) = live();
        for n in 0..6_000 {
            account.sighted(&store, variant(n));
            assert!(account.entry_fills.len() <= REPORTS_PER_ID);
        }
        for n in [5_998, 5_999] {
            let Sighting::Execution(newest) = variant(n) else {
                unreachable!()
            };
            assert!(account.entry_fills.contains(&newest));
        }
        assert_eq!(account.missed, None);
        assert!(account.doubted.is_empty());
    }
}

/// The entry's own fill dropped for two reports naming its link under other
/// native IDs doubts the native ID it alone named, and the client mapped to it.
/// That doubt ends when a report names the order again, or once nothing holds
/// it: not its row, nor its native-ID mapping.
#[test]
fn contradicted_doubt_ends_only_by_report_or_order_gone() {
    let (mut account, mut store) = live();
    let contradict = |account: &mut Account, store: &Store, from: usize| {
        for n in from..from + REPORTS_PER_ID {
            account.sighted(store, report(ENTRY.into(), format!("0x09{n:030}")));
        }
    };

    account.sighted(&store, report(ENTRY.into(), NATIVE.into()));
    contradict(&mut account, &store, 0);
    assert!(account.doubted.contains_key(NATIVE));
    assert!(account.doubted.contains_key(ENTRY));
    account.sighted(&store, report(ENTRY.into(), NATIVE.into()));
    assert!(account.doubted.is_empty());

    contradict(&mut account, &store, 10);
    assert!(account.doubted.contains_key(NATIVE));
    store.remove_orders(&[ENTRY]);
    account.prune(&store);
    assert!(account.doubted.contains_key(NATIVE));
    account.native_ids.remove(ENTRY);
    account.prune(&store);
    assert!(account.doubted.is_empty());
    assert_eq!(account.missed, None);
    // Lost, not forgotten: the entry associated again can't rule its fill out.
    assert_eq!(account.associated_native(ENTRY), None);
    assert!(account.lost_for(ENTRY, NATIVE, AT - 1));
}

/// Codex #3989 round 7, finding 1 without its count cap: fills for more held
/// orders than the old cap never drop the entry's fill or doubt anything.
#[test]
fn many_held_orders_fills_keep_every_report_without_doubt() {
    let (mut account, mut store) = live();
    let template = store.order(ENTRY).unwrap().clone();
    account.sighted(&store, report(ENTRY.into(), NATIVE.into()));
    for n in 0..3_000 {
        let id = format!("71{:015}13", 200_000_000_000_000_u64 + n);
        store.upsert_order(Order {
            id: id.clone(),
            client_order_id: Some(id.clone()),
            ..template.clone()
        });
        account.sighted(&store, report(id, format!("0x0a{n:030}")));
    }
    assert_eq!(account.entry_fills.len(), 3_001);
    assert_eq!(account.entry_fills[0].client, ENTRY);
    assert!(account.doubted.is_empty());
}

/// Reports no known order holds are pruned, never latching doubt.
#[test]
fn unheld_reports_are_pruned_without_doubt() {
    let (mut account, store) = live();
    account.sighted(&store, report(ENTRY.into(), NATIVE.into()));
    for n in 0..6_000 {
        account.sighted(&store, report(String::new(), format!("0x09{n:030}")));
        assert!(account.entry_fills.len() <= PRUNE_FLOOR);
    }
    assert!(account.entry_fills.contains(&Evidence {
        client: ENTRY.into(),
        native: NATIVE.into(),
        proven: true,
        at: AT,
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
        at: AT,
    };
    account.sighted(&store, Sighting::Execution(unproven.clone()));
    account.sighted(&store, Sighting::Execution(unproven));
    account.sighted(&store, report(ENTRY.into(), NATIVE.into()));
    account.sighted(&store, report(ENTRY.into(), NATIVE.into()));
    assert_eq!(account.entry_fills.len(), 1);
    assert!(account.entry_fills[0].proven);
}

/// Forgets `ENTRY`'s native-ID mapping behind `RECENT_LIMIT` newer identities.
fn evict_mapping(account: &mut Account) {
    account.identity_queue.push_back(ENTRY.into());
    for n in 0..RECENT_LIMIT {
        account.identity_queue.push_back(format!("{n}"));
    }
    account.trim_identities();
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
        at: AT,
    };
    for before in [true, false] {
        let (mut account, mut store) = live();
        if before {
            account.sighted(&store, report(String::new(), NATIVE.into()));
        }
        evict_mapping(&mut account);
        assert_eq!(account.associated_native(ENTRY), Some(NATIVE));
        if !before {
            account.sighted(&store, report(String::new(), NATIVE.into()));
        }
        for n in 0..6_000 {
            account.sighted(&store, report(String::new(), format!("0x09{n:030}")));
            assert!(account.entry_fills.len() <= PRUNE_FLOOR);
        }
        assert!(account.entry_fills.contains(&fill), "before {before}");
        assert!(account.doubted.is_empty(), "before {before}");

        store.remove_orders(&[ENTRY]);
        for n in 6_000..6_000 + PRUNE_FLOOR {
            account.sighted(&store, report(String::new(), format!("0x09{n:030}")));
        }
        assert!(!account.entry_fills.contains(&fill), "before {before}");
        assert!(account.doubted.is_empty(), "before {before}");
    }
}

/// Associations are pruned only once nothing holds them, never by count and
/// never into doubt (Claude, after round 9: 1,025 held, unfilled entries).
#[test]
fn associations_are_pruned_only_once_unheld() {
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
            account.associate(&store, id, &format!("0x{n:032x}"), Since::Created(0));
            if !held {
                assert!(account.associations.len() <= 2 * PRUNE_FLOOR);
            }
        }
        assert!(account.associated_native(&ids[3_999]).is_some());
        assert_eq!(account.associated_native(&ids[0]).is_some(), held);
        assert_eq!(account.associations.len() == 4_001, held);
        assert!(account.doubted.is_empty());
        assert_eq!(account.drops, 0);
    }
}

/// An association outlives its mapping's return, so a census rotating every
/// identity never re-checks it, and goes once a new lifecycle reuses the client
/// ID, so its read-back never uses the previous lifecycle's native ID.
#[test]
fn only_a_new_lifecycle_clears_an_association() {
    let (mut account, store) = live();
    for _ in 0..3 {
        evict_mapping(&mut account);
        assert_eq!(account.associated_native(ENTRY), Some(NATIVE));
        account.record_identity(&store, ENTRY, Some(NATIVE), 0.);
        assert_eq!(account.associated_native(ENTRY), Some(NATIVE));
    }
    account.record_identity(&store, ENTRY, None, 1.);
    assert_eq!(account.associated_native(ENTRY), None);
    assert!(!account.native_ids.contains_key(ENTRY));
}

/// Codex #3989 round 12, as a structure: reports nothing holds are pruned, so
/// their loss is dated. An entry associated only afterwards and created by
/// then, or placed before it, is doubted; one created later, placed after it,
/// or associated before it (its reports were held) is not.
#[test]
fn lost_evidence_doubts_only_an_entry_associated_after_it() {
    let (mut account, store) = live();
    let lose = |account: &mut Account| {
        for n in 0..PRUNE_FLOOR + 1 {
            account.sighted(&store, report(String::new(), format!("0x09{n:030}")));
        }
    };
    let placed_before = account.drops;
    lose(&mut account);
    assert_eq!((account.drops, account.dropped_through), (1, AT));
    assert!(account.doubted.is_empty());
    assert!(!account.lost_for(ENTRY, NATIVE, AT - 1));

    let cases = [
        ("created by the loss", Since::Created(AT), true),
        ("creation unknown", Since::Created(0), true),
        ("created after", Since::Created(AT + 1), false),
        ("placed before", Since::Sent(placed_before), true),
        ("placed after", Since::Sent(account.drops), false),
    ];
    for (n, (case, since, doubted)) in cases.into_iter().enumerate() {
        let client = format!("71{n:015}13");
        let native = format!("0x0b{n:030}");
        account.associate(&store, &client, &native, since);
        assert_eq!(account.doubted.contains_key(&client), doubted, "{case}");
        assert_eq!(account.doubted.contains_key(&native), doubted, "{case}");
        // Associated again, it was held all along: nothing more is doubted.
        account.doubted.clear();
        account.associate(&store, &client, &native, since);
        assert!(account.doubted.is_empty(), "{case}");
    }
}

/// Codex #3989 round 15, finding 2: once evidence was lost, every identity the
/// session learns afterwards is doubted in the account. A running cascade keeps
/// only its own entries' doubt, so unrelated identities churning through the
/// account never grow its record. Control: one of its entries associated
/// during the command is doubted in the cascade at once.
#[test]
fn a_running_cascade_keeps_only_its_own_entries_doubt() {
    const SECOND: &str = "7112345678901234613";
    let (mut account, store) = live();
    for n in 0..PRUNE_FLOOR + 1 {
        account.sighted(&store, report(String::new(), format!("0x09{n:030}")));
    }
    assert!(account.drops > 0);
    let ids: HashSet<String> = [ENTRY, NATIVE, SECOND].map(str::to_owned).into();
    let unknown: HashSet<String> = [SECOND.to_owned()].into();
    account.watch_cascade(Some(crate::trading::cascade::Scope { ids, unknown }));
    for n in 0..6_000 {
        let client = format!("71{:015}13", 300_000_000_000_000_u64 + n);
        account.record_identity(&store, &client, Some(&format!("0x0d{n:030}")), 0.);
    }
    let watch = account.watch.as_ref().expect("running");
    assert!(watch.doubted().is_empty(), "{}", watch.doubted().len());
    account.record_identity(
        &store,
        SECOND,
        Some("0x0e000000000000000000000000000001"),
        0.,
    );
    let watch = account.watch.as_ref().expect("running");
    assert_eq!(watch.doubted().keys().collect::<Vec<_>>(), [SECOND]);
}
