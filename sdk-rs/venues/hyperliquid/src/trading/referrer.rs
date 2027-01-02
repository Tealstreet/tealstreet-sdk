//! Tealstreet's Hyperliquid referral code, set once on an account that has none.
//! It is a signed write no user asked for, so it goes out only when the bootstrap
//! `referral` read proved there is no referrer and trading has been quiet, and no
//! outcome of it is reported: no rejection report, Unknown-outcome event or Warn log.
use super::custody::{WALLET_MISSING, refusal};
use super::{ApprovalRead, Hyperliquid, Job, Pending, Step};
use safe_cex_engine::log::code;
use safe_cex_engine::{CommandId, Cx, ErrorKind, Level, Outcome, VenueError};
use std::collections::VecDeque;

/// The code `teal.link/hyperliquid` joins (`app.hyperliquid.xyz/join/TEALSTREET`).
pub(super) const CODE: &str = "TEALSTREET";
pub(super) const ALREADY_SET: &str = "Referrer already set";
pub(super) const NOT_REGISTERED: &str = "Referral code not registered";
/// How long the trade queue must have been idle, and the read settled, before sending.
pub(super) const QUIET_MS: f64 = 5_000.0;
/// The write's own bound: a user write arriving while it is out waits at most this
/// (plus the domain's 334 ms write gap). Every outcome is silent and never resent,
/// so a timeout costs only this engine's one try.
pub(super) const TIMEOUT_MS: u32 = 2_000;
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

/// What the bootstrap `referral` read proved about the master account.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) enum Referral {
    /// Not answered yet.
    #[default]
    Unread,
    /// Bootstrap reached the read while this engine could not set the code (a COSIGNED
    /// signer, say); it is read on the first ask once the engine signs for itself.
    Deferred,
    /// An ask found the engine now signs for itself; read at the end of that turn.
    Wanted,
    Referred,
    /// `referredBy` is present and `null`, as read at this engine time.
    Unreferred {
        at: f64,
    },
    /// Failed, timed out, partial or unparsable: never a reason to send.
    Unknown,
}

impl Referral {
    /// Only an object whose `referredBy` key is present and `null` proves there is none.
    pub(crate) fn answered(raw: &str, now: f64) -> Self {
        #[derive(serde::Deserialize)]
        struct Record<'a> {
            #[serde(rename = "referredBy", borrow)]
            referred_by: &'a serde_json::value::RawValue,
        }
        let record = raw
            .trim_start()
            .starts_with('{')
            .then(|| serde_json::from_str::<Record<'_>>(raw).ok())
            .flatten();
        match record.as_ref().map(|record| record.referred_by.get()) {
            Some("null") => Self::Unreferred { at: now },
            Some(value) if value.starts_with('{') => Self::Referred,
            _ => Self::Unknown,
        }
    }
}

impl Hyperliquid {
    /// The configured address the referral read proves, when this engine may set one: a
    /// private mainnet perps account trading as itself, not a vault or a sub-account.
    /// `setReferrer` acts on the signer's master account; if that is another account that
    /// already has a referrer, the venue refuses it and nothing is overwritten.
    pub(crate) fn referrer_master(&self) -> Option<&str> {
        (!self.spot
            && !self.options.public_data_only
            && !self.options.testnet
            && !self.account.sub_account
            && self.options.vault.as_deref().is_none_or(str::is_empty))
        .then_some(())?;
        self.options
            .application_id
            .as_deref()
            .filter(|master| !master.is_empty())
    }

    /// This engine may set the code itself: a master account of ours that it signs
    /// for with its own key. A device-fulfilled signer (COSIGNED, a browser
    /// `remoteSigner`) is never asked, on every host, since only this gate is shared.
    pub(crate) fn referrer_eligible(&self, cx: &Cx<'_, Pending>) -> bool {
        !cx.frame_fed() && cx.signs_locally() && self.referrer_master().is_some()
    }

