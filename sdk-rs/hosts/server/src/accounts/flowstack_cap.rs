//! Caps the accounts Flowstack's users hold on this box, together, per app and per user:
//! live, parked, retained and in construction. A public-only account counts as one: for a
//! signed-in user it is an engine of its own, with its own market load and venue sockets.
//! Tealstreet's users are never counted or refused.
use super::*;
use crate::auth::{flowstack_app, is_flowstack_user};
use crate::envelope::ResidentRefusal;

type Key = (String, String);
type Pending = HashMap<Key, usize>;

pub(super) struct FlowstackCap {
    limits: crate::config::FlowstackLimits,
    /// Lock order: `accounts` before this.
    pending: Arc<Mutex<Pending>>,
    /// One clone per open Flowstack socket.
    sockets: Arc<()>,
}

impl Default for FlowstackCap {
    fn default() -> Self {
        Self::new(crate::config::FlowstackLimits::default())
    }
}

/// Holds an account's slot from its proof until it is published or dropped.
pub(super) struct Reservation {
    pending: Arc<Mutex<Pending>>,
    key: Key,
}

impl FlowstackCap {
    pub(super) fn new(limits: crate::config::FlowstackLimits) -> Self {
        Self {
            limits,
            pending: Arc::default(),
            sockets: Arc::default(),
        }
    }

    /// An account that already has a slot keeps it, so rejoins and rebuilds never fail here.
    fn check(
        &self,
        accounts: &AccountEntries,
        pending: &Pending,
        key: &Key,
    ) -> Result<(), ResidentRefusal> {
        if !is_flowstack_user(&key.0) || accounts.contains_key(key) || pending.contains_key(key) {
            return Ok(());
        }
        let building = pending.keys().filter(|key| !accounts.contains_key(*key));
        let held = accounts
            .keys()
            .chain(building)
            .filter(|held| is_flowstack_user(&held.0));
        let app = flowstack_app(&key.0);
        let (mut on_box, mut in_app, mut of_user) = (0, 0, 0);
        for (user, _) in held {
            on_box += 1;
            of_user += usize::from(*user == key.0);
            in_app += usize::from(flowstack_app(user) == app);
        }
        if of_user >= self.limits.user_share() {
            return Err(ResidentRefusal::FlowstackUser);
        }
        if in_app >= self.limits.per_app {
            return Err(ResidentRefusal::FlowstackApp);
        }
        if on_box >= self.limits.per_box {
            return Err(ResidentRefusal::FlowstackBox);
        }
        Ok(())
    }

    /// Why this user may not open an account on `venue`; Tealstreet's users may use any.
    pub(super) fn exchange_refusal(&self, user: &str, venue: &str) -> Option<String> {
        is_flowstack_user(user)
            .then(|| self.limits.exchange_refusal(venue))
            .flatten()
    }

    /// `None` for Tealstreet's users, who are outside the cap and never take the lock.
    pub(super) fn reserve(
        &self,
        accounts: &LabelState<AccountEntries>,
        key: &Key,
    ) -> Result<Option<Reservation>, ResidentRefusal> {
        if !is_flowstack_user(&key.0) {
            return Ok(None);
        }
        let accounts = accounts.lock().unwrap();
        let mut pending = self.pending.lock().unwrap();
        self.check(&accounts, &pending, key)?;
        *pending.entry(key.clone()).or_default() += 1;
        Ok(Some(Reservation {
            pending: self.pending.clone(),
            key: key.clone(),
        }))
    }

