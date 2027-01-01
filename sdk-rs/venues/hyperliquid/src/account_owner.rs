//! Checks in the background that the signer belongs to the saved main wallet. Only a certain no holds
//! the account's writes, and a write it refuses has it asked again.
use super::*;
use crate::account::{Account, Request, backoff_ms};
use safe_cex_engine::{Level, log::code};

const TRIES: u32 = 4;
/// A refused write asks again at most this often.
const ASK_AGAIN_MS: f64 = 10_000.;
/// Orders sent before the answer that are named one by one, each coin and side once.
const MOST_NAMED: usize = 20;

fn sent_before_check(symbol: &str, side: OrderSide) -> String {
    let side = if side == OrderSide::Buy {
        "buy"
    } else {
        "sell"
    };
    format!(
        "Your {symbol} {side} order was sent before the check of your API wallet finished. It may still be open or filled on the account that wallet belongs to. Check your orders and positions there."
    )
}

#[derive(Default)]
pub(crate) enum Owner {
    #[default]
    Unchecked,
    Asking,
    Retry(TimerId),
    /// They are the same, or no answer proves that they differ.
    Settled,
    /// The signer does not belong to the main wallet.
    Other,
}

fn is_address(text: &str) -> bool {
    (text.strip_prefix("0x"))
        .is_some_and(|hex| hex.len() == 40 && hex.bytes().all(|b| b.is_ascii_hexdigit()))
}

enum Answer {
    /// The account that owns the signer.
    Owner(String),
    /// No key Hyperliquid knows: it refuses such a write itself.
    Missing,
    Unclear,
}

fn owner_of(raw: &str, signer: &str) -> Answer {
    let Ok(role) = serde_json::from_str::<Role>(raw) else {
        return Answer::Unclear;
    };
    match role.role.as_ref() {
        "user" => Some(signer.to_owned()),
        "agent" => role.data.user.map(|user| user.into_owned()),
        "missing" => return Answer::Missing,
        _ => None,
    }
    .filter(|owner| is_address(owner))
    .map_or(Answer::Unclear, Answer::Owner)
}

/// Whether the answer names the signers of a multi-signature account.
fn names_signers(raw: &str) -> bool {
    #[derive(serde::Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Shared {
        authorized_users: Vec<String>,
    }
    serde_json::from_str::<Shared>(raw).is_ok_and(|shared| {
        !shared.authorized_users.is_empty()
            && shared.authorized_users.iter().all(|user| is_address(user))
    })
}

impl Account {
    fn owner_settled(&mut self) {
        self.owner = Owner::Settled;
        self.owner_again = false;
        self.sent_unchecked = Vec::new();
    }
    /// Holds nothing before the first certain answer, and lifts nothing after a mismatch: the next
    /// refused write asks again.
    fn owner_unclear(&mut self) {
        if !std::mem::take(&mut self.owner_again) {
            self.owner_settled();
        }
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
        if matches!(self.account.owner, Owner::Unchecked) {
            self.ask_owner(cx);
        }
    }
    fn ask_owner(&mut self, cx: &mut Cx<'_, Pending>) {
        let Some((signer, wallet)) = self.signer_and_wallet() else {
            return;
        };
        if signer.eq_ignore_ascii_case(&wallet) {
            self.account.owner_settled();
            return;
        }
        if !self.account.owner_again {
            self.account.owner = Owner::Asking;
        }
        self.account.owner_tries += 1;
        self.account.owner_asked_at = cx.now;
        self.read_owner(cx, "userRole", &signer, Request::Owner);
    }
    /// The signer's owner can change on the exchange, so a write that is refused for it has it asked
    /// again. That write is over; the next one goes by the new answer.
    pub(crate) fn recheck_owner(&mut self, cx: &mut Cx<'_, Pending>) {
        if self.signer_is_foreign()
            && !self.account.owner_again
            && cx.now >= self.account.owner_asked_at + ASK_AGAIN_MS
        {
            self.account.owner_again = true;
            self.ask_owner(cx);
        }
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
            return self.account.owner_unclear();
        };
        match owner_of(raw, &signer) {
            // A multi-signature account reads as an ordinary one, so it is asked for by name.
            Answer::Owner(owner) if !owner.eq_ignore_ascii_case(&wallet) => {
                self.read_owner(cx, "userToMultiSigSigners", &wallet, Request::OwnerShared);
            }
            Answer::Owner(_) | Answer::Missing => self.account.owner_settled(),
            Answer::Unclear => self.account.owner_unclear(),
        }
    }
    pub(crate) fn shared_wallet_answered(&mut self, cx: &mut Cx<'_, Pending>, raw: &str) {
        if names_signers(raw) {
            return self.account.owner_settled();
        }
        if raw.trim() != "null" {
            return self.account.owner_unclear();
        }
        self.account.owner = Owner::Other;
        // The refusal that asked again has said it.
        if std::mem::take(&mut self.account.owner_again) {
            return;
        }
        // A page beside the engine that reads the account says it too: its host shows one text once.
        self.account.setup_problem_told = true;
        cx.notice(Level::Error, code::CONFIG_INVALID, WRONG_MAIN_WALLET);
        for (symbol, side) in std::mem::take(&mut self.account.sent_unchecked) {
            cx.notice(
                Level::Error,
                code::ORDER_SENT_UNCHECKED,
                sent_before_check(&symbol, side),
            );
        }
    }
    /// Remembers an order that leaves before the answer, so that it can be named afterwards.
    pub(crate) fn note_unchecked_order(&mut self, order: &Order) {
        let open = matches!(
            self.account.owner,
            Owner::Unchecked | Owner::Asking | Owner::Retry(_)
        );
        // A leg goes with its entry, which is named.
        if !open || order.parent_id.is_some() || self.signer_and_wallet().is_none() {
            return;
        }
        let sent = (order.symbol.clone(), order.side);
        let noted = &mut self.account.sent_unchecked;
        if noted.len() < MOST_NAMED && !noted.contains(&sent) {
            noted.push(sent);
        }
    }
    pub(crate) fn owner_failed(&mut self, cx: &mut Cx<'_, Pending>) {
        // Without an answer the last one stands, and the next refused write asks again.
        if std::mem::take(&mut self.account.owner_again) {
            return;
        }
        self.account.owner = if self.account.owner_tries < TRIES {
            Owner::Retry(cx.set_timer(backoff_ms(self.account.owner_tries)))
        } else {
            self.account.sent_unchecked = Vec::new();
            Owner::Settled
        };
    }
    pub(crate) fn owner_timer(&mut self, cx: &mut Cx<'_, Pending>, timer: TimerId) {
        if matches!(self.account.owner, Owner::Retry(own) if own == timer) {
            self.account.owner = Owner::Unchecked;
            self.check_owner(cx);
        }
    }
    /// Another signer or main wallet comes with another engine, so the answer stays this one's.
    pub(crate) fn signer_is_foreign(&self) -> bool {
        matches!(self.account.owner, Owner::Other)
    }
}