    /// `ensureReferrer`: `"set"` once Hyperliquid accepts the code; `"alreadySet"`;
    /// `"skipped"` when it is not this engine's to set, was already sent, or the read
    /// proved nothing; `"pending"` while the read is out or trading is not yet quiet,
    /// which hosts answer by asking again later.
    pub(crate) fn ensure_referrer(&mut self, cx: &mut Cx<'_, Pending>, command: CommandId) {
        let answer = if !self.referrer_eligible(cx) {
            "\"skipped\""
        } else {
            match self.account.referral {
                Referral::Referred => "\"alreadySet\"",
                _ if self.account.referrer_sent => "\"skipped\"",
                Referral::Unknown => "\"skipped\"",
                Referral::Unread => "\"pending\"",
                // A COSIGNED account switched in place to DELEGATED: read now, under the
                // same admission as bootstrap, and answer once it has landed.
                // Read once this command has answered, outside it (`referrer_sealed`).
                Referral::Deferred => {
                    self.account.referral = Referral::Wanted;
                    "\"pending\""
                }
                Referral::Wanted => "\"pending\"",
                Referral::Unreferred { at } if !self.trading_quiet(cx.now, at) => "\"pending\"",
                Referral::Unreferred { .. } => return self.send_referrer(cx, command),
            }
        };
        let _ = cx.done_local_setting(answer.into(), |_| {});
    }

    /// Nothing queued or in flight, and none for `QUIET_MS`: a user write never waits behind it.
    fn trading_quiet(&self, now: f64, read_at: f64) -> bool {
        self.trading.active.is_none()
            && self.trading.beside.is_empty()
            && self.trading.setting.is_none()
            && self.trading.queue.is_empty()
            && !self.trading.inflight
            && now - self.trading.last_write.max(read_at) >= QUIET_MS
    }

    fn send_referrer(&mut self, cx: &mut Cx<'_, Pending>, command: CommandId) {
        self.account.referrer_sent = true;
        cx.background_write(command);
        self.enqueue_trade(
            cx,
            Job {
                custody: None,
                command,
                steps: VecDeque::from([Step::SetReferrer]),
                ids: vec![],
                write: None,
                journal: Default::default(),
                replacement: None,
                amend_source: None,
                amend_target: None,
                amend_filled: false,
                cancel_missed: false,
                cancel_by_cloid: false,
                gone: None,
                setting_read: None,
                listed_only: false,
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
                linked_leg: false,
                entry_link: None,
                leg_reads: None,
                stop_move: None,
                cover: None,
                fills: None,
                batch: None,
                grid: false,
                asked_at: cx.now,
                result: Some("set"),
            },
        );
    }

    /// Engine-owned follow-up outside any command: a read an ask wanted, and the log
    /// of a write the engine sealed on retirement, which has no Cx of its own.
    pub(crate) fn referrer_sealed(&mut self, cx: &mut Cx<'_, Pending>) {
        // A write the engine retired itself still ends trading now: the quiet window restarts.
        if std::mem::take(&mut self.trading.retired_unstamped) {
            self.trading.last_write = cx.now;
        }
        if self.account.referral == Referral::Wanted && self.referrer_eligible(cx) {
            self.account.referral = Referral::Unread;
            self.read_referral(cx);
        }
        if std::mem::take(&mut self.account.referrer_sealed) && !self.account.referrer_logged {
            let error = VenueError::new("the exchange reply did not prove the outcome");
            self.referrer_answered(cx, &Err(error));
        }
    }

    /// Records the venue's answer, at Info: each path runs at most once per engine
    /// (`referrer_sent`), so a log line cannot repeat, and none reaches the user.
    pub(super) fn referrer_answered(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        outcome: &Result<(), VenueError>,
    ) {
        self.account.referrer_logged = true;
        let refused = match outcome {
            Ok(()) => {
                self.account.referral = Referral::Referred;
                cx.event(
                    Level::Info,
                    code::REFERRER_SET,
                    "Hyperliquid referral code set",
                    vec![],
                );
                return;
            }
            Err(error) if error.outcome == Some(Outcome::Rejected) => {
                error.venue_message.as_deref()
            }
            Err(_) => None,
        };
        let why = match refused {
            Some(ALREADY_SET) => {
                self.account.referral = Referral::Referred;
                return;
            }
            Some(reason)
                if reason.starts_with("User or API Wallet")
                    && reason.ends_with("does not exist.") =>
            {
                "the wallet has no Hyperliquid account yet"
            }
            // Any proven refusal, listed or not: an unlisted one must stay visible.
            Some(reason) => reason,
            None => {
                let error = outcome.as_ref().err();
                let message = error.map_or("", |error| &error.message);
                let state = if error.and_then(|error| error.outcome) == Some(Outcome::NotSent) {
                    "not sent"
                } else {
                    "not confirmed"
                };
                cx.event(
                    Level::Info,
                    code::REFERRER_UNCONFIRMED,
                    format!("Hyperliquid referral code {state}: {message}"),
                    vec![],
                );
                return;
            }
        };
        cx.event(
            Level::Info,
            code::REFERRER_UNSET,
            format!("Hyperliquid referral code not set: {why}"),
            vec![],
        );
    }
}
