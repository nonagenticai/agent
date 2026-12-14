//! UCP discovery and negotiation (port of chat-bridge `src/ucp/profile.ts`).
//!
//! - `GET /.well-known/ucp` — our BUSINESS profile.
//! - `GET /ucp-test-agent/profile.json` — our committed test PLATFORM profile.
//!
//! Every API request names its platform profile in `UCP-Agent: profile="https://…"`. The business
//! fetches it through the SSRF guard and intersects capabilities. Errors are transport errors with
//! the spec's codes:
//!   400 invalid_profile_url   header missing/unparsable, not https, not fetchable
//!   424 profile_unreachable   fetch failed (timeout, non-2xx, refused address)
//!   422 profile_malformed     not JSON, no `ucp` object, no dated version
//!   422 version_unsupported   the platform's version is not ours
//! and an empty intersection for the operation's capability is the 200
//! `capabilities_incompatible` business outcome.

use std::collections::{BTreeMap, BTreeSet};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};

use super::UcpConfig;
use crate::http_sf::{Bare, Member, parse_dictionary};
use crate::site_channel::{RATE_WINDOW_SECONDS, check_fetchable_url, safe_fetch_json};
use crate::state::AppState;

pub const UCP_PATHS: [&str; 3] = ["/.well-known/ucp", "/ucp", "/ucp-test-agent/profile.json"];

pub const CAP_CHECKOUT: &str = "dev.ucp.shopping.checkout";
pub const CAP_SEARCH: &str = "dev.ucp.shopping.catalog.search";
pub const CAP_LOOKUP: &str = "dev.ucp.shopping.catalog.lookup";

/// One platform's profile document as fetched and validated.
#[derive(Clone, Debug)]
pub struct PlatformProfile {
    pub url: String,
    pub version: String,
    /// Capability name → versions the platform declares.
    pub capabilities: BTreeMap<String, BTreeSet<String>>,
    /// A display name for the operator (`name` at the top level or in `ucp`), or `None`.
    pub name: Option<String>,
}

pub fn ucp_endpoint(cfg: &UcpConfig) -> String {
    format!("{}/ucp", cfg.site_public_url)
}

fn capability_entries(version: &str) -> Value {
    json!({
        "dev.ucp.shopping.checkout": [{
            "version": version,
            "spec": format!("https://ucp.dev/{version}/specification/shopping/checkout"),
            "schema": format!("https://ucp.dev/{version}/schemas/shopping/checkout.json"),
        }],
        "dev.ucp.shopping.catalog.search": [{
            "version": version,
            "spec": format!("https://ucp.dev/{version}/specification/shopping/catalog/search"),
            "schema": format!("https://ucp.dev/{version}/schemas/shopping/catalog_search.json"),
        }],
        "dev.ucp.shopping.catalog.lookup": [{
            "version": version,
            "spec": format!("https://ucp.dev/{version}/specification/shopping/catalog/lookup"),
            "schema": format!("https://ucp.dev/{version}/schemas/shopping/catalog_lookup.json"),
        }],
    })
}

/// Our business profile: no `dev.ucp.shopping.order` capability (that is order webhooks, and this
/// business sends none) and empty payment handlers (every item is free).
pub fn business_profile(cfg: &UcpConfig) -> Value {
    let v = &cfg.version;
    json!({
        "ucp": {
            "version": v,
            "services": {
                "dev.ucp.shopping": [{
                    "version": v,
                    "spec": format!("https://ucp.dev/{v}/specification/overview/"),
                    "transport": "rest",
                    "endpoint": ucp_endpoint(cfg),
                    "schema": format!("https://ucp.dev/{v}/services/shopping/rest.openapi.json"),
                }]
            },
            "capabilities": capability_entries(v),
            "payment_handlers": {},
        }
    })
}

const TEST_AGENT_PROFILE: &str = include_str!("test-agent/profile.json");

