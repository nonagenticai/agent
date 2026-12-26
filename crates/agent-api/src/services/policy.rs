//! The tenant-service destination policy (tenant-services v1 `destination-policy.json`).
//!
//! This is deliberately separate from [`crate::netguard`]'s webhook/connector and source guards: it
//! allows HTTPS private, tailnet, IPv6 ULA, `*.internal` and `api.nonagentic.ai` destinations while
//! still refusing loopback, link-local/metadata, unspecified, multicast, URL credentials and
//! redirects. The existing guards are unchanged. The low-level address and hostname primitives
//! (`netguard::bare_host`, `netguard::is_public`) are reused so the two policies cannot drift on URL parsing.
//!
//! DNS is resolved once, every answer is checked, and the HTTP client is pinned to a checked address
//! through `reqwest::ClientBuilder::resolve`, so a second lookup (rebinding) cannot reach a refused
//! address before the socket opens. Redirects are never followed.
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::time::Duration;

use reqwest::Url;

use crate::netguard;

/// A destination refusal: the contract `reason_code`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Refusal(pub &'static str);

impl Refusal {
    pub fn code(self) -> &'static str {
        self.0
    }
}

/// Why an endpoint could not be admitted for a call (a refused address/URL versus an unresolvable name).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Admission {
    /// The policy refused the URL or one of its resolved addresses.
    Refused(&'static str),
    /// The host name did not resolve (`unresolved_host`).
    Unresolved,
    /// The socket or the HTTP client could not be built (after admission).
    Unreachable,
}

impl Admission {
    pub fn refused_reason(self) -> Option<&'static str> {
        match self {
            Admission::Refused(r) => Some(r),
            Admission::Unresolved | Admission::Unreachable => None,
        }
    }
}

fn host_is_exact_api(host: &str) -> bool {
    host.trim_end_matches('.')
        .eq_ignore_ascii_case("api.nonagentic.ai")
}

fn host_is_internal(host: &str) -> bool {
    let h = host.trim_end_matches('.').to_ascii_lowercase();
    h.ends_with(".internal")
}

/// The URL's host without IPv6 brackets, lower-cased and with trailing dots trimmed (`netguard::bare_host`
/// plus the `trim trailing dots` host rule).
fn normalized_host(url: &Url) -> String {
    netguard::bare_host(url)
        .trim_end_matches('.')
        .to_ascii_lowercase()
}

/// `ipv4_mapped_ipv6: evaluate_as_ipv4` and `NAT64 64:ff9b::/96 evaluated as its embedded IPv4 address`:
/// normalize an IPv4-mapped or NAT64 IPv6 address to IPv4 first.
fn normalize(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return IpAddr::V4(v4);
            }
            let s = v6.segments();
            if s[0] == 0x0064 && s[1] == 0xff9b && s[2..6] == [0, 0, 0, 0] {
                return IpAddr::V4(Ipv4Addr::new(
                    (s[6] >> 8) as u8,
                    s[6] as u8,
                    (s[7] >> 8) as u8,
                    s[7] as u8,
                ));
            }
            IpAddr::V6(v6)
        }
        v4 => v4,
    }
}

/// `refuse_rules` of destination-policy.json, in contract order (cidr, reason_code). The vector and
/// reason-code tests assert this table equals the contract's `refuse_rules`.
const REFUSE_RULES: &[(&str, &str)] = &[
    ("127.0.0.0/8", "loopback"),
    ("::1/128", "loopback"),
    ("169.254.0.0/16", "link_local"),
    ("fe80::/10", "link_local"),
    ("fd00:ec2::254/128", "ipv6_metadata"),
    ("0.0.0.0/8", "unspecified"),
    ("::/128", "unspecified"),
    ("224.0.0.0/4", "multicast"),
    ("ff00::/8", "multicast"),
    ("192.0.0.0/24", "not_public"),
    ("192.0.2.0/24", "not_public"),
    ("192.88.99.0/24", "not_public"),
    ("198.18.0.0/15", "not_public"),
    ("198.51.100.0/24", "not_public"),
    ("203.0.113.0/24", "not_public"),
    ("240.0.0.0/4", "not_public"),
    ("::/96", "not_public"),
    ("100::/64", "not_public"),
    ("2001::/32", "not_public"),
    ("2001:db8::/32", "not_public"),
    ("2002::/16", "not_public"),
    ("fec0::/10", "not_public"),
];

