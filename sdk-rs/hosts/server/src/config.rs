//! The environment surface; see DESIGN.md "Environment".
use std::time::Duration;

/// Startup-only resident limits, including retained and pending accounts.
#[derive(Clone, Copy, Debug)]
pub struct ResidentLimits {
    pub(crate) per_user: usize,
    pub(crate) per_box: usize,
}

impl Default for ResidentLimits {
    fn default() -> Self {
        Self {
            per_user: 64,
            per_box: 4096,
        }
    }
}

impl ResidentLimits {
    pub fn from_env() -> Result<Self, String> {
        Self::from_vars(|name| std::env::var(name).ok())
    }

    fn from_vars(var: impl Fn(&str) -> Option<String>) -> Result<Self, String> {
        let defaults = Self::default();
        Ok(Self {
            per_user: positive(
                &var,
                "TEALSTREET_DELEGATED_RESIDENTS_PER_USER",
                defaults.per_user,
            )?,
            per_box: positive(
                &var,
                "TEALSTREET_DELEGATED_RESIDENTS_PER_BOX",
                defaults.per_box,
            )?,
        })
    }
}

/// Accounts Flowstack's users may hold on this box at once, together, per app and per user,
/// and the exchanges they may hold them on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FlowstackLimits {
    pub(crate) per_box: usize,
    pub(crate) per_app: usize,
    pub(crate) per_user: usize,
    /// Venue ids as an init names them; a testnet is the same id with a flag.
    pub(crate) exchanges: Vec<String>,
}

impl Default for FlowstackLimits {
    fn default() -> Self {
        Self {
            per_box: 20,
            per_app: 5,
            per_user: 2,
            exchanges: vec!["hyperliquid".into()],
        }
    }
}

impl FlowstackLimits {
    /// Why these users may not open an account on this venue, if they may not.
    pub(crate) fn exchange_refusal(&self, venue: &str) -> Option<String> {
        if self.exchanges.iter().any(|allowed| allowed == venue) {
            return None;
        }
        let mut names: Vec<&str> = vec![];
        for id in &self.exchanges {
            let name = match id.as_str() {
                "hyperliquid" | "hyperliquidspot" => "Hyperliquid",
                id => id,
            };
            if !names.contains(&name) {
                names.push(name);
            }
        }
        Some(format!("This app supports {} only", names.join(", ")))
    }

    /// Below the app share, so its other users keep a slot; an app share of 1 has none to keep.
    pub(crate) fn user_share(&self) -> usize {
        self.per_user.min(self.per_app.saturating_sub(1)).max(1)
    }

    pub fn from_env() -> Result<Self, String> {
        Self::from_vars(|name| std::env::var(name).ok())
    }

    fn from_vars(var: impl Fn(&str) -> Option<String>) -> Result<Self, String> {
        let defaults = Self::default();
        Ok(Self {
            per_box: positive(
                &var,
                "TEALSTREET_FLOWSTACK_ACCOUNTS_PER_BOX",
                defaults.per_box,
            )?,
            per_app: positive(
                &var,
                "TEALSTREET_FLOWSTACK_ACCOUNTS_PER_APP",
                defaults.per_app,
            )?,
            per_user: positive(
                &var,
                "TEALSTREET_FLOWSTACK_ACCOUNTS_PER_USER",
                defaults.per_user,
            )?,
            exchanges: hosted_exchanges(
                &var,
                "TEALSTREET_FLOWSTACK_EXCHANGES",
                defaults.exchanges,
            )?,
        })
    }
}

/// Comma-separated venue ids, each one this server hosts.
fn hosted_exchanges(
    var: impl Fn(&str) -> Option<String>,
    name: &str,
    default: Vec<String>,
) -> Result<Vec<String>, String> {
    let Some(value) = var(name).filter(|value| !value.is_empty()) else {
        return Ok(default);
    };
    value
        .split(',')
        .map(|id| {
            let id = id.trim();
            safe_cex_venues::ConstructionContext::Hosted
                .validate_venue(id)
                .map(|_| id.to_owned())
                .map_err(|_| format!("{name}: {id:?} is not a hosted exchange"))
        })
        .collect()
}

