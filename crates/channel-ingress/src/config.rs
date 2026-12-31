//! `channel-ingress` configuration. Every variable is read once at boot; a malformed value fails the boot by name
//! (never echoing a value), and a missing required variable names itself.
//!
//! | Variable | Default | Meaning |
//! |---|---|---|
//! | `INGRESS_BIND` | `0.0.0.0:8110` | listen address (HTTP) |
//! | `INGRESS_ROUTES_FILE` | required | path to the JSON route table |
//! | `INGRESS_ROUTES_RELOAD_S` | `10` | re-read interval; `0` disables hot reload |
//! | `INGRESS_TRUSTED_CIDRS` | empty (off) | optional Telegram IP allow-list (comma/space separated CIDRs) |
//! | `INGRESS_RATE_PER_IP_BURST` | `120` | per-IP token bucket capacity |
//! | `INGRESS_RATE_PER_IP_PER_SEC` | `60` | per-IP refill per second |
//! | `INGRESS_RATE_PER_BINDING_BURST` | `60` | per-binding token bucket capacity |
//! | `INGRESS_RATE_PER_BINDING_PER_SEC` | `30` | per-binding refill per second |
//! | `INGRESS_DEDUPE_TTL_S` | `3600` | `update_id` dedupe lifetime |
//! | `INGRESS_DEDUPE_MAX` | `10000` | `update_id` dedupe entry bound |
//! | `INGRESS_UPSTREAM_TIMEOUT_S` | `30` | one product forwarding call |
//! | `LOG_FORMAT` | `json` | `json` or `pretty` |
use std::path::PathBuf;
use std::time::Duration;

use anyhow::anyhow;

use crate::cidr::TrustedCidrs;
use crate::limits::RateConfig;

pub const DEFAULT_BIND: &str = "0.0.0.0:8110";
pub const DEFAULT_ROUTES_RELOAD_S: u64 = 10;
pub const DEFAULT_RATE_PER_IP_BURST: u32 = 120;
pub const DEFAULT_RATE_PER_IP_PER_SEC: f64 = 60.0;
pub const DEFAULT_RATE_PER_BINDING_BURST: u32 = 60;
pub const DEFAULT_RATE_PER_BINDING_PER_SEC: f64 = 30.0;
pub const DEFAULT_DEDUPE_TTL_S: u64 = 3600;
pub const DEFAULT_DEDUPE_MAX: usize = 10_000;
pub const DEFAULT_UPSTREAM_TIMEOUT_S: u64 = 30;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LogFormat {
    Json,
    Pretty,
}

#[derive(Clone, Debug)]
pub struct Config {
    pub bind: String,
    pub routes_file: PathBuf,
    /// `None` = no periodic re-read.
    pub routes_reload: Option<Duration>,
    pub trusted_cidrs: TrustedCidrs,
    pub rate: RateConfig,
    pub dedupe_ttl: Duration,
    pub dedupe_max: usize,
    pub upstream_timeout: Duration,
    pub log_format: LogFormat,
}

impl Config {
    pub fn from_env() -> anyhow::Result<Self> {
        Self::from_lookup(|k| std::env::var(k).ok())
    }