/// Every reason code this policy can emit outside the debug-only test loopback hatch, and the contract
/// table every one of them must be declared in.
#[cfg(test)]
const EMITTED_REASON_CODES: &[&str] = &[
    "allowed_api_nonagentic",
    "allowed_internal_suffix",
    "allowed_ipv6_ula",
    "allowed_private_rfc1918",
    "allowed_public_unicast",
    "allowed_tailscale",
    "credentials_in_url",
    "dns_rebinding",
    "host_not_allowed",
    "insecure_scheme",
    "invalid_url",
    "ipv6_metadata",
    "link_local",
    "loopback",
    "multicast",
    "not_public",
    "redirect_not_allowed",
    "unresolved_host",
    "unspecified",
];

fn cidr_matches(ip: IpAddr, cidr: &str) -> bool {
    let Some((net, prefix)) = cidr.split_once('/') else {
        return false;
    };
    let Ok(prefix) = prefix.parse::<u8>() else {
        return false;
    };
    let Ok(net) = net.parse::<IpAddr>() else {
        return false;
    };
    match (ip, net) {
        (IpAddr::V4(a), IpAddr::V4(b)) => in_v4(a, b.octets(), prefix),
        (IpAddr::V6(a), IpAddr::V6(b)) => in_v6(a, b, prefix),
        _ => false,
    }
}

fn in_v4(ip: Ipv4Addr, net: [u8; 4], prefix: u8) -> bool {
    let mask = if prefix == 0 {
        0
    } else {
        u32::MAX << (32 - u32::from(prefix))
    };
    (u32::from(ip) & mask) == (u32::from(Ipv4Addr::from(net)) & mask)
}

fn in_v6(ip: Ipv6Addr, net: Ipv6Addr, prefix: u8) -> bool {
    let mask = if prefix == 0 {
        0u128
    } else {
        u128::MAX << (128 - u32::from(prefix))
    };
    (u128::from(ip) & mask) == (u128::from(net) & mask)
}

/// `refuse_precedence`: refuse rules first (`refuse_rules` in destination-policy.json), IPv4-mapped IPv6
/// evaluated as IPv4 and NAT64 evaluated as its embedded IPv4 address.
fn refused_ip(ip: IpAddr) -> Option<&'static str> {
    let ip = normalize(ip);
    REFUSE_RULES
        .iter()
        .find(|(cidr, _)| cidr_matches(ip, cidr))
        .map(|(_, reason)| *reason)
}

fn allowed_ip_reason(ip: IpAddr) -> Result<&'static str, &'static str> {
    let ip = normalize(ip);
    if let Some(r) = refused_ip(ip) {
        return Err(r);
    }
    match ip {
        IpAddr::V4(v4) => {
            if in_v4(v4, [10, 0, 0, 0], 8)
                || in_v4(v4, [172, 16, 0, 0], 12)
                || in_v4(v4, [192, 168, 0, 0], 16)
            {
                return Ok("allowed_private_rfc1918");
            }
            if in_v4(v4, [100, 64, 0, 0], 10) {
                return Ok("allowed_tailscale");
            }
            if netguard::is_public(IpAddr::V4(v4)) {
                return Ok("allowed_public_unicast");
            }
            Err("not_public")
        }
        IpAddr::V6(v6) => {
            if in_v6(v6, "fc00::".parse().expect("valid literal"), 7) {
                return Ok("allowed_ipv6_ula");
            }
            if netguard::is_public(IpAddr::V6(v6)) {
                return Ok("allowed_public_unicast");
            }
            Err("not_public")
        }
    }
}

