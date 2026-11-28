//! Binance IP bans shared by every account this process hosts (TEALSTREET-NEXT-EH0).
//!
//! Binance bans an egress IP, not a key, and names it: `IP(1.2.3.4) banned until <ms>`.
//! Every account here leaves through the same egress, so one account's ban is all of
//! theirs. A request through a proxy pool lands on a node the pool picks, so one node's
//! ban holds nothing here (the proxy holds its own IP); only several refusing at once
//! means the pool as a whole is refused.

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

/// Distinct pool IPs refusing at once that count as the whole pool refusing.
const POOL_PRESSURE: usize = 3;
const MAX_BANS: usize = 64;
const MAX_HOLD_MS: f64 = 86_400_000.0;
/// A refusal that names no end; the fleet proxy's hold uses the same fallback.
const UNTIMED_BAN_MS: f64 = 60_000.0;
const MAX_BODY: usize = 4 * 1024;

/// Where a request leaves from: the venue host, and the proxy host it went through
/// (`None`: this machine's own address).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(super) struct Egress {
    pub venue: String,
    pub via: Option<String>,
}

/// The refusal to repeat while the ban lasts, and when it ends (wall-clock ms).
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Ban {
    pub status: u16,
    pub body: String,
    pub until_ms: f64,
}

impl Ban {
    /// Keeps at most the bytes `parse` reads; a venue's error page is never retained.
    pub fn new(status: u16, body: &str, until_ms: f64) -> Self {
        Self {
            status,
            body: body[..body.floor_char_boundary(MAX_BODY)].to_owned(),
            until_ms,
        }
    }
}

type Key = (Egress, String);

/// The ban table. `Table::process()` is the only production instance; a test owns
/// its own so one test's prune never sweeps another's fixtures.
#[derive(Default)]
pub(crate) struct Table(Mutex<HashMap<Key, Ban>>);

impl Table {
    pub(crate) fn process() -> &'static Table {
        static BANS: OnceLock<Table> = OnceLock::new();
        BANS.get_or_init(Table::default)
    }

    fn lock(&self, now: f64) -> std::sync::MutexGuard<'_, HashMap<Key, Ban>> {
        let mut bans = self
            .0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        bans.retain(|_, ban| ban.until_ms > now);
        bans
    }

    /// Remember a refusal; true when it is new or longer than the one known. Through a
    /// pool only a named IP is attributable.
    pub(super) fn record(&self, egress: &Egress, ip: Option<String>, ban: Ban, now: f64) -> bool {
        if egress.via.is_some() && ip.is_none() {
            return false;
        }
        let mut bans = self.lock(now);
        let key = (egress.clone(), ip.unwrap_or_default());
        if bans.len() >= MAX_BANS
            && !bans.contains_key(&key)
            && let Some(soonest) = bans
                .iter()
                .min_by(|a, b| a.1.until_ms.total_cmp(&b.1.until_ms))
                .map(|(key, _)| key.clone())
        {
            bans.remove(&soonest);
        }
        let longer = bans
            .get(&key)
            .is_none_or(|previous| previous.until_ms < ban.until_ms);
        if longer {
            bans.insert(key, ban);
        }
        longer
    }

    /// The ban a read through `egress` must repeat instead of sending, if any: any ban
    /// on this machine's own address, or, through a pool, the soonest-ending of at least
    /// `POOL_PRESSURE` refusing IPs, so reads resume as soon as one node frees up.
    pub(super) fn held(&self, egress: &Egress, now: f64) -> Option<Ban> {
        let bans = self.lock(now);
        let active = bans
            .iter()
            .filter(|((key, _), _)| key == egress)
            .map(|(_, ban)| ban);
        if egress.via.is_none() {
            return active
                .max_by(|a, b| a.until_ms.total_cmp(&b.until_ms))
                .cloned();
        }
        let active: Vec<_> = active.collect();
        (active.len() >= POOL_PRESSURE)
            .then(|| {
                active
                    .into_iter()
                    .min_by(|a, b| a.until_ms.total_cmp(&b.until_ms))
            })
            .flatten()
            .cloned()
    }
}

pub(super) fn now_ms() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0.0, |elapsed| elapsed.as_millis() as f64)
}

