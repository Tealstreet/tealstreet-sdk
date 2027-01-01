//! A user's saved risk settings, read with no page open (TEAL-1054). Until now only an attached
//! page brought them, so Auto SL turned off elsewhere left the resident placing stops.
//!
//! The hub says only that they changed (`HubFrame::RiskSettings`). This reads the saved row from
//! the gateway (`POST /internal/risk-settings`, the link's bearer) and hands it to the accounts it
//! governs, by the router's revision like a page's report. It reads on a change, when the link
//! (re)connects, and everyone every [`EVERY`], which covers a lost frame and the records whose
//! save raises no revision. One request names up to [`MAX_OWNERS`] users.
//!
//! - Only the saved row counts, never the frame. A read that fails, or leaves a user out, changes
//!   nothing: the account keeps its last settings and the read is tried again.
//! - Only accounts a page has reported on: the settings file an account under the name the user gave
//!   it on that page, and a resident without a policy writes nothing anyway.
use crate::accounts::{Account, Registry};
use crate::envelope::RiskPolicy;
use crate::state::Log;
use safe_cex_enforced_risk::settings::{
    AccountPolicy, resolve_enforced_risk_account, with_enforced_risk_defaults,
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::time::Instant;

const PATH: &str = "/internal/risk-settings";
pub(crate) const EVERY: Duration = Duration::from_secs(60);
pub(crate) const MAX_OWNERS: usize = 200;
const TIMEOUT: Duration = Duration::from_secs(5);
const FIRST_RETRY: Duration = Duration::from_secs(1);
const MAX_RETRY: Duration = Duration::from_secs(10);
/// Tries after which a user the gateway leaves out waits for the next full read.
const LEFT_OUT_TRIES: u32 = 4;
const MAX_ANSWER_BYTES: usize = 32 * 1024 * 1024;

#[derive(Default)]
struct Asked {
    all: bool,
    owners: BTreeSet<String>,
}

/// Whose settings are to be read again.
#[derive(Default)]
pub(crate) struct Changes {
    asked: Mutex<Asked>,
    wake: tokio::sync::Notify,
}

impl Changes {
    fn asked(&self) -> std::sync::MutexGuard<'_, Asked> {
        self.asked
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub(crate) fn note(&self, owners: Vec<String>, all: bool) {
        let mut asked = self.asked();
        asked.all |= all;
        asked.owners.extend(owners);
        drop(asked);
        self.wake.notify_one();
    }

    fn take(&self) -> Asked {
        std::mem::take(&mut *self.asked())
    }
}

/// One user's saved settings, as stored: the defaults are applied here, as a page applies them.
#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Row {
    pub owner: String,
    pub revision: u64,
    /// `trade.enforcedRiskMode`; null for a user who never saved one, which the defaults read as off.
    #[serde(default)]
    pub mode: Value,
    #[serde(default)]
    pub planned_stops: Value,
    #[serde(default)]
    pub frozen: Value,
    #[serde(default)]
    pub excluded: Value,
    #[serde(default)]
    pub owned: Value,
    /// When Auto SL was last turned off, epoch ms; null while it is on.
    #[serde(default)]
    pub auto_stop_off_at: Option<f64>,
}

impl Row {
    /// What a page reports for the account the settings call `label` (TS `deliveryFor`).
    pub(crate) fn policy(&self, label: &str) -> RiskPolicy {
        let settings = with_enforced_risk_defaults(&self.mode);
        let mode = match resolve_enforced_risk_account(&settings, label) {
            AccountPolicy::Enforced(policy) => json!({
                "enabled": true,
                "autoStopLoss": settings.auto_stop_loss,
                "maxLoss": policy.max_loss,
                "bufferBps": policy.buffer_bps,
                "minStopDistancePct": policy.min_stop_distance_percent,
            }),
            AccountPolicy::Off | AccountPolicy::Exempt => {
                json!({ "enabled": false, "autoStopLoss": false })
            }
        };
        let records = [
            &self.planned_stops,
            &self.frozen,
            &self.excluded,
            &self.owned,
        ];
        RiskPolicy {
            account_name: label.to_owned(),
            instance_id: None,
            revision: self.revision,
            mode,
            unsendable: records.iter().any(|record| !record.is_object()),
            planned_stops: self.planned_stops.clone(),
            frozen: self.frozen.clone(),
            excluded: self.excluded.clone(),
            owned: self.owned.clone(),
            lease: None,
        }
    }
}