fn check_host_addrs(host: &str, addrs: &[IpAddr]) -> Result<&'static str, Refusal> {
    if addrs.is_empty() {
        return Err(Refusal("unresolved_host"));
    }
    let mut first_reason = None;
    for ip in addrs {
        match allowed_ip_reason(*ip) {
            Ok(r) => first_reason.get_or_insert(r),
            Err(r) => return Err(Refusal(r)),
        };
    }
    if host_is_exact_api(host) {
        return Ok("allowed_api_nonagentic");
    }
    if host_is_internal(host) {
        return Ok("allowed_internal_suffix");
    }
    Ok(first_reason.unwrap_or("allowed_public_unicast"))
}

/// Test-only: admit an HTTP/HTTPS loopback fake on `port`. A no-op in release builds; production
/// always applies the contract destination policy.
pub fn allow_test_loopback_port(port: u16) {
    #[cfg(debug_assertions)]
    test_loopback::allow(port);
    #[cfg(not(debug_assertions))]
    let _ = port;
}

/// Test-only: register an exact hostname -> resolved addresses mapping for the slot-sync destination
/// check (debug builds only; a no-op in release). Mirrors [`allow_test_loopback_port`]: an offline
/// test can make a "public-looking" hostname resolve to a private address.
pub fn allow_test_host_resolution(host: &str, ips: &[IpAddr]) {
    #[cfg(debug_assertions)]
    test_hosts::allow(host, ips);
    #[cfg(not(debug_assertions))]
    let _ = (host, ips);
}

/// Test-only: register a hostname whose DNS lookup fails (debug builds only; a no-op in release).
pub fn fail_test_host_resolution(host: &str) {
    #[cfg(debug_assertions)]
    test_hosts::fail(host);
    #[cfg(not(debug_assertions))]
    let _ = host;
}

/// Test-only probe invoked when the slot-sync resolver runs for a hostname (debug builds only). An
/// integration test can observe the transaction state at that exact moment.
pub fn set_test_host_resolution_probe<F, Fut>(probe: F)
where
    F: Fn(String) -> Fut + Send + Sync + 'static,
    Fut: std::future::Future<Output = ()> + Send + 'static,
{
    #[cfg(debug_assertions)]
    test_hosts::set_probe(probe);
    #[cfg(not(debug_assertions))]
    {
        let _ = probe;
    }
}

/// Run the registered test probe, when any (debug builds only).
pub(crate) async fn run_test_host_resolution_probe(host: &str) {
    #[cfg(debug_assertions)]
    test_hosts::run_probe(host).await;
    #[cfg(not(debug_assertions))]
    let _ = host;
}

/// Test-only hostname resolution for the slot-sync destination check (debug builds only). An explicit
/// registration wins; RFC 2606 reserved documentation/test names (`*.example`, `*.test`, `*.invalid`)
/// resolve to a public address so offline fixtures that mean "a public provider" stay deterministic.
#[cfg(debug_assertions)]
mod test_hosts {
    use std::collections::HashMap;
    use std::future::Future;
    use std::net::{IpAddr, Ipv4Addr};
    use std::pin::Pin;
    use std::sync::{Arc, Mutex, OnceLock};

    type Probe = Arc<dyn Fn(String) -> Pin<Box<dyn Future<Output = ()> + Send>> + Send + Sync>;

