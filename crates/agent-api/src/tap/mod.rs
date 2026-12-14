//! Signed agent requests (TAP / Web Bot Auth / Visa TAP) — port of chat-bridge `src/tap/`.
//!
//! - [`digest`]: RFC 9530 Content-Digest checking.
//! - [`keys`]: JWK parsing, RFC 7638 thumbprints and verification (Ed25519, RSA-PSS/SHA-512, ES256, PS384).
//! - [`sig`]: RFC 9421 signature-base construction and strict Signature / Signature-Input parsing.
//! - [`directory`]: key-directory resolution, SSRF-guarded fetch, in-process cache and fetch budget.
//! - [`verify`]: the profile check (tags, window, coverage, Signature-Agent, Content-Digest, signature, Visa nonce).
//! - [`test_agent`]: our committed public test signer's JWKS at
//!   `/.well-known/http-message-signatures-directory`.
//! - [`hints`]: `GET /agent/hints?slot=head|body`, the in-page hints include.
//!
//! TAP is a LABEL and a rate tier, never a gate: every non-`verified` outcome is treated exactly
//! like unsigned traffic.

use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::atomic::AtomicU64;

use axum::Router;
use axum::routing::any;

use crate::site_channel::RateLimiter;
use crate::state::AppState;

pub mod digest;
pub mod directory;
pub mod hints;
pub mod keys;
pub mod sig;
pub mod test_agent;
pub mod verify;

pub use verify::{
    SignedBody, TapOutcome, TapResult, VerifyOptions, earns_rate_tier, has_signature,
    public_url_for, verify_agent_signature,
};

/// TAP settings (chat-bridge `config.tap` + the site public URL the gateway paths are checked
/// against). All env variables are optional; defaults reproduce chat-bridge.
#[derive(Clone, Debug)]
pub struct TapConfig {
    /// `TAP_CLOCK_SKEW_SECONDS` (default 60): allowed difference between signer clock and ours.
    pub clock_skew_seconds: i64,
    /// `TAP_WBA_MAX_WINDOW_SECONDS` (default 86400).
    pub web_bot_auth_max_window_seconds: i64,
    /// `TAP_VISA_MAX_WINDOW_SECONDS` (default 480).
    pub visa_max_window_seconds: i64,
    /// `TAP_DIRECTORY_CACHE_SECONDS` (default 3600).
    pub directory_cache_seconds: i64,
    /// `TAP_DIRECTORY_NEGATIVE_CACHE_SECONDS` (default 300).
    pub directory_negative_cache_seconds: i64,
    /// `TAP_DIRECTORY_FETCHES_PER_MINUTE` (default 30).
    pub directory_fetches_per_minute: usize,
    /// `TAP_DIRECTORY_FETCHES_PER_IP` (default 5, sliding window 600 s).
    pub directory_fetches_per_ip: usize,
    /// `TAP_DIRECTORY_CACHE_MAX_ENTRIES` (default 256).
    pub directory_cache_max_entries: usize,
    /// `TAP_MAX_BODY_BYTES` (default 64 KiB).
    pub max_body_bytes: usize,
    /// `TAP_RATE_MULTIPLIER` (default 3).
    pub rate_multiplier: i64,
    /// `TAP_TIER_HOSTS` (default `chatgpt.com`).
    pub tier_hosts: Vec<String>,
    /// `TAP_ALLOW_INSECURE_DIRECTORY_HOSTS` — LOCAL TESTS ONLY, never set in k8s.
    pub allow_insecure_directory_hosts: Vec<String>,
    /// `TAP_FETCH_TIMEOUT_MS` (default 5000).
    pub fetch_timeout_ms: u64,
    /// `TAP_FETCH_MAX_BYTES` (default 64 KiB).
    pub fetch_max_bytes: usize,
}

impl Default for TapConfig {
    fn default() -> Self {
        Self {
            clock_skew_seconds: 60,
            web_bot_auth_max_window_seconds: 86_400,
            visa_max_window_seconds: 480,
            directory_cache_seconds: 3_600,
            directory_negative_cache_seconds: 300,
            directory_fetches_per_minute: 30,
            directory_fetches_per_ip: 5,
            directory_cache_max_entries: 256,
            max_body_bytes: 64 * 1024,
            rate_multiplier: 3,
            tier_hosts: vec!["chatgpt.com".to_string()],
            allow_insecure_directory_hosts: Vec::new(),
            fetch_timeout_ms: 5_000,
            fetch_max_bytes: 64 * 1024,
        }
    }
}