#[derive(Deserialize)]
struct Answer {
    rows: Vec<Row>,
}

/// Where the saved rows are read.
pub(crate) struct Reader {
    client: reqwest::Client,
    url: reqwest::Url,
    token: String,
    box_id: String,
}

impl Reader {
    /// At the event link's host, which the bearer was issued for.
    pub(crate) fn new(config: &super::Config) -> Result<Self, String> {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let mut url = config.url.clone();
        let scheme = if url.scheme() == "wss" {
            "https"
        } else {
            "http"
        };
        // a websocket URL refuses to become an http one in place
        let rest = url.as_str().split_once(':').map_or("", |(_, rest)| rest);
        url = reqwest::Url::parse(&format!("{scheme}:{rest}"))
            .map_err(|_| "invalid event link URL".to_owned())?;
        url.set_path(PATH);
        url.set_query(None);
        let client = reqwest::Client::builder()
            .timeout(TIMEOUT)
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|error| error.to_string())?;
        Ok(Self {
            client,
            url,
            token: config.token.clone(),
            box_id: config.box_id.clone(),
        })
    }

    async fn read(&self, owners: &[String]) -> Result<Vec<Row>, String> {
        let mut response = self
            .client
            .post(self.url.clone())
            .bearer_auth(&self.token)
            .header("x-tealstreet-box", &self.box_id)
            .header("content-type", "application/json")
            .body(json!({ "owners": owners }).to_string())
            .send()
            .await
            .map_err(|error| error.without_url().to_string())?;
        if !response.status().is_success() {
            return Err(format!("answered {}", response.status().as_u16()));
        }
        let mut body = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|error| error.without_url().to_string())?
        {
            if body.len() + chunk.len() > MAX_ANSWER_BYTES {
                return Err("answer is too large".into());
            }
            body.extend_from_slice(&chunk);
        }
        // the error names a position, never the content
        serde_json::from_slice::<Answer>(&body)
            .map(|answer| answer.rows)
            .map_err(|error| format!("unreadable answer at byte {}", error.column()))
    }
}

/// Hands a row to every account of its user it governs here.
fn apply(accounts: &[Arc<Account>], row: &Row) {
    for account in accounts.iter().filter(|a| a.user == row.owner) {
        account.take_saved_risk_settings(row);
    }
}