    fn map() -> &'static Mutex<HashMap<String, Option<Vec<IpAddr>>>> {
        static MAP: OnceLock<Mutex<HashMap<String, Option<Vec<IpAddr>>>>> = OnceLock::new();
        MAP.get_or_init(|| Mutex::new(HashMap::new()))
    }

    fn probe_slot() -> &'static Mutex<Vec<Probe>> {
        static PROBE: OnceLock<Mutex<Vec<Probe>>> = OnceLock::new();
        PROBE.get_or_init(|| Mutex::new(Vec::new()))
    }

    fn norm(host: &str) -> String {
        host.trim().trim_end_matches('.').to_ascii_lowercase()
    }

    pub fn allow(host: &str, ips: &[IpAddr]) {
        map()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(norm(host), Some(ips.to_vec()));
    }

    pub fn fail(host: &str) {
        map()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(norm(host), None);
    }

    pub fn set_probe<F, Fut>(probe: F)
    where
        F: Fn(String) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        let boxed: Probe = Arc::new(
            move |host: String| -> Pin<Box<dyn Future<Output = ()> + Send>> {
                Box::pin(probe(host))
            },
        );
        probe_slot()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(boxed);
    }

    pub async fn run_probe(host: &str) {
        // Snapshot the probes under the lock and await them with the lock released: probes run
        // concurrently in one process (one per test) and each filters on its own host.
        let probes = probe_slot()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        for p in probes {
            p(host.to_string()).await;
        }
    }

    pub fn resolve(host: &str) -> Option<Option<Vec<IpAddr>>> {
        let h = norm(host);
        if let Some(ips) = map()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&h)
        {
            return Some(ips.clone());
        }
        if is_reserved_example_name(&h) {
            return Some(Some(vec![IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34))]));
        }
        None
    }

    /// The RFC 2606 reserved documentation/test names: the `*.example`/`*.test`/`*.invalid`
    /// suffixes and the `example.com` / `example.net` / `example.org` domains (and subdomains).
    fn is_reserved_example_name(h: &str) -> bool {
        h == "example.com"
            || h.ends_with(".example.com")
            || h == "example.net"
            || h.ends_with(".example.net")
            || h == "example.org"
            || h.ends_with(".example.org")
            || h.ends_with(".example")
            || h.ends_with(".test")
            || h.ends_with(".invalid")
    }
}

/// The debug test mapping of `host` (release builds: `None`). `Some(None)` is a forced DNS failure.
pub(crate) fn test_host_resolution(host: &str) -> Option<Option<Vec<IpAddr>>> {
    #[cfg(debug_assertions)]
    {
        test_hosts::resolve(host)
    }
    #[cfg(not(debug_assertions))]
    {
        let _ = host;
        None
    }
}

/// Resolve `host:port` with the system resolver (the same `tokio::net::lookup_host` the destination
/// admission uses), returning every answer: an empty list stays `Some(vec![])`, only a DNS error or
/// timeout is `None`.
pub(crate) async fn lookup_host_addrs(
    host: &str,
    port: u16,
    timeout: Duration,
) -> Option<Vec<IpAddr>> {
    let addrs = tokio::time::timeout(timeout, tokio::net::lookup_host((host, port)))
        .await
        .ok()?
        .ok()?;
    Some(addrs.map(|a| a.ip()).collect())
}

/// The debug-only loopback admission used by tests' local HTTP fakes. A local harness may list
/// its fake ports in the debug-only environment variable `TENANT_SERVICES_TEST_LOOPBACK_PORTS`
/// (comma-separated); release builds compile this module out and never read it.
#[cfg(debug_assertions)]
mod test_loopback {
    use std::collections::HashSet;
    use std::sync::{Mutex, OnceLock};

    /// Debug-only env var naming loopback ports admitted for a local harness, e.g. `9653,9654`.
    const ENV_PORTS: &str = "TENANT_SERVICES_TEST_LOOPBACK_PORTS";