/// Our committed test platform profile with the protocol version substituted.
pub fn test_agent_profile(cfg: &UcpConfig) -> Value {
    let raw = TEST_AGENT_PROFILE.replace("{{VERSION}}", &cfg.version);
    serde_json::from_str(&raw).expect("the committed UCP test platform profile is valid JSON")
}

#[derive(Clone, Debug)]
pub struct UcpError {
    pub status: u16,
    pub code: &'static str,
    pub content: String,
}

impl UcpError {
    pub fn new(status: u16, code: &'static str, content: impl Into<String>) -> Self {
        Self {
            status,
            code,
            content: content.into(),
        }
    }
}

/// `UCP-Agent: profile="https://…"` (RFC 8941 Dictionary). A `version` member, or parameter on
/// `profile`, is honoured as an early version check.
pub fn parse_ucp_agent(
    header: Option<&str>,
    cfg: &UcpConfig,
) -> Result<(String, Option<String>), UcpError> {
    let Some(header) = header else {
        return Err(UcpError::new(
            400,
            "invalid_profile_url",
            "UCP-Agent header is required: profile=\"https://…\"",
        ));
    };
    let dict = parse_dictionary(header).map_err(|_| {
        UcpError::new(
            400,
            "invalid_profile_url",
            "UCP-Agent is not an RFC 8941 dictionary",
        )
    })?;
    let Some(member) = dict.get("profile") else {
        return Err(UcpError::new(
            400,
            "invalid_profile_url",
            "UCP-Agent needs a profile member with a quoted URL",
        ));
    };
    let (profile, item_params) = match member {
        Member::Item(item) => match &item.value {
            Bare::String(s) => (s.clone(), &item.params),
            _ => {
                return Err(UcpError::new(
                    400,
                    "invalid_profile_url",
                    "UCP-Agent needs a profile member with a quoted URL",
                ));
            }
        },
        Member::InnerList { .. } => {
            return Err(UcpError::new(
                400,
                "invalid_profile_url",
                "UCP-Agent needs a profile member with a quoted URL",
            ));
        }
    };
    // It is stored in an indexed key (ucp_checkouts.agent_profile, and the idempotency scope), so
    // an unbounded header value could exceed the btree row limit and turn a request into a 500.
    if profile.len() > 2_048 {
        return Err(UcpError::new(
            400,
            "invalid_profile_url",
            "profile URL is too long (at most 2048 bytes)",
        ));
    }
    check_fetchable_url(&profile, &cfg.allow_insecure_profile_hosts).map_err(|e| {
        UcpError::new(
            400,
            "invalid_profile_url",
            format!("profile URL refused: {}", e.message()),
        )
    })?;
    let v_param = item_params
        .iter()
        .find(|(k, _)| k == "version")
        .and_then(|(_, v)| v.as_str());
    let v_member = dict
        .get("version")
        .and_then(|m| m.value())
        .and_then(Bare::as_str);
    let version = v_param.or(v_member).map(str::to_string);
    Ok((profile, version))
}

fn is_date(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() == 10
        && b[..4].iter().all(u8::is_ascii_digit)
        && b[4] == b'-'
        && b[5..7].iter().all(u8::is_ascii_digit)
        && b[7] == b'-'
        && b[8..].iter().all(u8::is_ascii_digit)
}

fn sanitize_name(raw: &str) -> Option<String> {
    let cleaned: String = raw
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let collapsed = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    let trimmed: String = collapsed.trim().chars().take(60).collect();
    (!trimmed.is_empty()).then_some(trimmed)
}