/// A JSON body whose `code` is the integer -1003: not `-10030`, not `-1003e1`, and not
/// the digits elsewhere in a message. A truncated or non-JSON body is not one.
fn ip_weight_code(body: &str) -> bool {
    serde_json::from_str::<serde_json::Value>(body)
        .is_ok_and(|value| value.get("code").and_then(serde_json::Value::as_i64) == Some(-1003))
}

/// The IP a Binance refusal names, if any, and when its ban ends. Only an IP-wide
/// refusal counts: a 418, or a `-1003` 429 that names the IP. A `-1015` 429 is one
/// key's order limit, and a `-1003` naming no IP may be queue overload.
pub(super) fn parse(
    status: u16,
    body: &str,
    retry_after: Option<&str>,
    now: f64,
) -> Option<(Option<String>, f64)> {
    let body = &body[..body.floor_char_boundary(MAX_BODY)];
    let names_ip = body.contains("IP(") || body.contains("banned until ");
    if !(status == 418 || status == 429 && ip_weight_code(body) && names_ip) {
        return None;
    }
    let ip = body
        .split_once("IP(")
        .and_then(|(_, rest)| rest.split_once(')'))
        .map(|(ip, _)| ip.trim())
        .filter(|ip| !ip.is_empty() && ip.len() <= 45)
        .map(str::to_owned);
    // A `banned until` already past (clock skew) gives way to Retry-After.
    let banned_until = body
        .split_once("banned until ")
        .and_then(|(_, rest)| {
            let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
            rest[..digits].parse::<f64>().ok()
        })
        .filter(|until| *until > now);
    let retry_after = retry_after
        .and_then(|seconds| seconds.trim().parse::<f64>().ok())
        .filter(|seconds| seconds.is_finite() && *seconds > 0.0)
        .map(|seconds| now + seconds * 1_000.0);
    let until = banned_until
        .or(retry_after)
        .unwrap_or(now + UNTIMED_BAN_MS)
        .min(now + MAX_HOLD_MS);
    Some((ip, until))
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: f64 = 1_800_000_000_000.0;

    fn egress(venue: &str, via: Option<&str>) -> Egress {
        Egress {
            venue: venue.into(),
            via: via.map(str::to_owned),
        }
    }

    fn banned(ip: &str, until: f64) -> String {
        format!(
            r#"{{"code":-1003,"msg":"Way too many requests; IP({ip}) banned until {until}. Please use the websocket for live updates to avoid bans."}}"#
        )
    }

    fn ban(body: &str, until_ms: f64) -> Ban {
        Ban::new(418, body, until_ms)
    }

    #[test]
    fn banned_until_is_the_exact_end_and_beats_retry_after() {
        let body = banned("108.61.162.122", NOW + 300_000.0);
        assert_eq!(
            parse(418, &body, Some("120"), NOW),
            Some((Some("108.61.162.122".into()), NOW + 300_000.0))
        );
    }

    #[test]
    fn a_banned_until_already_past_gives_way_to_retry_after() {
        let body = banned("1.2.3.4", NOW - 5_000.0);
        assert_eq!(
            parse(418, &body, Some("120"), NOW),
            Some((Some("1.2.3.4".into()), NOW + 120_000.0))
        );
    }

    #[test]
    fn without_a_timestamp_retry_after_then_a_minute() {
        let body = r#"{"code":-1003,"msg":"IP banned"}"#;
        assert_eq!(
            parse(418, body, Some("7"), NOW),
            Some((None, NOW + 7_000.0))
        );
        assert_eq!(parse(418, body, None, NOW), Some((None, NOW + 60_000.0)));
        let weight = r#"{"code":-1003,"msg":"Too many requests; current limit of IP(1.2.3.4) is 2400 requests per minute."}"#;
        assert_eq!(
            parse(429, weight, None, NOW),
            Some((Some("1.2.3.4".into()), NOW + 60_000.0))
        );
    }

    #[test]
    fn only_ip_wide_refusals_count() {
        let weight = r#"{"code":-1003,"msg":"Too many requests; current limit of IP(1.2.3.4) is 2400 requests per minute."}"#;
        assert_eq!(
            parse(429, weight, Some("30"), NOW),
            Some((Some("1.2.3.4".into()), NOW + 30_000.0))
        );
        // One key's order-count limit bans nobody else.
        let orders = r#"{"code":-1015,"msg":"Too many new orders; current limit of IP(1.2.3.4)"}"#;
        assert_eq!(parse(429, orders, Some("10"), NOW), None);
        // -1003 also means queue overload; naming no IP, it is not this IP's weight.
        let queued = r#"{"code":-1003,"msg":"Too many requests queued."}"#;
        assert_eq!(parse(429, queued, Some("30"), NOW), None);
        let lookalike = r#"{"code":-10030,"msg":"IP(1.2.3.4) -1003"}"#;
        assert_eq!(parse(429, lookalike, Some("30"), NOW), None);
        // Spacing is JSON, not a different code; an exponent or a float is not -1003.
        let spaced = r#"{"code" : -1003 ,"msg":"Too many requests; current limit of IP(1.2.3.4) is 2400 requests per minute."}"#;
        assert_eq!(
            parse(429, spaced, Some("30"), NOW),
            Some((Some("1.2.3.4".into()), NOW + 30_000.0))
        );
        let exponent = r#"{"code":-1003e1,"msg":"Too many requests; current limit of IP(1.2.3.4) is 2400 requests per minute."}"#;
        assert_eq!(parse(429, exponent, Some("30"), NOW), None);
        let float = r#"{"code":-1003.0,"msg":"IP(1.2.3.4) banned"}"#;
        assert_eq!(parse(429, float, Some("30"), NOW), None);
        let not_json = r#"<html>"code":-1003 IP(1.2.3.4) banned until 1</html>"#;
        assert_eq!(parse(429, not_json, Some("30"), NOW), None);
        assert_eq!(parse(403, &banned("1.2.3.4", NOW + 1.0), None, NOW), None);
        assert_eq!(
            parse(418, &banned("1.2.3.4", 1e30), None, NOW),
            Some((Some("1.2.3.4".into()), NOW + MAX_HOLD_MS))
        );
    }

    #[test]
    fn a_kept_body_is_bounded() {
        let page = "x".repeat(MAX_BODY * 4);
        assert_eq!(ban(&page, NOW).body.len(), MAX_BODY);
    }

    #[test]
    fn this_machines_own_ban_holds_every_read_until_it_ends() {
        let table = Table::default();
        let own = egress("fapi.binance.com:443", None);
        let body = banned("203.0.113.7", NOW + 60_000.0);
        assert!(table.record(
            &own,
            Some("203.0.113.7".into()),
            ban(&body, NOW + 60_000.0),
            NOW,
        ));
        assert_eq!(table.held(&own, NOW).map(|ban| ban.body), Some(body));
        assert_eq!(table.held(&own, NOW + 60_000.0), None);
        assert_eq!(table.held(&egress("api.binance.com:443", None), NOW), None);
    }

    #[test]
    fn a_pool_holds_only_when_several_of_its_ips_refuse() {
        let table = Table::default();
        let pool = egress("fapi.binance.com:443", Some("proxies.pool.test:443"));
        table.record(
            &pool,
            Some("10.0.0.1".into()),
            ban("a", NOW + 50_000.0),
            NOW,
        );
        table.record(
            &pool,
            Some("10.0.0.2".into()),
            ban("b", NOW + 20_000.0),
            NOW,
        );
        // Two refusing nodes of nine: the pool keeps serving, each proxy holds itself.
        assert_eq!(table.held(&pool, NOW), None);
        // An unattributed refusal through a pool names no node and is dropped.
        assert!(!table.record(&pool, None, ban("x", NOW + 90_000.0), NOW));
        assert_eq!(table.held(&pool, NOW), None);
        table.record(
            &pool,
            Some("10.0.0.3".into()),
            ban("c", NOW + 40_000.0),
            NOW,
        );
        assert_eq!(table.held(&pool, NOW).map(|ban| ban.body), Some("b".into()));
        // The soonest node frees up and the pool is back under pressure.
        assert_eq!(table.held(&pool, NOW + 20_000.0), None);
    }

    #[test]
    fn a_shorter_repeat_never_cuts_a_known_ban() {
        let table = Table::default();
        let own = egress("fapi.binance.com:443", None);
        assert!(table.record(&own, Some("ip".into()), ban("long", NOW + 90_000.0), NOW));
        assert!(!table.record(&own, Some("ip".into()), ban("short", NOW + 10_000.0), NOW));
        assert_eq!(
            table.held(&own, NOW + 30_000.0).map(|ban| ban.body),
            Some("long".into())
        );
    }
}
