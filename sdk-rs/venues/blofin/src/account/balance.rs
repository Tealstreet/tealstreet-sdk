//! BloFin keeps USDT and USDC in two separate accounts, each with its own read and
//! stream. A unified account has one, and reports all of it as the futures account.
use super::{clean, key_rejection};
use crate::round_usd;
use crate::wire::{Data, Envelope};
use safe_cex_engine::model::{Balance, CurrencyBalance};
use safe_cex_engine::{Cx, Response};
use serde::Deserialize;

const CURRENCIES: [&str; 2] = ["USDT", "USDC"];
pub(super) const USDT: usize = 0;
pub(super) const USDC: usize = 1;
/// Misses (of the account level or of USDC) before a USDC account never read stops holding
/// back the rest, as on Phemex.
const UNREAD_MISSES: u32 = 3;
/// A successful USDC read is repeated this often; a failed one at the next account poll.
pub(super) const USDC_POLL_MS: f64 = 30_000.0;

/// Margin in use and unrealized PnL, per account, by the coin the position is margined in.
#[derive(Clone, Copy, Default)]
pub struct Margin([(f64, f64); 2]);

impl Margin {
    pub(super) fn add(&mut self, inst_id: &str, used: f64, upnl: f64) {
        let part = if inst_id.ends_with("-USDC") {
            USDC
        } else {
            USDT
        };
        self.0[part].0 += used;
        self.0[part].1 += upnl;
    }
}

#[derive(Default)]
pub(super) struct Balances {
    /// `None` until BloFin's account level is read: it is then not known whether USDC sits in
    /// the futures account or in one of its own, so it is never added.
    unified: Option<bool>,
    /// `None` until the account's own read lands; then the last known value.
    parts: [Option<Balance>; 2],
    margin: Margin,
    /// Moved by every push, so a read sent before one cannot overwrite it.
    revisions: [u64; 2],
    usdc_misses: u32,
    pub(super) reading: bool,
    pub(super) due_at: f64,
}

impl Balances {
    pub(super) fn revisions(&self) -> [u64; 2] {
        self.revisions
    }

    fn margin_of(&self, part: usize) -> (f64, f64) {
        let [usdt, usdc] = self.margin.0;
        let (used, upnl) = match (self.unified, part) {
            (Some(true), USDT) => (usdt.0 + usdc.0, usdt.1 + usdc.1),
            (_, USDT) => usdt,
            _ => usdc,
        };
        (round_usd(used), round_usd(upnl))
    }

    /// `total` with the margin its positions use.
    fn part(&self, part: usize, total: f64) -> Balance {
        let (used, upnl) = self.margin_of(part);
        Balance {
            used,
            upnl,
            free: clean(clean(total + upnl) - used),
            total,
        }
    }

    pub(super) fn futures_read(&mut self, wallet: f64, margin: Margin, asked: [u64; 2]) {
        for (part, &asked) in asked.iter().enumerate() {
            if asked == self.revisions[part] {
                self.margin.0[part] = margin.0[part];
            }
        }
        if asked[USDT] == self.revisions[USDT] {
            self.parts[USDT] = Some(self.part(USDT, round_usd(wallet)));
        }
        if asked[USDC] == self.revisions[USDC]
            && let Some(total) = self.parts[USDC].as_ref().map(|usdc| usdc.total)
        {
            self.parts[USDC] = Some(self.part(USDC, total));
        }
    }

    pub(super) fn usdc_read(&mut self, wallet: f64, asked: u64) {
        self.usdc_misses = 0;
        // The first read stands whatever was pushed since: no push alone gives a balance.
        if asked == self.revisions[USDC] || self.parts[USDC].is_none() {
            self.parts[USDC] = Some(self.part(USDC, round_usd(wallet)));
        }
    }

    /// The account level or the USDC account could not be read. True once, when a USDC account
    /// never read stops holding back the balance.
    pub(super) fn usdc_missed(&mut self) -> bool {
        if self.unified == Some(true)
            || self.parts[USDC].is_some()
            || self.usdc_misses > UNREAD_MISSES
        {
            return false;
        }
        self.usdc_misses += 1;
        if self.usdc_misses < UNREAD_MISSES {
            return false;
        }
        self.usdc_misses = UNREAD_MISSES + 1;
        true
    }

    /// BloFin refused the read, so waiting gains nothing: this miss is enough.
    pub(super) fn usdc_refused(&mut self) {
        self.usdc_misses = self.usdc_misses.max(UNREAD_MISSES - 1);
    }