fn positive(
    var: impl Fn(&str) -> Option<String>,
    name: &str,
    default: usize,
) -> Result<usize, String> {
    var(name)
        .filter(|value| !value.is_empty())
        .map_or(Ok(default), |value| {
            value
                .parse::<usize>()
                .ok()
                .filter(|value| *value > 0)
                .ok_or_else(|| format!("{name} must be a positive integer"))
        })
}

/// Where Hyperliquid account streams leave from: `TEALSTREET_HYPERLIQUID_STREAM_PROXIES`, or the box
/// itself when that is empty. `TEALSTREET_HYPERLIQUID_ACCOUNTS_PER_PROXY` stays below the limit
/// Hyperliquid has per address (`DESIGN.md` "Hyperliquid stream addresses").
pub fn hyperliquid_streams_from_env()
-> Result<std::sync::Arc<safe_cex_native::stream_addresses::StreamAddresses>, String> {
    hyperliquid_streams(
        std::env::var("TEALSTREET_HYPERLIQUID_STREAM_PROXIES")
            .ok()
            .as_deref(),
        std::env::var("TEALSTREET_HYPERLIQUID_ACCOUNTS_PER_PROXY")
            .ok()
            .as_deref(),
    )
}

const HYPERLIQUID_ACCOUNTS_WARN_AT: usize = 10;

fn hyperliquid_streams(
    proxies: Option<&str>,
    limit: Option<&str>,
) -> Result<std::sync::Arc<safe_cex_native::stream_addresses::StreamAddresses>, String> {
    let mut addresses: Vec<std::net::SocketAddr> = Vec::new();
    for entry in proxies.unwrap_or_default().split(',').map(str::trim) {
        if entry.is_empty() {
            continue;
        }
        let address = entry.parse().map_err(|_| {
            "TEALSTREET_HYPERLIQUID_STREAM_PROXIES must be a comma-separated list of ip:port"
                .to_owned()
        })?;
        if addresses.contains(&address) {
            return Err("TEALSTREET_HYPERLIQUID_STREAM_PROXIES names an address twice".into());
        }
        addresses.push(address);
    }
    let limit = match limit.filter(|value| !value.is_empty()) {
        None => 10,
        Some(value) => value
            .parse()
            .ok()
            .filter(|limit| (1..=14).contains(limit))
            .ok_or("TEALSTREET_HYPERLIQUID_ACCOUNTS_PER_PROXY must be between 1 and 14")?,
    };
    Ok(safe_cex_native::stream_addresses::StreamAddresses::new(
        addresses,
        limit,
        HYPERLIQUID_ACCOUNTS_WARN_AT,
    ))
}

#[derive(Clone, Debug)]
pub struct Config {
    pub port: u16,
    pub region: Option<String>,
    pub release: Option<String>,
    pub engine_threads: usize,
    pub max_connections: usize,
    /// Unauthenticated public-data sockets per client IP.
    pub max_public_per_ip: usize,
    pub idle_timeout: Duration,
    pub resume_grace: Duration,
    pub account_flush: Duration,
    pub access: Option<crate::access::Config>,
    pub router_lease: crate::router_lease::Config,
    pub box_lease: crate::box_lease::Mode,
    pub postgres_lease: Option<crate::postgres_lease::Database>,
    pub idle_release_ttl: Duration,
}

