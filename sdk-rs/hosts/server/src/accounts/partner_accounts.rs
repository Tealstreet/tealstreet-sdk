//! Which Hyperliquid accounts each partner session has open, for the router's heartbeat reply.
//! Observation only: nothing on a session or trading path waits for it or reads it.
//! Contract: `DESIGN.md` "Open addresses of partner sessions".
use super::*;
use std::future::Future;
use std::pin::Pin;
use tokio::time::Instant;

/// Addresses one heartbeat reply may carry.
pub const MAX_PER_REPLY: usize = 8;
/// A closed account is still reported this long, so a visit shorter than a heartbeat is not missed.
const REPORT_AFTER_CLOSE: Duration = Duration::from_secs(60);
const LOAD_POLL: Duration = Duration::from_secs(1);
const FIRST_RETRY: Duration = Duration::from_secs(15);
const LAST_RETRY: Duration = Duration::from_secs(5 * 60);
/// One read at a time, this far apart: they share the box's request weight with trading reads.
const READ_SPACING: Duration = Duration::from_secs(10);
const READ_TIMEOUT: Duration = Duration::from_secs(10);
const READ_MAX: usize = 4096;
const CONFIRMED_FOR: Duration = Duration::from_secs(60 * 60);
const MAX_CONFIRMED: usize = 1024;

/// What Hyperliquid's `userRole` says an address is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Role {
    User,
    Agent {
        user: String,
    },
    SubAccount {
        master: String,
    },
    Vault,
    /// Unknown to Hyperliquid, for now: a new key may be approved later.
    Missing,
}

/// Reads an address's role; `None` when there was no usable answer.
pub type RoleRead =
    Arc<dyn Fn(String) -> Pin<Box<dyn Future<Output = Option<Role>> + Send>> + Send + Sync>;

#[derive(Clone, Debug, PartialEq, Eq)]
enum Finding {
    Confirmed(String),
    NotTheirs,
    Unanswered,
}

/// The addresses an init names, normalized.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct Claim {
    signer: String,
    /// The main account address when the init has one, else its `key`, as the engine reads it.
    account: String,
    vault: Option<String>,
}

impl Claim {
    /// `None` for an account that is never reported.
    fn of(user: &str, init: &InitPayload, public_only: bool) -> Option<Self> {
        if public_only
            || !crate::auth::is_flowstack_user(user)
            || !matches!(
                init.exchange_name.as_str(),
                "hyperliquid" | "hyperliquidspot"
            )
            || init.testnet == Some(true)
        {
            return None;
        }
        let address = |text: &str| identity::address(Some(&identity::prefixed(text))).ok();
        let main = init.application_id.as_deref().filter(|id| !id.is_empty());
        Some(Self {
            signer: address(init.hyperliquid_signer_address.as_deref()?)?,
            account: address(main.unwrap_or(&init.key))?,
            vault: match init.vault.as_deref().filter(|vault| !vault.is_empty()) {
                Some(vault) => Some(address(vault)?),
                None => None,
            },
        })
    }

    /// The account this session trades, once Hyperliquid ties the proven signing key to it.
    async fn check(&self, read: &RoleRead) -> Finding {
        let owner = match read(self.signer.clone()).await {
            Some(Role::User) => self.signer.clone(),
            Some(Role::Agent { user }) => user,
            Some(Role::Missing) | None => return Finding::Unanswered,
            Some(Role::SubAccount { .. } | Role::Vault) => return Finding::NotTheirs,
        };
        let named = self.vault.as_ref().unwrap_or(&self.account);
        if *named == owner || (self.vault.is_none() && self.account == self.signer) {
            return Finding::Confirmed(owner);
        }
        match read(named.clone()).await {
            // Without a `vault` the engine reads and trades the sub-account's master.
            Some(Role::SubAccount { master }) if master == owner => {
                Finding::Confirmed(match &self.vault {
                    Some(sub_account) => sub_account.clone(),
                    None => owner,
                })
            }
            Some(_) => Finding::NotTheirs,
            None => Finding::Unanswered,
        }
    }
}

struct Open {
    user: String,
    address: String,
    account: std::sync::Weak<Account>,
    last_open: Instant,
}

fn live(account: &std::sync::Weak<Account>) -> Option<Arc<Account>> {
    account
        .upgrade()
        .filter(|account| account.handle.disposal_cause().is_none())
}

impl Open {
    fn reported(&mut self, now: Instant) -> bool {
        if live(&self.account).is_some() {
            self.last_open = now;
        }
        now.duration_since(self.last_open) <= REPORT_AFTER_CLOSE
    }
}

#[derive(Default)]
struct Book {
    open: Vec<Open>,
    confirmed: HashMap<Claim, (String, Instant)>,
}

/// Only confirmed accounts are kept, so the accounts limit for partner sessions bounds `open`.
#[derive(Clone, Default)]
pub struct PartnerAccounts {
    read: Option<RoleRead>,
    book: Arc<Mutex<Book>>,
}

impl PartnerAccounts {
    pub fn new(read: RoleRead) -> Self {
        Self {
            read: Some(read),
            book: Arc::default(),
        }
    }