fn host_list(trimmed: &impl Fn(&str) -> Option<String>, name: &str, default: &str) -> Vec<String> {
    let raw = trimmed(name).unwrap_or_else(|| default.to_string());
    crate::config::split_list(&raw)
        .into_iter()
        .map(|s| s.to_ascii_lowercase())
        .collect()
}

impl TapConfig {
    pub fn from_lookup(trimmed: &impl Fn(&str) -> Option<String>) -> anyhow::Result<Self> {
        let d = Self::default();
        let cfg = Self {
            clock_skew_seconds: crate::config::number(
                trimmed,
                "TAP_CLOCK_SKEW_SECONDS",
                d.clock_skew_seconds,
            )?,
            web_bot_auth_max_window_seconds: crate::config::number(
                trimmed,
                "TAP_WBA_MAX_WINDOW_SECONDS",
                d.web_bot_auth_max_window_seconds,
            )?,
            visa_max_window_seconds: crate::config::number(
                trimmed,
                "TAP_VISA_MAX_WINDOW_SECONDS",
                d.visa_max_window_seconds,
            )?,
            directory_cache_seconds: crate::config::number(
                trimmed,
                "TAP_DIRECTORY_CACHE_SECONDS",
                d.directory_cache_seconds,
            )?,
            directory_negative_cache_seconds: crate::config::number(
                trimmed,
                "TAP_DIRECTORY_NEGATIVE_CACHE_SECONDS",
                d.directory_negative_cache_seconds,
            )?,
            directory_fetches_per_minute: crate::config::number(
                trimmed,
                "TAP_DIRECTORY_FETCHES_PER_MINUTE",
                d.directory_fetches_per_minute,
            )?,
            directory_fetches_per_ip: crate::config::number(
                trimmed,
                "TAP_DIRECTORY_FETCHES_PER_IP",
                d.directory_fetches_per_ip,
            )?,
            directory_cache_max_entries: crate::config::number(
                trimmed,
                "TAP_DIRECTORY_CACHE_MAX_ENTRIES",
                d.directory_cache_max_entries,
            )?,
            max_body_bytes: crate::config::number(trimmed, "TAP_MAX_BODY_BYTES", d.max_body_bytes)?,
            rate_multiplier: crate::config::number(
                trimmed,
                "TAP_RATE_MULTIPLIER",
                d.rate_multiplier,
            )?,
            tier_hosts: host_list(trimmed, "TAP_TIER_HOSTS", "chatgpt.com"),
            allow_insecure_directory_hosts: host_list(
                trimmed,
                "TAP_ALLOW_INSECURE_DIRECTORY_HOSTS",
                "",
            ),
            fetch_timeout_ms: crate::config::number(
                trimmed,
                "TAP_FETCH_TIMEOUT_MS",
                d.fetch_timeout_ms,
            )?,
            fetch_max_bytes: crate::config::number(
                trimmed,
                "TAP_FETCH_MAX_BYTES",
                d.fetch_max_bytes,
            )?,
        };
        if cfg.clock_skew_seconds < 0 {
            anyhow::bail!("TAP_CLOCK_SKEW_SECONDS must not be negative");
        }
        if cfg.directory_cache_max_entries < 1 {
            anyhow::bail!("TAP_DIRECTORY_CACHE_MAX_ENTRIES must be at least 1");
        }
        Ok(cfg)
    }
}

#[derive(Default)]
pub struct DirCache {
    pub ok: Vec<directory::Directory>,
    pub failed: Vec<directory::Directory>,
}

#[derive(Default)]
pub struct FetchBudget {
    pub window_start_ms: i64,
    pub count: usize,
}

/// Per-process TAP state: directory caches (positives and failures separately, LRU per map),
/// the global per-minute fetch budget, and the shared sliding-window limiter.
#[derive(Default)]
pub struct TapState {
    pub limiter: RateLimiter,
    pub dir_cache: Mutex<DirCache>,
    pub fetch_budget: Mutex<FetchBudget>,
    /// Directory URLs with a fetch in flight: `(generation, watch)`. A second concurrent request
    /// waits for the first fetch instead of spending the per-network/per-minute budget on the same
    /// URL (chat-bridge's `inflight` map); the generation stops a slow/cancelled owner from
    /// releasing a newer owner's claim.
    pub dir_inflight: Mutex<HashMap<String, (u64, tokio::sync::watch::Sender<bool>)>>,
    /// Monotonic token for [`dir_inflight`] claims.
    pub dir_generation: AtomicU64,
}

pub fn routes() -> Router<AppState> {
    Router::new()
        .route(
            "/.well-known/http-message-signatures-directory",
            any(test_agent::handle_directory),
        )
        .route("/agent/hints", any(hints::handle_hints))
}