    fn env_ports() -> &'static HashSet<u16> {
        static PORTS: OnceLock<HashSet<u16>> = OnceLock::new();
        PORTS.get_or_init(|| {
            std::env::var(ENV_PORTS)
                .unwrap_or_default()
                .split(',')
                .filter_map(|p| p.trim().parse::<u16>().ok())
                .collect()
        })
    }

    fn ports() -> &'static Mutex<HashSet<u16>> {
        static PORTS: OnceLock<Mutex<HashSet<u16>>> = OnceLock::new();
        PORTS.get_or_init(|| Mutex::new(HashSet::new()))
    }

    pub fn allow(port: u16) {
        ports()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(port);
    }

    pub fn allowed(url: &reqwest::Url) -> bool {
        if !matches!(url.scheme(), "http" | "https") {
            return false;
        }
        let host = crate::netguard::bare_host(url);
        let loopback = host
            .parse::<std::net::IpAddr>()
            .map(|ip| ip.is_loopback())
            .unwrap_or_else(|_| host == "localhost" || host.ends_with(".localhost"));
        loopback
            && url.port_or_known_default().is_some_and(|p| {
                env_ports().contains(&p)
                    || ports()
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .contains(&p)
            })
    }
}

/// The destination check used by service validation, probes and runtime calls: the strict contract
/// rules plus the debug-only test loopback admission when a test registered the port.
pub fn check_destination_url(raw: &str) -> Result<Url, Refusal> {
    #[cfg(debug_assertions)]
    if let Ok(url) = Url::parse(raw.trim())
        && test_loopback::allowed(&url)
    {
        return Ok(url);
    }
    check_url_static(raw)
}

/// The static URL rules: HTTPS only, no credentials in the URL, no fragment (a query is allowed and
/// preserved), a non-empty host, and an IP literal's address must pass. Hostnames are checked against
/// their resolved addresses in [`resolve_and_check`].
pub fn check_url_static(raw: &str) -> Result<Url, Refusal> {
    let mut url = Url::parse(raw.trim()).map_err(|_| Refusal("invalid_url"))?;
    if url.scheme() != "https" {
        return Err(Refusal("insecure_scheme"));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(Refusal("credentials_in_url"));
    }
    if url.fragment().is_some() {
        return Err(Refusal("invalid_url"));
    }
    let h = normalized_host(&url);
    if h.is_empty() {
        return Err(Refusal("invalid_url"));
    }
    // Canonicalize a trailing-dot hostname (`model.internal.` -> `model.internal`) so the URL's host
    // and the DNS pin key (`reqwest::ClientBuilder::resolve`) agree.
    if h != netguard::bare_host(&url) {
        url.set_host(Some(&h)).map_err(|_| Refusal("invalid_url"))?;
    }
    match h.parse::<IpAddr>() {
        Ok(ip) => {
            allowed_ip_reason(ip).map_err(Refusal)?;
        }
        Err(_) => {
            if h == "localhost" || h.ends_with(".localhost") {
                return Err(Refusal("loopback"));
            }
            // Only the `.internal` suffix is an allowed internal host name (`allow_host_suffixes`);
            // the bare host `internal` is refused (`refuse_hosts`).
            if h == "internal" {
                return Err(Refusal("host_not_allowed"));
            }
        }
    }
    Ok(url)
}

/// A pure evaluation of the policy for a URL and explicitly supplied address answers (the contract
/// vectors; also useful for tests). `initial` is the admission answer; `connect` simulates a second
/// lookup at connect time and returns `dns_rebinding` when it disagrees with admission in a refused way.
pub fn evaluate(
    raw: &str,
    initial: &[IpAddr],
    connect: Option<&[IpAddr]>,
    response_status: Option<u16>,
) -> Result<&'static str, Refusal> {
    let url = check_url_static(raw)?;
    let host = normalized_host(&url);
    let addr = host.parse::<IpAddr>().ok();
    let addrs: Vec<IpAddr> = match addr {
        Some(ip) => vec![ip],
        None => initial.to_vec(),
    };
    let reason = check_host_addrs(&host, &addrs)?;
    if let Some(connect) = connect {
        for ip in connect {
            if allowed_ip_reason(*ip).is_err() {
                return Err(Refusal("dns_rebinding"));
            }
        }
    }
    if let Some(status) = response_status
        && (300..400).contains(&status)
    {
        return Err(Refusal("redirect_not_allowed"));
    }
    Ok(reason)
}