/// Parse and validate a platform profile document. Deliberately lenient in ONE place: a platform
/// profile without `services` / `payment_handlers` is accepted as long as `ucp.version` is a date
/// and `ucp.capabilities`, when present, is a map of arrays (the conformance suite's own mock
/// platform profile omits both).
pub fn parse_platform_profile(url: &str, body: &Value) -> Result<PlatformProfile, UcpError> {
    let Some(obj) = body.as_object() else {
        return Err(UcpError::new(
            422,
            "profile_malformed",
            "platform profile is not a JSON object",
        ));
    };
    let Some(ucp) = obj.get("ucp").and_then(Value::as_object) else {
        return Err(UcpError::new(
            422,
            "profile_malformed",
            "platform profile has no `ucp` object",
        ));
    };
    let Some(version) = ucp.get("version").and_then(Value::as_str) else {
        return Err(UcpError::new(
            422,
            "profile_malformed",
            "platform profile `ucp.version` is not a YYYY-MM-DD release",
        ));
    };
    if !is_date(version) {
        return Err(UcpError::new(
            422,
            "profile_malformed",
            "platform profile `ucp.version` is not a YYYY-MM-DD release",
        ));
    }
    let mut capabilities: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    if let Some(caps) = ucp.get("capabilities") {
        let Some(caps_obj) = caps.as_object() else {
            return Err(UcpError::new(
                422,
                "profile_malformed",
                "`ucp.capabilities` is not a map",
            ));
        };
        for (name, entries) in caps_obj {
            let Some(array) = entries.as_array() else {
                return Err(UcpError::new(
                    422,
                    "profile_malformed",
                    format!(
                        "capability {} is not an array",
                        name.chars().take(80).collect::<String>()
                    ),
                ));
            };
            let mut versions = BTreeSet::new();
            for entry in array {
                if let Some(v) = entry
                    .as_object()
                    .and_then(|o| o.get("version"))
                    .and_then(Value::as_str)
                {
                    versions.insert(v.to_string());
                }
            }
            capabilities.insert(name.clone(), versions);
        }
    }
    let raw_name = obj
        .get("name")
        .and_then(Value::as_str)
        .or_else(|| ucp.get("name").and_then(Value::as_str));
    let name = raw_name.and_then(sanitize_name);
    Ok(PlatformProfile {
        url: url.to_string(),
        version: version.to_string(),
        capabilities,
        name,
    })
}

