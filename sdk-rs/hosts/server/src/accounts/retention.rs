//! Account-owned retention, independent of the socket resume grace.
use super::*;
use tokio::time::Instant;

pub(super) const DELEGATED_RETENTION: Duration = Duration::from_secs(48 * 60 * 60);

/// How a retained account ends.
pub(super) struct Ending {
    pub disposal: Disposal,
    pub reason: &'static str,
    /// What its user is told; `None` ends it in silence.
    pub told: Option<crate::host_notify::Draft>,
}

pub(super) struct Retention {
    pub(super) generation: u64,
    pub deadline: Instant,
    /// Wall-clock deadline, for host notifications only.
    deadline_ms: u64,
    proxy_expired: bool,
    pub(super) labels: std::collections::BTreeSet<String>,
    task: tokio::task::AbortHandle,
    sleep: tokio::task::AbortHandle,
    /// The server's jobs for the account at the last look.
    pub(super) jobs: Option<super::sleep::Jobs>,
}

#[cfg(test)]
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
impl Retention {
    pub(super) fn abort_cleanup_for_test(&self) {
        self.task.abort();
    }
}

impl Holders {
    pub(super) fn cancel_retention(&mut self) {
        if let Some(retention) = self.retention.take() {
            retention.task.abort();
            retention.sleep.abort();
        }
    }
}

impl Registry {
    /// Called after a real holder leaves. Only the current account can arm work.
    pub(super) fn retain_delegated(self: &Arc<Self>, account: &Arc<Account>, labels: Vec<String>) {
        let Some(resident) = &account.delegated() else {
            return;
        };
        let accounts = self.accounts.lock().unwrap();
        if !accounts
            .get(&(account.user.clone(), account.registry_name().to_owned()))
            .is_some_and(|current| Arc::ptr_eq(current, account))
        {
            return;
        }
        let mut holders = account.holders.lock().unwrap();
        // A nonfinal client still contributes its labels. Only clock creation
        // waits for the last live client; revocation lookup must not forget it.
        if !holders.disposed {
            holders.departed_labels.extend(labels.iter().cloned());
            // Parked holders will lose their label map when resume grace ends,
            // even when another admitted holder prevents the retention clock.
            let parked_labels: Vec<_> = holders
                .labels
                .iter()
                .filter(|(id, _)| holders.by_id.get(id).is_some_and(Option::is_none))
                .flat_map(|(_, labels)| labels.keys().cloned())
                .collect();
            holders.departed_labels.extend(parked_labels);
        }
        if holders.disposed
            || holders.retention.is_some()
            || holders.by_id.values().any(Option::is_some)
        {
            return;
        }
        let now = Instant::now();
        // #3424 / 8625fd869: unusable proxy authority stops and erases. AGT-37
        // (2026-11-20) made this the permanent contract; there is no renewal.
        let (deadline, proxy_expired) = if account.proxy_authority_required() {
            let maximum_ms = DELEGATED_RETENTION.as_secs() * 1000;
            let remaining_ms = account
                .token
                .0
                .read()
                .ok()
                .and_then(|current| {
                    current
                        .as_ref()
                        .map(|(_, expiry)| expiry.saturating_sub(now_ms()).min(maximum_ms))
                })
                .unwrap_or(0);
            (
                now + Duration::from_millis(remaining_ms),
                remaining_ms < maximum_ms,
            )
        } else {
            (now + DELEGATED_RETENTION, false)
        };
        let generation = self.next_id();
        resident.retain_until(deadline);
        let interval = deadline.saturating_duration_since(now);
        let deadline_ms = now_ms().saturating_add(interval.as_millis() as u64);
        // AGT-37: armed with, and aborted by, the retention task; none when off, and
        // none whose moment has already passed.
        let leads: Vec<_> = crate::host_notify::WARNING_LEADS
            .into_iter()
            .filter(|lead| self.events.is_some() && interval >= *lead)
            .collect();
        let registry = Arc::downgrade(self);
        let captured = Arc::downgrade(account);
        let task = tokio::spawn(async move {
            for lead in leads {
                tokio::time::sleep_until(deadline - lead).await;
                if let (Some(registry), Some(account)) = (registry.upgrade(), captured.upgrade()) {
                    registry.warn_delegated(&account, generation, lead);
                }
            }
            tokio::time::sleep_until(deadline).await;
            if let (Some(registry), Some(account)) = (registry.upgrade(), captured.upgrade()) {
                registry.expire_delegated(&account, generation);
            }
        });
        let sleep = tokio::spawn(Self::sleep_when_idle(
            Arc::downgrade(self),
            Arc::downgrade(account),
            generation,
        ));
        let labels = holders
            .departed_labels
            .iter()
            .cloned()
            .chain(
                holders
                    .labels
                    .values()
                    .flat_map(|labels| labels.keys().cloned()),
            )
            .chain(std::iter::once(account.name.clone()))
            .collect();
        holders.retention = Some(Retention {
            generation,
            labels,
            deadline,
            deadline_ms,
            proxy_expired,
            task: task.abort_handle(),
            sleep: sleep.abort_handle(),
            jobs: None,
        });
    }

