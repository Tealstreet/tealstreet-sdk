//! Checks once, in the background, that the signer belongs to the saved main wallet. Only a certain
//! no holds the account's writes.
use super::*;
use crate::account::{Account, Request, backoff_ms};

const TRIES: u32 = 4;

#[derive(Default)]
pub(crate) enum Owner {
    #[default]
    Unchecked,
    Asking,
    Retry(TimerId),
    /// They are the same, or no answer proves that they differ.
    Settled,
    /// This signer does not belong to the main wallet.
    Other {
        signer: String,
    },
}

fn is_address(text: &str) -> bool {
    (text.strip_prefix("0x"))
        .is_some_and(|hex| hex.len() == 40 && hex.bytes().all(|b| b.is_ascii_hexdigit()))
}

/// The account that owns `signer`; `None` where the answer names none.
fn owner_of(raw: &str, signer: &str) -> Option<String> {
    let role = serde_json::from_str::<Role>(raw).ok()?;
    match role.role.as_ref() {
        "user" => Some(signer.to_owned()),
        "agent" => role.data.user.map(|user| user.into_owned()),
        _ => None,
    }
    .filter(|owner| is_address(owner))
}

impl Account {
    fn owner_settled(&mut self) {
        self.owner = Owner::Settled;
    }
}

impl Hyperliquid {
    /// The signer and the main wallet, where a write names neither vault nor sub-account.
    fn signer_and_wallet(&self) -> Option<(String, String)> {
        let vault = self.options.vault.as_deref();
        if self.options.public_data_only || vault.is_some_and(|vault| !vault.is_empty()) {
            return None;
        }
        let wallet = self.options.application_id.clone()?;
        Some((self.sealed_agent()?, wallet)).filter(|(_, wallet)| is_address(wallet))
    }
    pub(crate) fn check_owner(&mut self, cx: &mut Cx<'_, Pending>) {
        if !matches!(self.account.owner, Owner::Unchecked) {
            return;
        }
        let Some((signer, wallet)) = self.signer_and_wallet() else {
            return;
        };
        if signer.eq_ignore_ascii_case(&wallet) {
            self.account.owner_settled();
            return;
        }
        self.account.owner_tries += 1;
        self.account.owner = Owner::Asking;
        self.read_owner(cx, "userRole", &signer, Request::Owner);
    }
    fn read_owner(&mut self, cx: &mut Cx<'_, Pending>, kind: &str, user: &str, request: Request) {
        #[derive(Serialize)]
        struct Read<'a> {
            r#type: &'a str,
            user: &'a str,
        }
        let body = serde_json::to_string(&Read { r#type: kind, user }).unwrap();
        self.read_body(cx, body, request);
    }
    pub(crate) fn owner_answered(&mut self, cx: &mut Cx<'_, Pending>, raw: &str) {
        let Some((signer, wallet)) = self.signer_and_wallet() else {
            return self.account.owner_settled();
        };
        match owner_of(raw, &signer) {
            // A multi-signature account reads as an ordinary one, so it is asked for by name.
            Some(owner) if !owner.eq_ignore_ascii_case(&wallet) => {
                self.read_owner(cx, "userToMultiSigSigners", &wallet, Request::OwnerShared);
            }
            _ => self.account.owner_settled(),
        }
    }
    pub(crate) fn shared_wallet_answered(&mut self, cx: &mut Cx<'_, Pending>, raw: &str) {
        let (Some((signer, _)), "null") = (self.signer_and_wallet(), raw.trim()) else {
            return self.account.owner_settled();
        };
        self.account.owner = Owner::Other { signer };
        self.report_setup_problem(cx);
    }
    pub(crate) fn owner_failed(&mut self, cx: &mut Cx<'_, Pending>) {
        self.account.owner = if self.account.owner_tries < TRIES {
            Owner::Retry(cx.set_timer(backoff_ms(self.account.owner_tries)))
        } else {
            Owner::Settled
        };
    }
    pub(crate) fn owner_timer(&mut self, cx: &mut Cx<'_, Pending>, timer: TimerId) {
        if matches!(self.account.owner, Owner::Retry(own) if own == timer) {
            self.account.owner = Owner::Unchecked;
            self.check_owner(cx);
        }
    }
    /// A signer that was replaced since is not the one that was asked about.
    pub(crate) fn signer_is_foreign(&self) -> bool {
        matches!(&self.account.owner, Owner::Other { signer }
            if self.signer_and_wallet().is_some_and(|(own, _)| own == *signer))
    }
}