/// The policy's response-status rule: a 3xx is never followed (`redirect_not_allowed`).
pub fn check_response_status(status: u16) -> Result<(), Refusal> {
    if (300..400).contains(&status) {
        Err(Refusal("redirect_not_allowed"))
    } else {
        Ok(())
    }
}

/// Resolve `host:port`; a lookup failure or an empty answer is `unresolved_host` (`Admission::Unresolved`).
/// In debug builds the test host-resolution mapping (and RFC 2606 example names) answers first so
/// offline fixtures are deterministic.
async fn lookup(host: &str, port: u16, timeout: Duration) -> Result<Vec<IpAddr>, Admission> {
    #[cfg(debug_assertions)]
    match test_host_resolution(host) {
        Some(Some(ips)) if !ips.is_empty() => return Ok(ips),
        Some(_) => return Err(Admission::Unresolved),
        None => {}
    }
    let addrs = tokio::time::timeout(timeout, tokio::net::lookup_host((host, port)))
        .await
        .map_err(|_| Admission::Unresolved)?
        .map_err(|_| Admission::Unresolved)?;
    let ips: Vec<IpAddr> = addrs.map(|a| a.ip()).collect();
    if ips.is_empty() {
        Err(Admission::Unresolved)
    } else {
        Ok(ips)
    }
}

/// Admit `raw`: static URL rules, then resolve the host once and check every answer. Returns the URL,
/// the address to pin and the allow reason. An IP literal needs no DNS.
pub async fn resolve_and_check(
    raw: &str,
    timeout: Duration,
) -> Result<(Url, SocketAddr, &'static str), Admission> {
    let url = check_destination_url(raw).map_err(|r| Admission::Refused(r.code()))?;
    #[cfg(debug_assertions)]
    if test_loopback::allowed(&url) {
        let host = normalized_host(&url);
        let port = url.port_or_known_default().unwrap_or(80);
        let ip = host
            .parse::<IpAddr>()
            .unwrap_or(IpAddr::V4(Ipv4Addr::LOCALHOST));
        return Ok((url, SocketAddr::new(ip, port), "allowed_test_loopback"));
    }
    let host = normalized_host(&url);
    let port = url.port_or_known_default().unwrap_or(443);
    let (ip, reason) = match host.parse::<IpAddr>() {
        Ok(ip) => {
            let reason = allowed_ip_reason(ip).map_err(Admission::Refused)?;
            let reason = if host_is_exact_api(&host) {
                "allowed_api_nonagentic"
            } else if host_is_internal(&host) {
                "allowed_internal_suffix"
            } else {
                reason
            };
            (ip, reason)
        }
        Err(_) => {
            let ips = lookup(&host, port, timeout).await?;
            let reason = check_host_addrs(&host, &ips).map_err(|r| Admission::Refused(r.code()))?;
            (ips[0], reason)
        }
    };
    Ok((url, SocketAddr::new(ip, port), reason))
}