    pub fn from_lookup(get: impl Fn(&str) -> Option<String>) -> anyhow::Result<Self> {
        let trimmed = |k: &str| {
            get(k)
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty())
        };
        let routes_file = trimmed("INGRESS_ROUTES_FILE")
            .ok_or_else(|| anyhow!("INGRESS_ROUTES_FILE is required"))?;
        let reload_s = number(
            &trimmed,
            "INGRESS_ROUTES_RELOAD_S",
            DEFAULT_ROUTES_RELOAD_S,
            0,
        )?;
        let trusted_cidrs =
            TrustedCidrs::parse(trimmed("INGRESS_TRUSTED_CIDRS").as_deref().unwrap_or(""))
                .map_err(|e| anyhow!("INGRESS_TRUSTED_CIDRS: {e}"))?;
        let ip_burst = number(
            &trimmed,
            "INGRESS_RATE_PER_IP_BURST",
            u64::from(DEFAULT_RATE_PER_IP_BURST),
            1,
        )?;
        let ip_per_sec = rate(
            &trimmed,
            "INGRESS_RATE_PER_IP_PER_SEC",
            DEFAULT_RATE_PER_IP_PER_SEC,
        )?;
        let binding_burst = number(
            &trimmed,
            "INGRESS_RATE_PER_BINDING_BURST",
            u64::from(DEFAULT_RATE_PER_BINDING_BURST),
            1,
        )?;
        let binding_per_sec = rate(
            &trimmed,
            "INGRESS_RATE_PER_BINDING_PER_SEC",
            DEFAULT_RATE_PER_BINDING_PER_SEC,
        )?;
        let dedupe_ttl_s = number(&trimmed, "INGRESS_DEDUPE_TTL_S", DEFAULT_DEDUPE_TTL_S, 1)?;
        let dedupe_max = number(&trimmed, "INGRESS_DEDUPE_MAX", DEFAULT_DEDUPE_MAX as u64, 1)?;
        let upstream_timeout_s = number(
            &trimmed,
            "INGRESS_UPSTREAM_TIMEOUT_S",
            DEFAULT_UPSTREAM_TIMEOUT_S,
            1,
        )?;
        let log_format = match trimmed("LOG_FORMAT")
            .map(|v| v.to_ascii_lowercase())
            .as_deref()
        {
            None | Some("json") => LogFormat::Json,
            Some("pretty") => LogFormat::Pretty,
            Some(_) => anyhow::bail!("LOG_FORMAT must be json or pretty"),
        };
        Ok(Self {
            bind: trimmed("INGRESS_BIND").unwrap_or_else(|| DEFAULT_BIND.to_string()),
            routes_file: PathBuf::from(routes_file),
            routes_reload: (reload_s > 0).then(|| Duration::from_secs(reload_s)),
            trusted_cidrs,
            rate: RateConfig {
                ip_burst: ip_burst as u32,
                ip_per_sec,
                binding_burst: binding_burst as u32,
                binding_per_sec,
            },
            dedupe_ttl: Duration::from_secs(dedupe_ttl_s),
            dedupe_max: dedupe_max as usize,
            upstream_timeout: Duration::from_secs(upstream_timeout_s),
            log_format,
        })
    }
}

/// A bounded integer variable: absent → `default`; unparseable or below `min` → an error naming the key.
fn number(
    trimmed: &impl Fn(&str) -> Option<String>,
    key: &str,
    default: u64,
    min: u64,
) -> anyhow::Result<u64> {
    let Some(raw) = trimmed(key) else {
        return Ok(default);
    };
    let n: u64 = raw
        .parse()
        .map_err(|_| anyhow!("{key} must be an integer"))?;
    if n < min {
        anyhow::bail!("{key} must be at least {min}");
    }
    if n > u64::from(u32::MAX) && (key.ends_with("_BURST") || key.ends_with("_MAX")) {
        anyhow::bail!("{key} is too large");
    }
    Ok(n)
}

