//! Resident quotas include disconnected accounts and in-flight construction.
use super::*;

type Key = (String, String);

pub(super) struct Budget {
    pending: Mutex<HashMap<Key, usize>>,
    per_user: usize,
    per_box: usize,
}

impl Default for Budget {
    fn default() -> Self {
        Self::new(crate::config::ResidentLimits::default())
    }
}

impl Budget {
    pub(super) fn new(limits: crate::config::ResidentLimits) -> Self {
        Self {
            pending: Mutex::default(),
            per_user: limits.per_user,
            per_box: limits.per_box,
        }
    }
}

pub(super) struct Reservation<'a> {
    budget: &'a Budget,
    key: Key,
    replacement: Option<Arc<Account>>,
}

impl Budget {
    pub(super) fn check(
        &self,
        accounts: &AccountEntries,
        key: &Key,
        replacement: Option<&Account>,
    ) -> Result<(), String> {
        let pending = self.pending.lock().unwrap();
        let mut total = 0;
        let mut owned = 0;
        for (existing, account) in accounts.iter() {
            if existing == key
                || account.delegated().is_none()
                || replacement.is_some_and(|old| std::ptr::eq(old, account.as_ref()))
            {
                continue;
            }
            total += 1;
            owned += usize::from(existing.0 == key.0);
        }
        for existing in pending.keys() {
            if existing == key
                || accounts
                    .get(existing)
                    .is_some_and(|a| a.delegated().is_some())
            {
                continue;
            }
            total += 1;
            owned += usize::from(existing.0 == key.0);
        }
        if owned >= self.per_user {
            return Err(crate::envelope::ResidentRefusal::User.message().into());
        }
        if total >= self.per_box {
            return Err(crate::envelope::ResidentRefusal::Box.message().into());
        }
        Ok(())
    }

    pub(super) fn reserve<'a>(
        &'a self,
        accounts: &AccountEntries,
        key: Key,
        label: Option<&str>,
    ) -> Result<Reservation<'a>, String> {
        let replacement = if let Some(label) = label {
            if label.is_empty() || label.len() > crate::session::bounds::SESSION_NAME_BYTES {
                return Err(crate::envelope::ResidentRefusal::Replacement
                    .message()
                    .into());
            }
            let matching: Vec<_> = accounts
                .iter()
                .filter(|(old, account)| {
                    old.0 == key.0 && *old != &key && account.delegated().is_some() && {
                        let holders = account.holders.lock().unwrap();
                        account.name == label || holders.has_label(label)
                    }
                })
                .map(|(_, a)| a.clone())
                .collect();
            let [account] = matching.as_slice() else {
                return Err(crate::envelope::ResidentRefusal::Replacement
                    .message()
                    .into());
            };
            let holders = account.holders.lock().unwrap();
            if holders.disposed
                || holders.retention.is_none()
                || holders.by_id.values().any(Option::is_some)
            {
                return Err(crate::envelope::ResidentRefusal::Replacement
                    .message()
                    .into());
            }
            drop(holders);
            Some(account.clone())
        } else {
            None
        };
        self.check(accounts, &key, replacement.as_deref())?;
        let mut pending = self.pending.lock().unwrap();
        *pending.entry(key.clone()).or_default() += 1;
        Ok(Reservation {
            budget: self,
            key,
            replacement,
        })
    }
}

impl Reservation<'_> {
    pub(super) fn commit_replacement(
        &self,
        accounts: &mut AccountEntries,
    ) -> Result<Option<Arc<Account>>, String> {
        self.budget
            .check(accounts, &self.key, self.replacement.as_deref())?;
        let Some(old) = &self.replacement else {
            return Ok(None);
        };
        let key = (old.user.clone(), old.registry_name().to_owned());
        if !accounts
            .get(&key)
            .is_some_and(|current| Arc::ptr_eq(current, old))
        {
            return Err(crate::envelope::ResidentRefusal::Replacement
                .message()
                .into());
        }
        let mut holders = old.holders.lock().unwrap();
        if holders.disposed
            || holders.retention.is_none()
            || holders.by_id.values().any(Option::is_some)
        {
            return Err(crate::envelope::ResidentRefusal::Replacement
                .message()
                .into());
        }
        holders.cancel_retention();
        holders.disposed = true;
        accounts.remove(&key);
        Ok(Some(old.clone()))
    }
}