    /// A Flowstack user's place among at most `limit` sockets. `Ok(None)` for
    /// Tealstreet's users, who are outside that limit too.
    pub(super) fn open_socket(&self, user: &str, limit: usize) -> Result<Option<Arc<()>>, ()> {
        if !is_flowstack_user(user) {
            return Ok(None);
        }
        if Arc::strong_count(&self.sockets) > limit {
            return Err(());
        }
        Ok(Some(self.sockets.clone()))
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        let mut pending = self.pending.lock().unwrap();
        if let Some(count) = pending.get_mut(&self.key) {
            *count -= 1;
            if *count == 0 {
                pending.remove(&self.key);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn registry(per_box: usize, per_app: usize) -> Arc<Registry> {
        let mut registry = Registry::new(
            EngineThreads::start(1).unwrap(),
            Duration::from_millis(1),
            Duration::from_secs(60),
        )
        .with_flowstack_limits(crate::config::FlowstackLimits {
            per_box,
            per_app,
            ..Default::default()
        });
        testing::set_join_admission(&mut registry, false);
        Arc::new(registry)
    }

    fn init(name: &str) -> InitPayload {
        InitPayload {
            account_name: name.into(),
            exchange_name: "hyperliquid".into(),
            ..Default::default()
        }
    }

    async fn open(
        registry: &Arc<Registry>,
        user: &str,
        name: &str,
        holder: u64,
    ) -> Result<Arc<Account>, String> {
        registry
            .obtain(user, &init(name), true, holder, None, Arc::new(|_| true))
            .await
    }

    #[tokio::test]
    async fn a_full_box_refuses_flowstack_and_never_tealstreet() {
        let registry = registry(2, 3);
        let full = ResidentRefusal::FlowstackBox.message();
        open(&registry, "tealstreet-0", "a", 1).await.unwrap();
        let first = open(&registry, "fs:one:1", "a", 2).await.unwrap();
        open(&registry, "fs:two:1", "a", 3).await.unwrap();
        for (user, name) in [("fs:three:1", "a"), ("fs:one:1", "b")] {
            assert_eq!(open(&registry, user, name, 4).await.err().unwrap(), full);
        }
        // Its own account is not a new one, and Tealstreet is outside the cap.
        let again = open(&registry, "fs:one:1", "a", 6).await.unwrap();
        assert!(Arc::ptr_eq(&first, &again));
        for user in ["tealstreet-1", "tealstreet-2", "tealstreet-3"] {
            open(&registry, user, "a", 7).await.unwrap();
        }
        registry.dispose(&first, Disposal::SettingsChanged);
        open(&registry, "fs:three:1", "a", 8).await.unwrap();
        assert!(registry.flowstack_cap.pending.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn one_apps_users_share_its_cap_and_leave_room_for_other_apps() {
        let registry = registry(4, 2);
        open(&registry, "fs:one:1", "a", 1).await.unwrap();
        open(&registry, "fs:one:2", "a", 2).await.unwrap();
        assert_eq!(
            open(&registry, "fs:one:3", "a", 3).await.err().unwrap(),
            ResidentRefusal::FlowstackApp.message()
        );
        open(&registry, "fs:one-more:1", "a", 4).await.unwrap();
        open(&registry, "tealstreet", "a", 5).await.unwrap();
    }

    #[tokio::test]
    async fn one_visitor_cannot_take_an_apps_whole_share() {
        let limits = crate::config::FlowstackLimits::default();
        let registry = registry(limits.per_box, limits.per_app);
        let mut held = vec![];
        for name in 0..limits.per_app {
            match open(&registry, "fs:one:1", &name.to_string(), 1).await {
                Ok(account) => held.push(account),
                Err(refusal) => {
                    assert_eq!(refusal, ResidentRefusal::FlowstackUser.message())
                }
            }
        }
        assert_eq!(held.len(), limits.per_user);
        // Public-only accounts filled the share, so a private one is refused too.
        let private = InitPayload {
            exchange_name: "bybit".into(),
            key: "synthetic-key".into(),
            ..init("private")
        };
        let refusal = registry.probe_permit("fs:one:1", &private).err().unwrap();
        assert!(matches!(
            refusal.resident_limit,
            Some(ResidentRefusal::FlowstackUser)
        ));
        // Waiting frees nothing: this user has to close an account.
        assert!(!refusal.transient);
        assert!(registry.probe_permit("fs:one:2", &private).is_ok());
        open(&registry, "fs:one:2", "a", 2).await.unwrap();
        open(&registry, "fs:one:3", "a", 3).await.unwrap();
        // Rejoining keeps working at the limit, and closing one frees its slot.
        open(&registry, "fs:one:1", "0", 1).await.unwrap();
        registry.dispose(&held[0], Disposal::SettingsChanged);
        open(&registry, "fs:one:1", "again", 1).await.unwrap();
        for name in ["a", "b", "c", "d", "e", "f"] {
            open(&registry, "tealstreet", name, 4).await.unwrap();
        }
    }

    #[tokio::test]
    async fn concurrent_inits_cannot_pass_the_cap_together() {
        let registry = registry(1, 1);
        let (one, two) = tokio::join!(
            open(&registry, "fs:one:1", "a", 1),
            open(&registry, "fs:two:1", "a", 2),
        );
        assert_eq!(usize::from(one.is_ok()) + usize::from(two.is_ok()), 1);
        assert_eq!(registry.account_count(), 1);
    }

    #[tokio::test]
    async fn a_private_join_over_the_cap_is_refused_before_its_proof() {
        let registry = registry(1, 1);
        open(&registry, "fs:one:1", "a", 1).await.unwrap();
        let private = InitPayload {
            exchange_name: "bybit".into(),
            key: "synthetic-key".into(),
            ..init("b")
        };
        let refusal = registry.probe_permit("fs:two:1", &private).err().unwrap();
        assert!(refusal.transient);
        assert!(matches!(
            refusal.resident_limit,
            Some(ResidentRefusal::FlowstackBox)
        ));
        assert!(registry.probe_permit("tealstreet", &private).is_ok());
    }

    #[tokio::test]
    async fn a_proof_in_progress_already_holds_its_slot() {
        let registry = registry(1, 1);
        let private = InitPayload {
            exchange_name: "bybit".into(),
            key: "synthetic-key".into(),
            ..init("a")
        };
        let proof = registry.probe_permit("fs:one:1", &private).unwrap();
        assert!(registry.probe_permit("fs:two:1", &private).is_err());
        assert!(registry.probe_permit("tealstreet", &private).is_ok());
        drop(proof);
        assert!(registry.probe_permit("fs:two:1", &private).is_ok());
    }

    #[test]
    fn flowstack_sockets_fill_only_their_own_share() {
        let cap = FlowstackCap::default();
        let first = cap.open_socket("fs:one:1", 2).unwrap();
        let _second = cap.open_socket("fs:two:1", 2).unwrap();
        assert!(cap.open_socket("fs:one:1", 2).is_err());
        assert!(cap.open_socket("tealstreet", 2).unwrap().is_none());
        drop(first);
        assert!(cap.open_socket("fs:one:1", 2).is_ok());
    }
}