impl Config {
    pub fn from_env() -> Result<Self, String> {
        delegated_order_frames_from_env()?;
        resident_auto_stop_from_env()?;
        grid_starts_from_env()?;
        let var = |name: &str| std::env::var(name).ok().filter(|value| !value.is_empty());
        let number = |name: &str, default: usize| -> Result<usize, String> {
            var(name).map_or(Ok(default), |value| {
                value
                    .parse()
                    .ok()
                    .filter(|parsed| *parsed > 0)
                    .ok_or(format!("{name} must be a positive integer"))
            })
        };
        let idle_ms = number(
            "TEALSTREET_IDLE_RELEASE_TTL_MS",
            crate::user_drain::DEFAULT_IDLE_RELEASE_TTL_MS as usize,
        )? as u64;
        let idle_release_ttl = Duration::from_millis(idle_ms);
        if crate::accounts::now_ms().checked_add(idle_ms).is_none()
            || idle_release_ttl
                .checked_mul(2)
                .and_then(|retention| std::time::Instant::now().checked_add(retention))
                .is_none()
        {
            return Err("TEALSTREET_IDLE_RELEASE_TTL_MS is out of range".into());
        }
        let threads = std::thread::available_parallelism().map_or(2, usize::from);
        let router_lease_ms = number("TEALSTREET_ROUTER_LEASE_MS", 90_000)?;
        if !(20_000..=3_600_000).contains(&router_lease_ms) {
            return Err("TEALSTREET_ROUTER_LEASE_MS must be between 20000 and 3600000".into());
        }
        let router_lease = crate::router_lease::Config::parse(
            var("TEALSTREET_ROUTER_BOX_ID"),
            var("TEALSTREET_BOX"),
            u64::try_from(router_lease_ms)
                .map_err(|_| "TEALSTREET_ROUTER_LEASE_MS is out of range")?,
            var("TEALSTREET_ROUTER_LEASE_ENFORCE").as_deref(),
            var("TEALSTREET_ROUTER_LEASE_ENABLE_GRACE_UNTIL").as_deref(),
        )?;
        let box_lease = crate::box_lease::Mode::parse(
            var("TEALSTREET_BOX_LEASE").as_deref(),
            router_lease.box_id.as_deref(),
        )?;
        let postgres_lease = crate::postgres_lease::config(
            var("TEALSTREET_POSTGRES_LEASE").as_deref(),
            var("TEALSTREET_LEASE_DATABASE_URL").as_deref(),
            var("TEALSTREET_LEASE_DATABASE_CA").as_deref(),
            router_lease.box_id.as_deref(),
        )?;
        Ok(Self {
            port: u16::try_from(number("TEALSTREET_PORT", 23456)?)
                .map_err(|_| "TEALSTREET_PORT is out of range".to_owned())?,
            region: var("CONNECT_REGION"),
            release: release_label(var("TEALSTREET_RELEASE")),
            engine_threads: number("TEALSTREET_ENGINE_THREADS", threads)?,
            max_connections: number("TEALSTREET_MAX_CONNECTIONS", 4096)?,
            max_public_per_ip: 8,
            idle_timeout: Duration::from_secs(30),
            resume_grace: Duration::from_secs(60),
            account_flush: Duration::from_millis(60),
            router_lease,
            box_lease,
            postgres_lease,
            idle_release_ttl,
            access: crate::access::Config::parse(
                var("TEALSTREET_ACCESS_TEAM_DOMAIN").as_deref(),
                var("TEALSTREET_ACCESS_AUD").as_deref(),
            ),
        })
    }
}

/// Startup-only deployment control. Changing it uses the same image and the
/// existing drain/restart path; it does not change a live process's environment.
pub(crate) fn delegated_order_frames_from_env() -> Result<bool, String> {
    parse_delegated_order_frames(
        std::env::var("TEALSTREET_DELEGATED_ORDER_FRAMES")
            .ok()
            .as_deref(),
    )
}

fn parse_delegated_order_frames(value: Option<&str>) -> Result<bool, String> {
    parse_switch("TEALSTREET_DELEGATED_ORDER_FRAMES", value)
}

/// TEAL-835: whether a DELEGATED resident may maintain Auto SL itself. Startup-only, like
/// `TEALSTREET_DELEGATED_ORDER_FRAMES`; on by default (Sam, 2026-12-18), `0` turns it off. It
/// writes only once a client reports its whole risk policy (TEAL-656).
pub(crate) fn resident_auto_stop_from_env() -> Result<bool, String> {
    parse_resident_auto_stop(
        std::env::var("TEALSTREET_RESIDENT_AUTO_STOP")
            .ok()
            .as_deref(),
    )
}

/// Whether grids may start, resume or be restored on this box. Startup-only, and off by default
/// until traders can start grids (lead, 2026-12-30). The default goes back to on in the same
/// release: a server without it could not bring grids back after a restart. Grids already
/// running are left alone: a drain stops those.
pub(crate) fn grid_starts_from_env() -> Result<bool, String> {
    parse_grid_starts(std::env::var("TEALSTREET_GRID_STARTS").ok().as_deref())
}

