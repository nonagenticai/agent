//! Universal Commerce Protocol (UCP release 2026-08-25, REST) — port of chat-bridge `src/ucp/`:
//! the free Common Practice ebook as a zero-price checkout.
//!
//! - [`profile`]: the business profile (`/.well-known/ucp`), our committed test platform profile
//!   (`/ucp-test-agent/profile.json`), `UCP-Agent` parsing, platform-profile fetch/cache and
//!   capability negotiation.
//! - [`catalog`]: the catalogue (`catalog.search` / `catalog.lookup`): eight free editions, 0 EUR.
//! - [`checkout`]: create/get/update/cancel/complete; each completed zero-price checkout writes
//!   exactly one order row (`ucp_orders`), atomically with the checkout's completion.
//! - [`idempotency`]: the optional `Idempotency-Key` (claim-then-run, replay the stored answer,
//!   409 for a different body or an in-flight key, transient answers released).
//! - [`router`]: the two profile documents and every `/ucp/*` API path.

use std::sync::Mutex;

use axum::Router;
use axum::routing::any;

use crate::site_channel::RateLimiter;
use crate::state::AppState;

pub mod catalog;
pub mod checkout;
pub mod idempotency;
pub mod profile;
pub mod router;

pub use profile::{PlatformProfile, UcpError};

/// UCP settings (chat-bridge `config.ucp` + the site public URL the business profile names).
#[derive(Clone, Debug)]
pub struct UcpConfig {
    /// The one protocol release this business implements.
    pub version: String,
    /// The public site origin, no trailing slash (chat-bridge `config.agent.siteUrl` /
    /// `poppy.publicBaseUrl`): the business profile's endpoint and every legal URL are built
    /// from it, never the request's Host.
    pub site_public_url: String,
    /// `UCP_CHECKOUT_TTL_SECONDS` (default 6 h).
    pub checkout_ttl_seconds: i64,
    /// `UCP_IDEMPOTENCY_TTL_SECONDS` (default 24 h).
    pub idempotency_ttl_seconds: i64,
    /// `UCP_MAX_BODY_BYTES` (default 64 KiB).
    pub max_body_bytes: usize,
    /// `UCP_PROFILE_CACHE_MIN_SECONDS` / `_MAX_SECONDS` (default 60 / 3600).
    pub profile_cache_min_seconds: i64,
    pub profile_cache_max_seconds: i64,
    /// `UCP_PROFILE_NEGATIVE_CACHE_SECONDS` (default 60).
    pub profile_negative_cache_seconds: i64,
    /// `UCP_PROFILE_FETCHES_PER_MINUTE` (default 30).
    pub profile_fetches_per_minute: usize,
    /// `UCP_PROFILE_CACHE_MAX_ENTRIES` (default 256).
    pub profile_cache_max_entries: usize,
    /// `UCP_RATE_REQUESTS_PER_IP` (default 120, sliding window 600 s).
    pub requests_per_ip: i64,
    /// `UCP_RATE_CHECKOUTS_PER_IP` (default 8).
    pub checkouts_per_ip: i64,
    /// `UCP_RATE_COMPLETIONS_PER_IP` (default 5).
    pub completions_per_ip: i64,
    /// `UCP_RATE_PROFILE_FETCHES_PER_IP` (default 10).
    pub profile_fetches_per_ip: i64,
    /// `UCP_AVAILABLE_LANGS` (default the eight published editions). The editions the operator
    /// publishes; there is no live book-fulfillment readiness feed in this service yet.
    pub available_langs: Vec<String>,
    /// `UCP_ALLOW_INSECURE_PROFILE_HOSTS` — LOCAL TESTS ONLY, never set in k8s.
    pub allow_insecure_profile_hosts: Vec<String>,
    /// `UCP_FETCH_TIMEOUT_MS` (default 5000).
    pub fetch_timeout_ms: u64,
    /// `UCP_FETCH_MAX_BYTES` (default 64 KiB).
    pub fetch_max_bytes: usize,
}

pub const UCP_VERSION: &str = "2026-08-25";

