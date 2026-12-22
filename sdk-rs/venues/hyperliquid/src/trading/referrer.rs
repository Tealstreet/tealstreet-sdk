//! Tealstreet's Hyperliquid referral code, set once on an account that has none.
//! Hyperliquid refuses a second `setReferrer` itself ("Referrer already set"), so
//! the bootstrap `referral` read only saves a signature; it never decides alone.
use super::custody::{WALLET_MISSING, refusal};
use super::{ApprovalRead, Hyperliquid, Job, Pending, Step};
use safe_cex_engine::log::code;
use safe_cex_engine::{CommandId, Cx, ErrorKind, Level, VenueError};
use std::collections::VecDeque;

/// The code `teal.link/hyperliquid` joins (`app.hyperliquid.xyz/join/TEALSTREET`).
pub(super) const CODE: &str = "TEALSTREET";
pub(super) const ALREADY_SET: &str = "Referrer already set";
const NOT_REGISTERED: &str = "Referral code not registered";
/// Hyperliquid's proven `setReferrer` refusals (mainnet, 2026-12-22). A wallet it does
/// not know is a refusal here, not a bad key: it has simply never deposited.
pub(super) const REFUSALS: safe_cex_engine::classify::CodeTable =
    safe_cex_engine::classify::CodeTable {
        rows: &[
            refusal(ALREADY_SET, ErrorKind::Rejected),
            refusal(NOT_REGISTERED, ErrorKind::Rejected),
            refusal(WALLET_MISSING, ErrorKind::Rejected),
        ],
        success: &[],
        unlisted: safe_cex_engine::classify::Verdict::Unknown(None),
        status: &[],
    };

impl Hyperliquid {
    /// The master address a referral belongs to, when this engine may set one:
    /// a private mainnet account trading as itself, not a vault.
    pub(crate) fn referrer_master(&self) -> Option<&str> {
        (!self.options.public_data_only
            && !self.options.testnet
            && self.options.vault.as_deref().is_none_or(str::is_empty))
        .then_some(())?;
        self.options
            .application_id
            .as_deref()
            .filter(|master| !master.is_empty())
    }

    /// `ensureReferrer`: answers `"set"`, `"alreadySet"` or `"skipped"`; a venue
    /// refusal fails the command and is logged once at Info.
    pub(crate) fn ensure_referrer(&mut self, cx: &mut Cx<'_, Pending>, command: CommandId) {
        if cx.frame_fed() || self.referrer_master().is_none() {
            cx.done(command, "\"skipped\"".into());
            return;
        }
        if self.account.referred == Some(true) {
            cx.done(command, "\"alreadySet\"".into());
            return;
        }
        if self.account.referrer_sent {
            cx.done(command, "\"skipped\"".into());
            return;
        }
        self.account.referrer_sent = true;
        self.enqueue_trade(
            cx,
            Job {
                custody: None,
                command,
                steps: VecDeque::from([Step::SetReferrer]),
                ids: vec![],
                journal: Default::default(),
                replacement: None,
                amend_source: None,
                amend_target: None,
                amend_filled: false,
                cancel_missed: false,
                amend_total: None,
                amend_read: false,
                amend_quote_read: false,
                amend_quote: None,
                amend_mark_read: false,
                amend_deadline: None,
                builder_read: ApprovalRead::NotAsked,
                effective: false,
                replacing_stop: None,
                replacing_order: None,
                stop_note: None,
                protection: None,
                linked_entry: false,
                entry_link: None,
                batch: None,
                result: Some("set"),
            },
        );
    }

    /// Records the venue's answer. A wallet Hyperliquid does not know yet (no
    /// deposit) is tried again on a later account start, never by this engine.
    pub(super) fn referrer_answered(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        outcome: &Result<(), VenueError>,
    ) {
        let reason = match outcome {
            Ok(()) => {
                self.account.referred = Some(true);
                return;
            }
            Err(error) => error.venue_message.as_deref().unwrap_or(&error.message),
        };
        if reason == ALREADY_SET {
            self.account.referred = Some(true);
            return;
        }
        let why = if reason.ends_with("does not exist.") {
            "the wallet has no Hyperliquid account yet"
        } else {
            reason
        };
        cx.event(
            Level::Info,
            code::REFERRER_UNSET,
            format!("Hyperliquid referral code not set: {why}"),
            vec![],
        );
    }
}