/// A positive finite rate (tokens per second).
fn rate(trimmed: &impl Fn(&str) -> Option<String>, key: &str, default: f64) -> anyhow::Result<f64> {
    let Some(raw) = trimmed(key) else {
        return Ok(default);
    };
    let v: f64 = raw.parse().map_err(|_| anyhow!("{key} must be a number"))?;
    if !v.is_finite() || v <= 0.0 {
        anyhow::bail!("{key} must be a positive number");
    }
    Ok(v)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn only(k: &'static str, v: &'static str) -> impl Fn(&str) -> Option<String> {
        move |x| (x == k).then(|| v.to_string())
    }

    fn with_routes() -> impl Fn(&str) -> Option<String> {
        only("INGRESS_ROUTES_FILE", "/etc/channel-ingress/routes.json")
    }

    #[test]
    fn defaults_apply_when_only_the_routes_file_is_set() {
        let c = Config::from_lookup(with_routes()).unwrap();
        assert_eq!(c.bind, "0.0.0.0:8110");
        assert_eq!(
            c.routes_file,
            PathBuf::from("/etc/channel-ingress/routes.json")
        );
        assert_eq!(c.routes_reload, Some(Duration::from_secs(10)));
        assert!(c.trusted_cidrs.is_empty());
        assert_eq!(c.rate.ip_burst, 120);
        assert_eq!(c.rate.ip_per_sec, 60.0);
        assert_eq!(c.rate.binding_burst, 60);
        assert_eq!(c.rate.binding_per_sec, 30.0);
        assert_eq!(c.dedupe_ttl, Duration::from_secs(3600));
        assert_eq!(c.dedupe_max, 10_000);
        assert_eq!(c.upstream_timeout, Duration::from_secs(30));
        assert_eq!(c.log_format, LogFormat::Json);
    }

    #[test]
    fn a_missing_routes_file_names_the_variable() {
        let err = Config::from_lookup(|_| None).unwrap_err().to_string();
        assert!(err.contains("INGRESS_ROUTES_FILE is required"), "{err}");
    }

    #[test]
    fn overrides_parse_and_zero_reload_disables_it() {
        let c = Config::from_lookup(|k| match k {
            "INGRESS_ROUTES_FILE" => Some("/tmp/r.json".into()),
            "INGRESS_BIND" => Some("127.0.0.1:9001".into()),
            "INGRESS_ROUTES_RELOAD_S" => Some("0".into()),
            "INGRESS_TRUSTED_CIDRS" => Some("203.0.113.0/24, 2001:db8::/32".into()),
            "INGRESS_RATE_PER_IP_BURST" => Some("5".into()),
            "INGRESS_RATE_PER_IP_PER_SEC" => Some("0.5".into()),
            "INGRESS_RATE_PER_BINDING_BURST" => Some("3".into()),
            "INGRESS_RATE_PER_BINDING_PER_SEC" => Some("2.5".into()),
            "INGRESS_DEDUPE_TTL_S" => Some("60".into()),
            "INGRESS_DEDUPE_MAX" => Some("42".into()),
            "INGRESS_UPSTREAM_TIMEOUT_S" => Some("7".into()),
            "LOG_FORMAT" => Some("pretty".into()),
            _ => None,
        })
        .unwrap();
        assert_eq!(c.bind, "127.0.0.1:9001");
        assert!(c.routes_reload.is_none());
        assert!(!c.trusted_cidrs.is_empty());
        assert!(c.trusted_cidrs.allows("203.0.113.9".parse().unwrap()));
        assert_eq!(c.rate.ip_burst, 5);
        assert_eq!(c.rate.ip_per_sec, 0.5);
        assert_eq!(c.rate.binding_burst, 3);
        assert_eq!(c.rate.binding_per_sec, 2.5);
        assert_eq!(c.dedupe_ttl, Duration::from_secs(60));
        assert_eq!(c.dedupe_max, 42);
        assert_eq!(c.upstream_timeout, Duration::from_secs(7));
        assert_eq!(c.log_format, LogFormat::Pretty);
    }

    #[test]
    fn malformed_values_fail_by_name() {
        for (key, value) in [
            ("INGRESS_ROUTES_RELOAD_S", "soon"),
            ("INGRESS_RATE_PER_IP_BURST", "0"),
            ("INGRESS_RATE_PER_IP_PER_SEC", "-1"),
            ("INGRESS_RATE_PER_IP_PER_SEC", "NaN"),
            ("INGRESS_RATE_PER_BINDING_BURST", "x"),
            ("INGRESS_DEDUPE_TTL_S", "0"),
            ("INGRESS_DEDUPE_MAX", "0"),
            ("INGRESS_UPSTREAM_TIMEOUT_S", "0"),
            ("LOG_FORMAT", "xml"),
            ("INGRESS_TRUSTED_CIDRS", "nope/24"),
        ] {
            let err = Config::from_lookup(move |k| {
                if k == "INGRESS_ROUTES_FILE" {
                    Some("/tmp/r.json".into())
                } else if k == key {
                    Some(value.to_string())
                } else {
                    None
                }
            })
            .unwrap_err()
            .to_string();
            assert!(err.contains(key), "{key}={value}: {err}");
        }
    }
}