    pub(super) fn set_unified(&mut self, unified: bool) {
        if self.unified.replace(unified) == Some(unified) {
            return;
        }
        if unified {
            self.parts[USDC] = None;
            self.usdc_misses = 0;
        }
        if let Some(total) = self.parts[USDT].as_ref().map(|usdt| usdt.total) {
            self.parts[USDT] = Some(self.part(USDT, total));
        }
    }

    /// A push came, readable or not. False before the first futures read, which must still land.
    pub(super) fn positions_heard(&mut self) -> bool {
        let read = self.parts[USDT].is_some();
        if read {
            self.revisions = self.revisions.map(|revision| revision + 1);
        }
        read
    }

    /// `free` keeps the figure of the last equity, which carries the PnL it was struck at.
    pub(super) fn positions_pushed(&mut self, margin: Margin) {
        self.margin = margin;
        for part in [USDT, USDC] {
            let (used, upnl) = self.margin_of(part);
            if let Some(balance) = &mut self.parts[part] {
                balance.used = used;
                balance.upnl = upnl;
            }
        }
    }

    /// Skipped for an account not read yet or one a unified account does not have, before the
    /// first futures read, which brings the margin of both, and while the level may still land.
    pub(super) fn equity_pushed(&mut self, part: usize, equity: f64) {
        let level_pending = self.unified.is_none() && self.usdc_misses < UNREAD_MISSES;
        if level_pending || self.parts[USDT].is_none() {
            return;
        }
        let Some(balance) = &mut self.parts[part] else {
            return;
        };
        self.revisions[part] += 1;
        let equity = round_usd(equity);
        balance.free = clean(equity - balance.used);
        balance.total = clean(equity - balance.upnl);
    }

    /// The total waits until both accounts are settled: an unread one is never a zero. Each is
    /// also listed by currency, because an order can only spend its own account.
    pub(super) fn publish<P>(&self, cx: &mut Cx<'_, P>) {
        let Some(usdt) = &self.parts[USDT] else {
            return;
        };
        if self.unified == Some(true) {
            cx.store.set_balance(usdt.clone());
            if cx.store.currency_balances().is_some() {
                cx.store.set_currency_balances(Vec::new());
            }
            return;
        }
        let (total, usdc) = match &self.parts[USDC] {
            Some(usdc) => (
                Balance {
                    used: clean(usdt.used + usdc.used),
                    free: clean(usdt.free + usdc.free),
                    total: clean(usdt.total + usdc.total),
                    upnl: clean(usdt.upnl + usdc.upnl),
                },
                usdc.clone(),
            ),
            // No reading: hosts hold back that currency's markets alone. The futures account is
            // right by itself, whether it holds only USDT or, unified, everything.
            None if self.usdc_misses >= UNREAD_MISSES => (
                usdt.clone(),
                Balance {
                    used: f64::NAN,
                    free: f64::NAN,
                    total: f64::NAN,
                    upnl: f64::NAN,
                },
            ),
            None => return,
        };
        cx.store.set_balance(total);
        let row = |part: usize, balance| CurrencyBalance {
            currency: CURRENCIES[part].to_owned(),
            balance,
        };
        cx.store
            .set_currency_balances(vec![row(USDC, usdc), row(USDT, usdt.clone())]);
    }
}

/// Documented: 0 is a normal account; 1, 2 and 3 are unified. Anything else is not guessed.
pub(super) fn unified(body: &str) -> Option<bool> {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Config<'a> {
        #[serde(borrow)]
        account_level: &'a serde_json::value::RawValue,
    }
    let Data { data } = serde_json::from_str::<Data<Config<'_>>>(body).ok()?;
    match data.account_level.get().trim_matches('"') {
        "0" => Some(false),
        "1" | "2" | "3" => Some(true),
        _ => None,
    }
}

/// Whether BloFin refused the read rather than failed it. 152404: the key may not make this
/// call. 150010: this account does not take the currency. The rest refuse the key itself.
pub(super) fn refused(response: &Response<'_>) -> bool {
    matches!(response.status, 401 | 403)
        || serde_json::from_str::<Envelope<'_>>(response.body).is_ok_and(|envelope| {
            matches!(envelope.code.as_ref(), "152404" | "150010")
                || key_rejection(&envelope.code).is_some()
        })
}