/// A reqwest client for a service destination: no proxy, no redirects, a total `timeout`, and (for a
/// hostname) one lookup whose every answer passed the policy, with the connection pinned to the checked
/// address through `resolve` so no second lookup can rebind it.
pub async fn pinned_client(
    raw: &str,
    timeout: Duration,
) -> Result<(reqwest::Client, Url, &'static str), Admission> {
    let (url, pinned, reason) = resolve_and_check(raw, timeout).await?;
    let host = normalized_host(&url);
    let mut builder = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .timeout(timeout);
    if host.parse::<IpAddr>().is_err() {
        builder = builder.resolve(&host, pinned);
    }
    let client = builder.build().map_err(|_| Admission::Unreachable)?;
    Ok((client, url, reason))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    fn ips(v: Option<&Value>) -> Vec<IpAddr> {
        v.and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .map(|s| s.parse::<IpAddr>().expect("vector address"))
                    .collect()
            })
            .unwrap_or_default()
    }

    fn reason_codes(v: &Value) -> Vec<&str> {
        v["reason_codes"]
            .as_object()
            .expect("reason_codes object")
            .keys()
            .map(String::as_str)
            .collect()
    }

    /// @verify=TSA3.2.1: every destination-policy vector matches the contract's evaluation.
    #[test]
    fn every_destination_policy_vector_matches() {
        let raw = crate::services::DESTINATION_POLICY_JSON;
        let v: Value = serde_json::from_str(raw).expect("destination-policy.json parses");
        let declared = reason_codes(&v);
        let vectors = v["vectors"].as_array().expect("vectors array");
        assert!(!vectors.is_empty());
        let mut checked = 0usize;
        for vector in vectors {
            let id = vector["id"].as_str().unwrap_or("?");
            let url = vector["url"].as_str().expect("url");
            let initial = ips(vector.get("resolved_addresses_initial"));
            let connect = vector
                .get("resolved_addresses_connect")
                .map(|x| ips(Some(x)));
            let status = vector
                .get("response_status")
                .and_then(Value::as_u64)
                .map(|n| n as u16);
            let expected = vector["expected"].as_str().expect("expected");
            let reason = vector["reason_code"].as_str().expect("reason_code");
            assert!(
                declared.contains(&reason),
                "vector {id}: reason code {reason} is not in reason_codes"
            );
            let got = evaluate(url, &initial, connect.as_deref(), status).map_err(Refusal::code);
            match expected {
                "allow" => {
                    assert_eq!(got, Ok(reason), "vector {id}: expected allow {reason}");
                }
                "refuse" => {
                    assert_eq!(got, Err(reason), "vector {id}: expected refuse {reason}");
                }
                other => panic!("vector {id}: unknown expected {other}"),
            }
            checked += 1;
        }
        assert!(checked >= 30, "checked {checked} vectors");
    }

    /// The policy's refuse rule table matches destination-policy.json and every emitted reason code is
    /// declared in its reason_codes.
    #[test]
    fn refuse_rules_and_reason_codes_match_the_contract() {
        let v: Value =
            serde_json::from_str(crate::services::DESTINATION_POLICY_JSON).expect("policy parses");
        let rules: Vec<(&str, &str)> = v["policy"]["refuse_rules"]
            .as_array()
            .expect("refuse_rules")
            .iter()
            .map(|r| {
                (
                    r["cidr"].as_str().expect("cidr"),
                    r["reason_code"].as_str().expect("reason_code"),
                )
            })
            .collect();
        assert_eq!(REFUSE_RULES, rules.as_slice());
        let declared = reason_codes(&v);
        for code in EMITTED_REASON_CODES {
            assert!(
                declared.contains(code),
                "emitted reason code {code} is not in reason_codes"
            );
        }
        // The refuse hosts table also names bare `internal` -> host_not_allowed.
        let hosts = v["policy"]["refuse_hosts"]
            .as_array()
            .expect("refuse_hosts");
        assert!(hosts.iter().any(|h| {
            h["host"].as_str() == Some("internal")
                && h["reason_code"].as_str() == Some("host_not_allowed")
        }));
    }

    #[test]
    fn contract_bytes_are_pinned() {
        use sha2::{Digest, Sha256};
        let mut h = Sha256::new();
        h.update(crate::services::DESTINATION_POLICY_JSON.as_bytes());
        let hex = hex::encode(h.finalize());
        assert_eq!(
            hex,
            "dbc6f095fb67fb3c70e08a050d7e4c97c9e8642db2d876ebc7ccc4ffcaa14f0f"
        );
        let mut h = Sha256::new();
        h.update(crate::services::CATALOGUE_JSON.as_bytes());
        let hex = hex::encode(h.finalize());
        assert_eq!(
            hex,
            "b7bdc1e1bde6560bd6f28b5ff46d263dcc851b6b1e4628f265f471e25313c059"
        );
    }

    #[test]
    fn static_rules_refuse_http_credentials_and_localhost() {
        assert_eq!(
            check_url_static("http://api.example.com/v1"),
            Err(Refusal("insecure_scheme"))
        );
        assert_eq!(
            check_url_static("https://user:pass@api.example.com/v1"),
            Err(Refusal("credentials_in_url"))
        );
        assert_eq!(
            check_url_static("https://localhost/v1"),
            Err(Refusal("loopback"))
        );
        assert_eq!(
            check_url_static("https://127.0.0.1/v1"),
            Err(Refusal("loopback"))
        );
        assert_eq!(
            check_url_static("https://169.254.169.254/latest/meta-data/"),
            Err(Refusal("link_local"))
        );
        assert_eq!(
            check_url_static("https://[fd00:ec2::254]/v1"),
            Err(Refusal("ipv6_metadata"))
        );
        assert_eq!(
            check_url_static("https://internal/v1"),
            Err(Refusal("host_not_allowed"))
        );
        assert_eq!(
            check_url_static("https://internal./v1"),
            Err(Refusal("host_not_allowed"))
        );
        assert_eq!(check_url_static("not a url"), Err(Refusal("invalid_url")));
        assert_eq!(
            check_url_static("https://api.example.com/v1#frag"),
            Err(Refusal("invalid_url"))
        );
        assert!(check_url_static("https://model.internal/v1").is_ok());
        assert!(check_url_static("https://model.internal./v1").is_ok());
        assert!(check_url_static("https://10.0.0.5/v1").is_ok());
        assert!(check_url_static("https://api.nonagentic.ai/v1").is_ok());
        assert!(check_url_static("https://api.example.com/v1?api-version=2024-02-01").is_ok());
    }

    #[test]
    fn nat64_and_ipv4_mapped_literals_are_evaluated_as_ipv4() {
        // NAT64 64:ff9b::/96 embedding a refused IPv4 (192.0.2.1, documentation) is refused not_public.
        assert_eq!(
            check_url_static("https://[64:ff9b::c000:201]/v1"),
            Err(Refusal("not_public"))
        );
        // ...an embedded private IPv4 passes as the private range...
        assert_eq!(
            check_url_static("https://[64:ff9b::a00:1]/v1"),
            Ok(Url::parse("https://[64:ff9b::a00:1]/v1").unwrap())
        );
        // ...and an embedded public IPv4 passes as public unicast.
        assert!(check_url_static("https://[64:ff9b::808:808]/v1").is_ok());
        // IPv4-mapped IPv6 is evaluated as IPv4 too.
        assert_eq!(
            check_url_static("https://[::ffff:192.0.2.10]/v1"),
            Err(Refusal("not_public"))
        );
        assert_eq!(
            check_url_static("https://[::ffff:127.0.0.1]/v1"),
            Err(Refusal("loopback"))
        );
    }

    #[test]
    fn trailing_dot_host_is_canonicalised_in_the_admitted_url() {
        let url = check_url_static("https://model.internal./v1").unwrap();
        assert_eq!(url.host_str(), Some("model.internal"));
        assert_eq!(normalized_host(&url), "model.internal");
    }

    #[test]
    fn redirects_are_refused_not_followed() {
        assert_eq!(
            check_response_status(302),
            Err(Refusal("redirect_not_allowed"))
        );
        assert_eq!(
            check_response_status(301),
            Err(Refusal("redirect_not_allowed"))
        );
        assert_eq!(check_response_status(200), Ok(()));
        assert_eq!(check_response_status(404), Ok(()));
    }
}