impl Drop for Reservation<'_> {
    fn drop(&mut self) {
        let mut pending = self.budget.pending.lock().unwrap();
        let count = pending.get_mut(&self.key).unwrap();
        *count -= 1;
        if *count == 0 {
            pending.remove(&self.key);
        }
    }
}

#[cfg(test)]
mod tests {
    #![cfg_attr(not(target_os = "linux"), allow(dead_code, unused_imports))]
    use super::*;
    use crate::accounts::delegated_retention_tests::resident_with_identity;

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn configured_registry_limits_refuse_only_the_new_resident() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let registry = Registry::new(
                    EngineThreads::start(1).unwrap(),
                    Duration::from_millis(1),
                    Duration::from_secs(60),
                )
                .with_resident_limits(crate::config::ResidentLimits {
                    per_user: 1,
                    per_box: 2,
                });
                let (alice, _alice_io) = resident_with_identity(&registry, "alice", Some("one"));
                let (bob, _bob_io) = resident_with_identity(&registry, "bob", Some("one"));
                let accounts = registry.accounts.lock().unwrap();
                assert_eq!(
                    registry.resident_budget.check(
                        &accounts,
                        &("alice".into(), "two".into()),
                        None
                    ),
                    Err(crate::envelope::ResidentRefusal::User.message().into()),
                );
                assert_eq!(
                    registry.resident_budget.check(
                        &accounts,
                        &("carol".into(), "one".into()),
                        None
                    ),
                    Err(crate::envelope::ResidentRefusal::Box.message().into()),
                );
                assert_eq!(accounts.len(), 2);
                assert!(alice.handle.disposal_cause().is_none());
                assert!(bob.handle.disposal_cause().is_none());
            })
            .await;
    }

    #[tokio::test]
    async fn same_identity_inits_and_settings_successors_reuse_one_reservation() {
        let registry = super::super::tests::registry();
        let budget = Budget {
            per_user: 1,
            per_box: 1,
            ..Default::default()
        };
        let key = ("alice".to_owned(), "account".to_owned());
        let (first, repeat) = {
            let accounts = registry.accounts.lock().unwrap();
            (
                budget.reserve(&accounts, key.clone(), None).unwrap(),
                budget.reserve(&accounts, key.clone(), None).unwrap(),
            )
        };
        let older = registry
            .begin_init("alice", "account", false, "old-settings", None)
            .unwrap();
        let newer = registry
            .begin_init("alice", "account", false, "new-settings", None)
            .unwrap();
        let accounts = registry.accounts.lock().unwrap();
        let successor = budget.reserve(&accounts, key, None).unwrap();
        assert!(older.authority.check_admission().is_err());
        assert!(newer.authority.check_admission().is_ok());
        drop(first);
        drop(repeat);
        assert!(
            budget
                .reserve(&accounts, ("bob".into(), "other".into()), None)
                .is_err()
        );
        drop(successor);
        assert!(
            budget
                .reserve(&accounts, ("bob".into(), "other".into()), None)
                .is_ok()
        );
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn live_retained_and_pending_residents_share_limits_but_owners_are_separate() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let registry = super::super::tests::registry();
                let budget = Budget {
                    per_user: 3,
                    per_box: 4,
                    ..Default::default()
                };
                let (_one, _io) = resident_with_identity(&registry, "alice", Some("one"));
                let (two, _io) = resident_with_identity(&registry, "alice", Some("two"));
                registry.release(&two, 7, Disposal::SocketClosed);
                assert!(two.holders.lock().unwrap().retention.is_some());
                let key = |user: &str, name: &str| (user.to_owned(), name.to_owned());
                let accounts = registry.accounts.lock().unwrap();
                let pending = budget
                    .reserve(&accounts, key("alice", "three"), None)
                    .unwrap();
                assert!(
                    budget
                        .reserve(&accounts, key("alice", "four"), None)
                        .is_err()
                );
                let bob = budget.reserve(&accounts, key("bob", "one"), None).unwrap();
                assert!(
                    budget
                        .reserve(&accounts, key("carol", "one"), None)
                        .is_err()
                );
                drop(pending);
                assert!(
                    budget
                        .reserve(&accounts, key("alice", "three"), None)
                        .is_ok()
                );
                drop(bob);
                assert_eq!(accounts.len(), 2);
            })
            .await;
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn explicit_replacement_requires_own_retained_account_and_rechecks_live_holders() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let registry = super::super::tests::registry();
                let budget = Budget {
                    per_user: 1,
                    per_box: 2,
                    ..Default::default()
                };
                let (old, _io) = resident_with_identity(&registry, "alice", Some("old"));
                let (_bob, _io) = resident_with_identity(&registry, "bob", Some("other"));
                let key = ("alice".to_owned(), "new".to_owned());
                {
                    let accounts = registry.accounts.lock().unwrap();
                    assert!(
                        budget
                            .reserve(&accounts, key.clone(), Some(&old.name))
                            .is_err()
                    );
                }
                registry.release(&old, 7, Disposal::SocketClosed);
                let reservation = {
                    let accounts = registry.accounts.lock().unwrap();
                    assert!(budget.reserve(&accounts, key.clone(), None).is_err());
                    assert!(
                        budget
                            .reserve(&accounts, ("carol".into(), "new".into()), Some(&old.name))
                            .is_err()
                    );
                    budget
                        .reserve(&accounts, key.clone(), Some(&old.name))
                        .unwrap()
                };
                super::super::tests::hold_live(&old, 8, Arc::new(|_| true));
                assert!(
                    reservation
                        .commit_replacement(&mut registry.accounts.lock().unwrap())
                        .is_err()
                );
                assert_eq!(registry.account_count(), 2);
                drop(reservation);
                registry.release(&old, 8, Disposal::SocketClosed);
                let mut accounts = registry.accounts.lock().unwrap();
                let abandoned = budget
                    .reserve(&accounts, key.clone(), Some(&old.name))
                    .unwrap();
                drop(abandoned);
                assert!(
                    !old.holders.lock().unwrap().disposed,
                    "failed construction preserves the retained resident"
                );
                assert_eq!(accounts.len(), 2);
                let reservation = budget.reserve(&accounts, key, Some(&old.name)).unwrap();
                let removed = reservation
                    .commit_replacement(&mut accounts)
                    .unwrap()
                    .unwrap();
                assert!(Arc::ptr_eq(&old, &removed));
                assert!(old.holders.lock().unwrap().disposed);
                assert_eq!(accounts.len(), 1);
            })
            .await;
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn ordinary_eight_account_user_and_same_identity_rejoin_fit_comfortably() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let registry = super::super::tests::registry();
                let budget = Budget::default();
                let mut pending = Vec::new();
                for index in 0..8 {
                    pending.push(
                        budget
                            .reserve(
                                &registry.accounts.lock().unwrap(),
                                ("alice".into(), format!("account-{index}")),
                                None,
                            )
                            .unwrap(),
                    );
                }
                assert_eq!(pending.len(), 8);
                let (account, _io) = resident_with_identity(&registry, "bob", Some("one"));
                let one = Budget {
                    per_user: 1,
                    per_box: 1,
                    ..Default::default()
                };
                assert!(
                    one.check(
                        &registry.accounts.lock().unwrap(),
                        &("bob".into(), account.registry_name().into()),
                        None
                    )
                    .is_ok()
                );
            })
            .await;
    }
}