    /// The warning re-checks the same identity and generation as expiry does.
    fn warn_delegated(&self, account: &Arc<Account>, generation: u64, lead: Duration) {
        let accounts = self.accounts.lock().unwrap();
        let key = (account.user.clone(), account.registry_name().to_owned());
        if !accounts
            .get(&key)
            .is_some_and(|current| Arc::ptr_eq(current, account))
        {
            return;
        }
        let holders = account.holders.lock().unwrap();
        let Some(retention) = holders.retention.as_ref().filter(|retention| {
            retention.generation == generation
                && !holders.disposed
                && !holders.by_id.values().any(Option::is_some)
        }) else {
            return;
        };
        let draft = crate::host_notify::shutdown_warning(
            retention.proxy_expired,
            retention.deadline_ms,
            lead,
        );
        drop(holders);
        drop(accounts);
        self.emit_event(account, draft);
    }

    fn expire_delegated(&self, account: &Arc<Account>, generation: u64) {
        self.end_retained(account, generation, |retention| {
            let told = crate::host_notify::retention_shutdown(
                retention.proxy_expired,
                retention.deadline_ms,
            );
            let (disposal, reason) = if retention.proxy_expired {
                (Disposal::ProxyTokenExpired, "proxy-token-expired")
            } else {
                (Disposal::NoClient48h, "no client for 48 h")
            };
            (Instant::now() >= retention.deadline).then_some(Ending {
                disposal,
                reason,
                told: Some(told),
            })
        });
    }

    /// Ends an account nobody holds and erases its key, unless `ending`, asked under the account
    /// locks, says no. Whoever ends one that may have work first lets that settle (`jobs`).
    pub(super) fn end_retained(
        &self,
        account: &Arc<Account>,
        generation: u64,
        ending: impl FnOnce(&Retention) -> Option<Ending>,
    ) -> bool {
        // Map identity, account incarnation, timer generation and live admission
        // are checked under the same locks before any disposal can be attributed.
        let mut accounts = self.accounts.lock().unwrap();
        let key = (account.user.clone(), account.registry_name().to_owned());
        if !accounts
            .get(&key)
            .is_some_and(|current| Arc::ptr_eq(current, account))
        {
            return false;
        }
        let mut holders = account.holders.lock().unwrap();
        if holders.disposed || holders.by_id.values().any(Option::is_some) {
            return false;
        }
        let Some(Ending {
            disposal,
            reason,
            told,
        }) = (holders.retention.as_ref())
            .filter(|retention| retention.generation == generation)
            .and_then(ending)
        else {
            return false;
        };
        holders.disposed = true;
        if let Some(retention) = holders.retention.take()
            && disposal == Disposal::Asleep
        {
            // Its clock would otherwise wait out the 48 hours; this runs in the other task.
            retention.task.abort();
        }
        if let Some(resident) = &account.delegated() {
            resident.revoke();
        }
        accounts.remove(&key);
        drop(holders);
        drop(accounts);
        let stopped = if let Some(told) = told {
            self.emit_event(account, told);
            self.keep_notice(account, "delegated-retention")
        } else {
            // It had nothing to stop, so the next client has nothing to hear.
            Box::new(|_| ())
        };
        self.dispose_for(account, disposal, reason, Some(stopped));
        true
    }
}