/// One cached platform-profile answer (positive or negative).
#[derive(Clone, Debug)]
pub struct CachedProfile {
    pub url: String,
    pub at_ms: i64,
    pub ttl_ms: i64,
    pub profile: Option<PlatformProfile>,
    pub error: Option<UcpError>,
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn remember(st: &AppState, entry: CachedProfile) {
    let max = st.cfg.ucp.profile_cache_max_entries.max(1);
    let mut cache = st
        .ucp
        .profile_cache
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    cache.entries.retain(|e| e.url != entry.url);
    cache.entries.push(entry);
    while cache.entries.len() > max {
        cache.entries.remove(0);
    }
}

/// Load a platform profile from cache or its URL. A positive answer is cached per its
/// Cache-Control clamped to `[min, max]`; a failure is cached `profile_negative_cache_seconds`, so
/// a dead or hostile profile costs one fetch a minute however often it is named. `ip_hash` meters
/// UNCACHED fetches per network on top of the global per-minute ceiling.
pub async fn load_platform_profile(
    st: &AppState,
    url: &str,
    ip_hash: &str,
) -> Result<PlatformProfile, UcpError> {
    let cfg = &st.cfg.ucp;
    let now = now_ms();
    {
        let cache = st
            .ucp
            .profile_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(hit) = cache.entries.iter().find(|e| e.url == url)
            && now - hit.at_ms < hit.ttl_ms
        {
            if let Some(err) = &hit.error {
                return Err(err.clone());
            }
            if let Some(profile) = &hit.profile {
                return Ok(profile.clone());
            }
        }
    }
    if !st.ucp.limiter.allow(
        "ucp-profile",
        ip_hash,
        cfg.profile_fetches_per_ip,
        RATE_WINDOW_SECONDS,
    ) {
        return Err(UcpError::new(
            429,
            "rate_limited",
            "too many new platform profiles from this network; try again later",
        ));
    }
    {
        let mut budget = st
            .ucp
            .fetch_budget
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if now - budget.window_start_ms >= 60_000 {
            budget.window_start_ms = now;
            budget.count = 0;
        }
        if budget.count >= cfg.profile_fetches_per_minute {
            // Not cached: a burst of strangers must not pin a real platform's error.
            return Err(UcpError::new(
                424,
                "profile_unreachable",
                "platform profile could not be fetched right now; retry shortly",
            ));
        }
        budget.count += 1;
    }
    let fetched = match safe_fetch_json(
        url,
        &st.cfg.connector_policy,
        &cfg.allow_insecure_profile_hosts,
        "application/json",
        cfg.fetch_timeout_ms,
        cfg.fetch_max_bytes,
    )
    .await
    {
        Ok(f) => f,
        Err(e) => {
            let msg = e.message().to_string();
            let err = if msg.contains("not JSON") || msg.contains("content-type") {
                UcpError::new(422, "profile_malformed", format!("platform profile {msg}"))
            } else {
                UcpError::new(
                    424,
                    "profile_unreachable",
                    format!(
                        "platform profile could not be fetched: {}",
                        if e.is_refused() {
                            msg
                        } else {
                            "network error".to_string()
                        }
                    ),
                )
            };
            remember(
                st,
                CachedProfile {
                    url: url.to_string(),
                    at_ms: now,
                    ttl_ms: cfg.profile_negative_cache_seconds * 1000,
                    profile: None,
                    error: Some(err.clone()),
                },
            );
            return Err(err);
        }
    };
    let profile = match parse_platform_profile(url, &fetched.body) {
        Ok(p) => p,
        Err(e) => {
            remember(
                st,
                CachedProfile {
                    url: url.to_string(),
                    at_ms: now,
                    ttl_ms: cfg.profile_negative_cache_seconds * 1000,
                    profile: None,
                    error: Some(e.clone()),
                },
            );
            return Err(e);
        }
    };
    let ttl = fetched
        .max_age_seconds
        .unwrap_or(300)
        .clamp(cfg.profile_cache_min_seconds, cfg.profile_cache_max_seconds);
    remember(
        st,
        CachedProfile {
            url: url.to_string(),
            at_ms: now,
            ttl_ms: ttl * 1000,
            profile: Some(profile.clone()),
            error: None,
        },
    );
    Ok(profile)
}

/// The version check and the intersection: our capabilities that the platform declares at our
/// version. Throws 422 `version_unsupported`; returns the active map otherwise (possibly empty).
pub fn negotiate(
    cfg: &UcpConfig,
    profile: &PlatformProfile,
    header_version: Option<&str>,
) -> Result<serde_json::Map<String, Value>, UcpError> {
    for v in [header_version, Some(profile.version.as_str())]
        .into_iter()
        .flatten()
    {
        if v != cfg.version.as_str() {
            return Err(UcpError::new(
                422,
                "version_unsupported",
                format!(
                    "Version {} is not supported. This business implements version {}.",
                    v.chars().take(20).collect::<String>(),
                    cfg.version
                ),
            ));
        }
    }
    let mut active = serde_json::Map::new();
    for name in [CAP_CHECKOUT, CAP_SEARCH, CAP_LOOKUP] {
        if profile
            .capabilities
            .get(name)
            .is_some_and(|versions| versions.contains(&cfg.version))
        {
            active.insert(name.to_string(), json!([{"version": cfg.version}]));
        }
    }
    Ok(active)
}

/// Test seam: clear the profile cache and budget on one app state.
pub fn reset_profile_cache(st: &AppState) {
    let mut cache = st
        .ucp
        .profile_cache
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    cache.entries.clear();
    drop(cache);
    let mut budget = st
        .ucp
        .fetch_budget
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    budget.window_start_ms = 0;
    budget.count = 0;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg() -> UcpConfig {
        UcpConfig::from_lookup(&|_: &str| None::<String>, "https://nonagentic.ai").unwrap()
    }

    #[test]
    fn ucp_agent_parses_and_refuses_bad_urls() {
        let c = cfg();
        assert_eq!(
            parse_ucp_agent(Some(r#"profile="https://agent.example/profile.json""#), &c).unwrap(),
            ("https://agent.example/profile.json".to_string(), None)
        );
        assert_eq!(
            parse_ucp_agent(
                Some(r#"profile="https://a.example/p";version="2026-08-25""#),
                &c
            )
            .unwrap()
            .1
            .as_deref(),
            Some("2026-08-25")
        );
        for h in [
            None,
            Some(""),
            Some("profile=https://a.example"),
            Some(r#""just a string""#),
            Some(r#"profile="http://a.example/p""#),
            Some(r#"profile="https://u:p@a.example/p""#),
            Some(r#"profile="https://10.0.0.1/p""#),
            Some(r#"profile="https://a.example:8443/p""#),
            Some(r#"profile="not a url""#),
        ] {
            let e = parse_ucp_agent(h, &c).unwrap_err();
            assert_eq!((e.status, e.code), (400, "invalid_profile_url"), "{h:?}");
        }
        let long = format!(r#"profile="https://a.example/{}""#, "x".repeat(2_100));
        let e = parse_ucp_agent(Some(long.as_str()), &c).unwrap_err();
        assert_eq!((e.status, e.code), (400, "invalid_profile_url"));
    }

    #[test]
    fn the_test_profile_negotiates_all_three_capabilities() {
        let c = cfg();
        let body = test_agent_profile(&c);
        let p = parse_platform_profile("https://nonagentic.ai/ucp-test-agent/profile.json", &body)
            .unwrap();
        assert_eq!(p.name.as_deref(), Some("Non-Agentic UCP test platform"));
        let active = negotiate(&c, &p, None).unwrap();
        let mut keys: Vec<_> = active.keys().cloned().collect();
        keys.sort();
        assert_eq!(keys, vec![CAP_LOOKUP, CAP_SEARCH, CAP_CHECKOUT]);
    }

    #[test]
    fn malformed_profiles_and_versions_are_refused() {
        let c = cfg();
        for body in [
            json!(null),
            json!([]),
            json!("x"),
            json!({}),
            json!({"ucp": []}),
            json!({"ucp": {"version": "draft"}}),
            json!({"ucp": {"version": "2026-08-25", "capabilities": []}}),
            json!({"ucp": {"version": "2026-08-25", "capabilities": {"dev.ucp.shopping.checkout": {}}}}),
        ] {
            let e = parse_platform_profile("https://a.example/p", &body).unwrap_err();
            assert_eq!((e.status, e.code), (422, "profile_malformed"), "{body}");
        }
        let p = parse_platform_profile(
            "https://a.example/p",
            &json!({"ucp": {"version": "2026-04-08", "capabilities": {}}}),
        )
        .unwrap();
        let e = negotiate(&c, &p, None).unwrap_err();
        assert_eq!((e.status, e.code), (422, "version_unsupported"));
        let ok = parse_platform_profile("https://a.example/p", &test_agent_profile(&c)).unwrap();
        let e = negotiate(&c, &ok, Some("2099-01-01")).unwrap_err();
        assert_eq!((e.status, e.code), (422, "version_unsupported"));
    }

    #[test]
    fn a_hostile_name_is_flattened_and_bounded() {
        let raw = format!("x\n\u{0000}{}", "y".repeat(200));
        let p = parse_platform_profile(
            "https://a.example/p",
            &json!({"name": raw, "ucp": {"version": "2026-08-25"}}),
        )
        .unwrap();
        let name = p.name.unwrap();
        assert!(name.chars().count() <= 60);
        assert!(!name.chars().any(|c| c.is_control()));
    }

    #[test]
    fn business_profile_has_no_order_capability_and_no_payment_handlers() {
        let c = cfg();
        let p = business_profile(&c);
        assert_eq!(
            p["ucp"]["services"]["dev.ucp.shopping"][0]["endpoint"],
            "https://nonagentic.ai/ucp"
        );
        assert!(
            p["ucp"]["capabilities"]
                .get("dev.ucp.shopping.order")
                .is_none()
        );
        assert_eq!(p["ucp"]["payment_handlers"], json!({}));
    }
}