    /// The addresses `user` has open here, or closed within [`REPORT_AFTER_CLOSE`].
    pub fn open(&self, user: &str) -> Vec<String> {
        let now = Instant::now();
        let mut book = self.book.lock().unwrap();
        book.open.retain_mut(|open| open.reported(now));
        let addresses: std::collections::BTreeSet<_> = book
            .open
            .iter()
            .filter(|open| open.user == user)
            .map(|open| open.address.clone())
            .collect();
        addresses.into_iter().take(MAX_PER_REPLY).collect()
    }

    #[cfg(test)]
    pub(crate) fn report_for_test(&self, user: &str, address: &str) {
        self.book.lock().unwrap().open.push(Open {
            user: user.into(),
            address: address.into(),
            account: std::sync::Weak::new(),
            last_open: Instant::now(),
        });
    }

    /// Checks a newly published account in its own task and holds it only weakly.
    pub(super) fn watch(&self, account: &Arc<Account>, init: &InitPayload) {
        let Some(read) = self.read.clone() else {
            return;
        };
        let Some(claim) = Claim::of(&account.user, init, account.is_public()) else {
            return;
        };
        let user = account.user.clone();
        let account = Arc::downgrade(account);
        tokio::spawn(self.clone().confirm(user, account, claim, read));
    }

    async fn confirm(
        self,
        user: String,
        account: std::sync::Weak<Account>,
        claim: Claim,
        read: RoleRead,
    ) {
        loop {
            let Some(handle) = live(&account).map(|account| account.handle.clone()) else {
                return;
            };
            let loaded = handle.read(|store| store.loaded()).await;
            if loaded.is_some_and(|loaded| loaded.orders && loaded.positions) {
                break;
            }
            drop(handle);
            tokio::time::sleep(LOAD_POLL).await;
        }
        let mut last_open = Instant::now();
        let mut retry = FIRST_RETRY;
        let address = loop {
            let finding = match self.recall(&claim) {
                Some(address) => Finding::Confirmed(address),
                None => claim.check(&read).await,
            };
            if live(&account).is_some() {
                last_open = Instant::now();
            }
            match finding {
                Finding::Confirmed(address) => break address,
                Finding::NotTheirs => return,
                Finding::Unanswered if last_open.elapsed() > REPORT_AFTER_CLOSE => return,
                Finding::Unanswered => tokio::time::sleep(retry).await,
            }
            retry = (retry * 2).min(LAST_RETRY);
        };
        let now = Instant::now();
        let mut book = self.book.lock().unwrap();
        book.confirmed
            .retain(|_, (_, at)| now.duration_since(*at) < CONFIRMED_FOR);
        if book.confirmed.len() < MAX_CONFIRMED {
            book.confirmed
                .entry(claim)
                .or_insert_with(|| (address.clone(), now));
        }
        book.open.retain_mut(|open| open.reported(now));
        book.open.push(Open {
            user,
            address,
            account,
            last_open,
        });
    }

    fn recall(&self, claim: &Claim) -> Option<String> {
        let book = self.book.lock().unwrap();
        let (address, at) = book.confirmed.get(claim)?;
        (at.elapsed() < CONFIRMED_FOR).then(|| address.clone())
    }
}

/// Reads one `userRole` answer; anything unexpected is no answer.
fn parse_role(body: &[u8]) -> Option<Role> {
    #[derive(serde::Deserialize)]
    struct Answer {
        role: String,
        #[serde(default)]
        data: Data,
    }
    #[derive(Default, serde::Deserialize)]
    struct Data {
        user: Option<String>,
        master: Option<String>,
    }
    let answer: Answer = serde_json::from_slice(body).ok()?;
    let address = |text: Option<String>| identity::address(text.as_deref()).ok();
    Some(match answer.role.as_str() {
        "user" => Role::User,
        "agent" => Role::Agent {
            user: address(answer.data.user)?,
        },
        "subAccount" => Role::SubAccount {
            master: address(answer.data.master)?,
        },
        "vault" => Role::Vault,
        "missing" => Role::Missing,
        _ => return None,
    })
}

/// Hyperliquid's public `userRole` read, on its own client and spaced across the whole box.
pub fn hyperliquid_roles() -> Result<RoleRead, String> {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let client = reqwest::Client::builder()
        .https_only(true)
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(READ_TIMEOUT)
        .build()
        .map_err(|_| "the partner account check has no HTTP client".to_owned())?;
    Ok(spaced(Arc::new(move |address| {
        let request = client
            .post("https://api.hyperliquid.xyz/info")
            .header("Content-Type", "application/json")
            .body(json!({"type": "userRole", "user": address}).to_string());
        Box::pin(async move {
            let mut response = request.send().await.ok()?;
            if response.status().as_u16() != 200 {
                return None;
            }
            let mut body = Vec::new();
            while let Some(chunk) = response.chunk().await.ok()? {
                if body.len() + chunk.len() > READ_MAX {
                    return None;
                }
                body.extend_from_slice(&chunk);
            }
            parse_role(&body)
        })
    })))
}

fn spaced(read: RoleRead) -> RoleRead {
    let next = Arc::new(tokio::sync::Mutex::new(None::<Instant>));
    Arc::new(move |address| {
        let (read, next) = (read.clone(), next.clone());
        Box::pin(async move {
            let mut next = next.lock().await;
            if let Some(at) = *next {
                tokio::time::sleep_until(at).await;
            }
            *next = Some(Instant::now() + READ_SPACING);
            read(address).await
        })
    })
}

#[cfg(test)]
#[path = "partner_accounts_tests.rs"]
mod tests;