impl UcpConfig {
    pub fn from_lookup(
        trimmed: &impl Fn(&str) -> Option<String>,
        site_public_url: &str,
    ) -> anyhow::Result<Self> {
        let allow_insecure = trimmed("UCP_ALLOW_INSECURE_PROFILE_HOSTS")
            .map(|v| {
                crate::config::split_list(&v)
                    .into_iter()
                    .map(|s| s.to_ascii_lowercase())
                    .collect()
            })
            .unwrap_or_default();
        let available_langs: Vec<String> = match trimmed("UCP_AVAILABLE_LANGS") {
            Some(raw) => {
                let langs: Vec<String> = crate::config::split_list(&raw)
                    .into_iter()
                    .map(|s| s.to_ascii_lowercase())
                    .collect();
                if langs.is_empty() {
                    anyhow::bail!("UCP_AVAILABLE_LANGS must name at least one edition");
                }
                for lang in &langs {
                    if !catalog::is_ebook_lang(lang) {
                        anyhow::bail!("UCP_AVAILABLE_LANGS names an unknown edition: {lang}");
                    }
                }
                langs
            }
            None => catalog::EBOOK_LANGS.iter().map(|l| l.to_string()).collect(),
        };
        let cfg = Self {
            version: UCP_VERSION.to_string(),
            site_public_url: site_public_url.trim_end_matches('/').to_string(),
            checkout_ttl_seconds: crate::config::number::<i64>(
                trimmed,
                "UCP_CHECKOUT_TTL_SECONDS",
                6 * 3600,
            )?,
            idempotency_ttl_seconds: crate::config::number::<i64>(
                trimmed,
                "UCP_IDEMPOTENCY_TTL_SECONDS",
                24 * 3600,
            )?,
            max_body_bytes: crate::config::number::<usize>(
                trimmed,
                "UCP_MAX_BODY_BYTES",
                64 * 1024usize,
            )?,
            profile_cache_min_seconds: crate::config::number::<i64>(
                trimmed,
                "UCP_PROFILE_CACHE_MIN_SECONDS",
                60,
            )?,
            profile_cache_max_seconds: crate::config::number::<i64>(
                trimmed,
                "UCP_PROFILE_CACHE_MAX_SECONDS",
                3_600,
            )?,
            profile_negative_cache_seconds: crate::config::number::<i64>(
                trimmed,
                "UCP_PROFILE_NEGATIVE_CACHE_SECONDS",
                60,
            )?,
            profile_fetches_per_minute: crate::config::number::<usize>(
                trimmed,
                "UCP_PROFILE_FETCHES_PER_MINUTE",
                30,
            )?,
            profile_cache_max_entries: crate::config::number::<usize>(
                trimmed,
                "UCP_PROFILE_CACHE_MAX_ENTRIES",
                256usize,
            )?,
            requests_per_ip: crate::config::number::<i64>(
                trimmed,
                "UCP_RATE_REQUESTS_PER_IP",
                120,
            )?,
            checkouts_per_ip: crate::config::number::<i64>(
                trimmed,
                "UCP_RATE_CHECKOUTS_PER_IP",
                8,
            )?,
            completions_per_ip: crate::config::number::<i64>(
                trimmed,
                "UCP_RATE_COMPLETIONS_PER_IP",
                5,
            )?,
            profile_fetches_per_ip: crate::config::number::<i64>(
                trimmed,
                "UCP_RATE_PROFILE_FETCHES_PER_IP",
                10,
            )?,
            available_langs,
            allow_insecure_profile_hosts: allow_insecure,
            fetch_timeout_ms: crate::config::number::<u64>(
                trimmed,
                "UCP_FETCH_TIMEOUT_MS",
                5_000u64,
            )?,
            fetch_max_bytes: crate::config::number::<usize>(
                trimmed,
                "UCP_FETCH_MAX_BYTES",
                64 * 1024usize,
            )?,
        };
        if cfg.checkout_ttl_seconds < 1 || cfg.idempotency_ttl_seconds < 1 {
            anyhow::bail!(
                "UCP_CHECKOUT_TTL_SECONDS and UCP_IDEMPOTENCY_TTL_SECONDS must be at least 1"
            );
        }
        if cfg.profile_cache_max_entries < 1 {
            anyhow::bail!("UCP_PROFILE_CACHE_MAX_ENTRIES must be at least 1");
        }
        if cfg.profile_cache_min_seconds < 1
            || cfg.profile_cache_max_seconds < cfg.profile_cache_min_seconds
        {
            anyhow::bail!(
                "UCP_PROFILE_CACHE_MIN_SECONDS must be at least 1 and no greater than UCP_PROFILE_CACHE_MAX_SECONDS"
            );
        }
        Ok(cfg)
    }
}

/// In-process platform-profile cache (chat-bridge `src/ucp/profile.ts`): the URL is
/// attacker-chosen, so a table would let anyone add rows by naming new profiles; the map is capped
/// in entries and a failure is cached too.
#[derive(Default)]
pub struct ProfileCache {
    pub entries: Vec<profile::CachedProfile>,
}

#[derive(Default)]
pub struct UcpBudget {
    pub window_start_ms: i64,
    pub count: usize,
}

/// Per-process UCP state.
#[derive(Default)]
pub struct UcpState {
    pub limiter: RateLimiter,
    pub profile_cache: Mutex<ProfileCache>,
    pub fetch_budget: Mutex<UcpBudget>,
}

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/.well-known/ucp", any(router::handle_business_profile))
        .route(
            "/ucp-test-agent/profile.json",
            any(router::handle_test_profile),
        )
        .route("/ucp", any(router::handle_api))
        .route("/ucp/{*rest}", any(router::handle_api))
}