fn parse_grid_starts(value: Option<&str>) -> Result<bool, String> {
    parse_switch("TEALSTREET_GRID_STARTS", value)
}

fn parse_resident_auto_stop(value: Option<&str>) -> Result<bool, String> {
    match value {
        None | Some("") => Ok(true),
        value => parse_switch("TEALSTREET_RESIDENT_AUTO_STOP", value),
    }
}

fn parse_switch(name: &str, value: Option<&str>) -> Result<bool, String> {
    match value {
        None | Some("" | "0") => Ok(false),
        Some("1") => Ok(true),
        Some(_) => Err(format!("{name} must be 0 or 1")),
    }
}

fn release_label(value: Option<String>) -> Option<String> {
    let trimmed = value.as_deref()?.trim();
    (!trimmed.is_empty()
        && !["undefined", "null", "unknown"]
            .iter()
            .any(|placeholder| trimmed.eq_ignore_ascii_case(placeholder)))
    .then(|| trimmed.to_owned())
}

#[cfg(test)]
mod tests {
    use super::{
        FlowstackLimits, ResidentLimits, parse_delegated_order_frames, parse_grid_starts,
        parse_resident_auto_stop, release_label,
    };

    #[test]
    fn resident_limits_use_defaults_or_strict_positive_overrides() {
        let defaults = ResidentLimits::from_vars(|_| None).unwrap();
        assert_eq!((defaults.per_user, defaults.per_box), (64, 4096));
        let empty = ResidentLimits::from_vars(|_| Some(String::new())).unwrap();
        assert_eq!((empty.per_user, empty.per_box), (64, 4096));
        let configured = ResidentLimits::from_vars(|name| {
            Some(
                if name.ends_with("PER_USER") {
                    "3"
                } else {
                    "12"
                }
                .into(),
            )
        })
        .unwrap();
        assert_eq!((configured.per_user, configured.per_box), (3, 12));
        for name in [
            "TEALSTREET_DELEGATED_RESIDENTS_PER_USER",
            "TEALSTREET_DELEGATED_RESIDENTS_PER_BOX",
        ] {
            for value in ["0", "-1", "1.5", " 2", "2 ", "18446744073709551616"] {
                let error = ResidentLimits::from_vars(|key| (key == name).then(|| value.into()))
                    .unwrap_err();
                assert_eq!(error, format!("{name} must be a positive integer"));
            }
        }
    }

    #[test]
    fn hyperliquid_stream_proxies_are_strict_and_empty_means_direct() {
        let free = |proxies, limit| {
            super::hyperliquid_streams(proxies, limit).map(|streams| streams.health().free)
        };
        assert_eq!(free(None, None), Ok(None));
        assert_eq!(free(Some(""), Some("")), Ok(None));
        assert_eq!(
            free(Some("10.20.0.10:8443, 10.20.0.3:8443"), None),
            Ok(Some(20))
        );
        assert_eq!(free(Some("10.20.0.10:8443"), Some("7")), Ok(Some(7)));
        for proxies in ["10.20.0.10", "host:8443", "10.20.0.3:8443,10.20.0.3:8443"] {
            assert!(free(Some(proxies), None).is_err(), "{proxies}");
        }
        for limit in ["0", "15", "x"] {
            assert!(free(None, Some(limit)).is_err(), "{limit}");
        }
    }

    #[test]
    fn flowstack_limits_use_defaults_or_strict_positive_overrides() {
        let limits = |per_box, per_app, per_user| {
            Ok(FlowstackLimits {
                per_box,
                per_app,
                per_user,
                ..Default::default()
            })
        };
        assert_eq!(FlowstackLimits::from_vars(|_| None), limits(20, 5, 2));
        assert_eq!(
            FlowstackLimits::from_vars(|_| Some(String::new())),
            limits(20, 5, 2)
        );
        let configured = |name: &str| {
            let value = match name.rsplit('_').next() {
                Some("BOX") => "50",
                Some("APP") => "7",
                Some("USER") => "3",
                _ => return None,
            };
            Some(value.into())
        };
        assert_eq!(FlowstackLimits::from_vars(configured), limits(50, 7, 3));
        for (per_app, per_user, share) in [(5, 2, 2), (5, 5, 4), (5, 9, 4), (2, 2, 1), (1, 2, 1)] {
            let limits = FlowstackLimits {
                per_box: 20,
                per_app,
                per_user,
                ..Default::default()
            };
            assert_eq!(limits.user_share(), share);
        }
        for value in ["0", "-1", "1.5", " 2", "off"] {
            assert!(FlowstackLimits::from_vars(|_| Some(value.into())).is_err());
        }
    }