pub(crate) async fn run(registry: Arc<Registry>, outbox: Arc<super::Outbox>, reader: Reader) {
    let changes = &outbox.risk_settings;
    let mut next_full = Instant::now() + EVERY;
    let mut retry = FIRST_RETRY;
    let mut left_out: BTreeMap<String, u32> = BTreeMap::new();
    let mut failing = false;
    loop {
        tokio::select! {
            () = changes.wake.notified() => {}
            () = tokio::time::sleep_until(next_full) => changes.note(Vec::new(), true),
        }
        let asked = changes.take();
        if asked.all {
            next_full = Instant::now() + EVERY;
            left_out.clear();
        }
        let accounts = registry.saved_risk_settings_accounts();
        let owners: BTreeSet<String> = accounts
            .iter()
            .map(|account| account.user.clone())
            .filter(|user| asked.all || asked.owners.contains(user))
            .collect();
        let owners: Vec<String> = owners.into_iter().collect();
        let mut again = Vec::new();
        for asked in owners.chunks(MAX_OWNERS) {
            match reader.read(asked).await {
                Ok(rows) => {
                    if std::mem::take(&mut failing) {
                        Log::info("risk settings are read again");
                    }
                    retry = FIRST_RETRY;
                    for row in &rows {
                        left_out.remove(&row.owner);
                        apply(&accounts, row);
                    }
                    for owner in asked {
                        if rows.iter().any(|row| row.owner == *owner) {
                            continue;
                        }
                        let tries = left_out.entry(owner.clone()).or_default();
                        *tries += 1;
                        if *tries < LEFT_OUT_TRIES {
                            again.push(owner.clone());
                        }
                    }
                }
                Err(why) => {
                    if !std::mem::replace(&mut failing, true) {
                        Log::warn(&format!(
                            "risk settings could not be read, accounts keep their last ones: {why}"
                        ));
                    }
                    again.extend_from_slice(asked);
                }
            }
        }
        if !again.is_empty() {
            tokio::time::sleep(super::jitter(retry)).await;
            retry = (retry * 2).min(MAX_RETRY);
            changes.note(again, false);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(mode: Value) -> Row {
        serde_json::from_value(json!({
            "owner": "auth0|someone",
            "revision": 4,
            "mode": mode,
            "plannedStops": {}, "frozen": {}, "excluded": {}, "owned": {},
        }))
        .unwrap()
    }

    // as `riskPolicyDelivery.ts` reports the same row (`deliveryFor`)
    #[test]
    fn a_row_reads_as_a_page_would_report_it() {
        let stored = json!({
            "enabled": true, "autoStopLoss": true,
            "maxLoss": { "kind": "amount", "value": 100 }, "bufferBps": 7,
            "accountOverrides": {
                "small": { "maxLoss": { "kind": "amount", "value": 5 }, "minStopDistancePct": 2 },
                "free": { "exempt": true },
            },
        });
        let mode = |label: &str| row(stored.clone()).policy(label).mode;
        assert_eq!(
            mode("main"),
            json!({
                "enabled": true, "autoStopLoss": true, "bufferBps": 7.0, "minStopDistancePct": null,
                "maxLoss": { "kind": "amount", "value": 100.0 },
            })
        );
        assert_eq!(
            mode("small"),
            json!({
                "enabled": true, "autoStopLoss": true, "bufferBps": 7.0, "minStopDistancePct": 2.0,
                "maxLoss": { "kind": "amount", "value": 5.0 },
            })
        );
        let off = json!({ "enabled": false, "autoStopLoss": false });
        assert_eq!(mode("free"), off);
        // never saved: the web's defaults, which are off
        assert_eq!(row(Value::Null).policy("main").mode, off);
    }

    #[test]
    fn an_unreadable_record_is_reported_as_one_and_rows_are_filed_by_the_accounts_label() {
        let mut read = row(json!({ "enabled": true }));
        read.excluded = json!({
            "main": { "BTCUSDT": { "long": true } },
            "other": { "BTCUSDT": { "short": true } },
        });
        let delivery = read.policy("main").delivery("resident-name");
        assert!(!delivery.mode_only);
        assert_eq!(
            delivery.excluded,
            json!({ "resident-name": { "BTCUSDT": { "long": true } } })
        );
        read.frozen = Value::Null;
        let delivery = read.policy("main").delivery("resident-name");
        assert!(delivery.mode_only && delivery.unsendable);
    }

    #[test]
    fn changes_add_up_until_taken() {
        let changes = Changes::default();
        changes.note(vec!["a".into()], false);
        changes.note(vec!["b".into(), "a".into()], false);
        let asked = changes.take();
        assert!(!asked.all);
        assert_eq!(asked.owners, BTreeSet::from(["a".into(), "b".into()]));
        changes.note(Vec::new(), true);
        assert!(changes.take().all && !changes.take().all);
    }

    fn reader(link: &str) -> Reader {
        let notify = crate::host_notify::Config::parse(
            Some("http://127.0.0.1:9/internal/host-notifications"),
            Some("token"),
            Some("exchange-01"),
            None,
        )
        .unwrap()
        .unwrap();
        let mut config = super::super::Config::parse(None, Some(&notify))
            .unwrap()
            .unwrap();
        config.url = reqwest::Url::parse(link).unwrap();
        Reader::new(&config).unwrap()
    }

    #[test]
    fn reads_at_the_links_own_host() {
        let url = |link| reader(link).url.to_string();
        assert_eq!(
            url("wss://news.example.test/internal/events"),
            "https://news.example.test/internal/risk-settings"
        );
        assert_eq!(
            url("ws://127.0.0.1:9300/internal/events"),
            "http://127.0.0.1:9300/internal/risk-settings"
        );
    }
}