    #[test]
    fn flowstack_exchanges_default_to_hyperliquid_and_extend_by_config() {
        let parsed = |value: Option<&str>| {
            FlowstackLimits::from_vars(|name| {
                (name == "TEALSTREET_FLOWSTACK_EXCHANGES")
                    .then(|| value.map(str::to_owned))
                    .flatten()
            })
        };
        for unset in [None, Some("")] {
            let limits = parsed(unset).unwrap();
            assert_eq!(limits.exchange_refusal("hyperliquid"), None);
            for refused in ["hyperliquidspot", "bybit", "okx", "Hyperliquid", ""] {
                assert_eq!(
                    limits.exchange_refusal(refused).as_deref(),
                    Some("This app supports Hyperliquid only")
                );
            }
        }
        let limits = parsed(Some("hyperliquid, bybit")).unwrap();
        assert_eq!(limits.exchange_refusal("bybit"), None);
        assert_eq!(
            limits.exchange_refusal("okx").as_deref(),
            Some("This app supports Hyperliquid, bybit only")
        );
        let limits = parsed(Some("hyperliquid,hyperliquidspot")).unwrap();
        for allowed in ["hyperliquid", "hyperliquidspot"] {
            assert_eq!(limits.exchange_refusal(allowed), None);
        }
        for invalid in ["hyperliquid,", "nowhere", ","] {
            assert!(parsed(Some(invalid)).is_err(), "{invalid}");
        }
    }

    #[test]
    fn order_frame_runtime_control_is_default_off_and_strict() {
        for (value, expected) in [
            (None, Ok(false)),
            (Some(""), Ok(false)),
            (Some("0"), Ok(false)),
            (Some("1"), Ok(true)),
            (
                Some("invalid"),
                Err("TEALSTREET_DELEGATED_ORDER_FRAMES must be 0 or 1".into()),
            ),
        ] {
            assert_eq!(parse_delegated_order_frames(value), expected, "{value:?}");
        }
        for value in ["true", "false", "on", "off", " 1", "1 ", "2"] {
            assert!(parse_delegated_order_frames(Some(value)).is_err());
        }
    }

    #[test]
    fn grid_starts_are_default_off_and_strict() {
        for (value, expected) in [
            // Flipped from on (lead, 2026-12-30), until traders can start grids.
            (None, false),
            (Some(""), false),
            (Some("0"), false),
            (Some("1"), true),
        ] {
            assert_eq!(parse_grid_starts(value), Ok(expected), "{value:?}");
        }
        for value in ["true", "off", " 0", "2"] {
            assert!(parse_grid_starts(Some(value)).is_err());
        }
    }

    #[test]
    fn resident_auto_stop_is_default_on_and_strict() {
        const NAME: &str = "TEALSTREET_RESIDENT_AUTO_STOP";
        for (value, expected) in [
            (None, true),
            (Some(""), true),
            (Some("0"), false),
            (Some("1"), true),
        ] {
            assert_eq!(parse_resident_auto_stop(value), Ok(expected), "{value:?}");
        }
        for value in ["true", "off", " 0", "2"] {
            assert_eq!(
                parse_resident_auto_stop(Some(value)),
                Err(format!("{NAME} must be 0 or 1"))
            );
        }
    }

    #[test]
    fn release_uses_the_image_revision_without_placeholder_strings() {
        assert_eq!(
            release_label(Some(" fb652156d52 ".into())).as_deref(),
            Some("fb652156d52")
        );
        assert_eq!(release_label(None), None);
        for value in ["", " ", "undefined", "null", "unknown", " Undefined "] {
            assert_eq!(release_label(Some(value.into())), None, "{value}");
        }
    }
}
