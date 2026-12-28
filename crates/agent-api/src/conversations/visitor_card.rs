//! The visitor facts behind a web-chat handover's rich Telegram card (the legacy chat-bridge / care-bus shape):
//! the visitor label, the network fingerprint (`#v` + 8 hex of `ip_hash`), prior-session counts, the presence line
//! and the intel block (IP, geo, device). Every lookup and formatter fails open: a missing or broken input leaves
//! its line out and never stops the handover.
use std::net::IpAddr;
use std::time::Duration;

use chrono::{DateTime, Utc};
use serde::Deserialize;
use sqlx::Row;
use uuid::Uuid;

/// How long after `last_seen_at` a visitor still reads as "on the page" (chat-bridge `PRESENCE_WINDOW_SECONDS`).
pub const PRESENCE_WINDOW_SECONDS: i64 = 90;

/// The visitor label: the customer's name when known, else `Visitor HH:MM` (UTC from the session's `created_at`,
/// as chat-bridge minted it), else the customer id.
pub fn visitor_label(
    customer_name: Option<&str>,
    created_at: Option<DateTime<Utc>>,
    customer_id: &str,
) -> String {
    if let Some(name) = customer_name.map(str::trim).filter(|n| !n.is_empty()) {
        return name.to_string();
    }
    if let Some(t) = created_at {
        return format!("Visitor {}", t.format("%H:%M"));
    }
    let id = customer_id.trim();
    if id.is_empty() {
        "Visitor".to_string()
    } else {
        id.to_string()
    }
}

/// The network fingerprint: `#v` + the first 8 hex characters of the session's `ip_hash` (legacy
/// `visitorFingerprint`). `ip_hash` is already a salted sha256, so a prefix is stable over time and not
/// brute-forceable back to an IP. Empty for an empty hash.
pub fn visitor_fingerprint(ip_hash: &[u8]) -> String {
    let hex = hex::encode(ip_hash);
    let key: String = hex
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .map(|c| c.to_ascii_lowercase())
        .take(8)
        .collect();
    if key.is_empty() {
        String::new()
    } else {
        format!("#v{key}")
    }
}

/// The presence line the operator reads: "on the page" or "not on the page" with a coarse last-seen age.
pub fn describe_presence(last_seen_at: DateTime<Utc>, now: DateTime<Utc>) -> String {
    let ms = (now - last_seen_at).num_milliseconds();
    if ms <= PRESENCE_WINDOW_SECONDS * 1000 {
        "🟢 On the page right now — reply and they will see it live.".to_string()
    } else {
        format!(
            "🔴 Not on the page — last seen {}. A reply is saved and shown when they return.",
            ago(ms)
        )
    }
}

/// Coarse on purpose (chat-bridge `ago`): the operator decides "type now or write for later".
fn ago(ms: i64) -> String {
    let s = (ms.max(0) as f64 / 1000.0).round() as i64;
    if s < 60 {
        return format!("{s}s ago");
    }
    let m = (s as f64 / 60.0).round() as i64;
    if m < 60 {
        return format!("{m} min ago");
    }
    let h = (m as f64 / 60.0).round() as i64;
    if h < 48 {
        return format!("{h}h ago");
    }
    format!("{}d ago", (h as f64 / 24.0).round() as i64)
}

/// Condense a User-Agent into a short "device · OS · browser" line (ported from chat-bridge `geo.ts`). Returns
/// an empty string for an empty UA.
pub fn summarize_user_agent(ua: &str) -> String {
    let ua = ua.trim();
    if ua.is_empty() {
        return String::new();
    }
    let mut parts: Vec<String> = Vec::new();
    let is_apple_phone = contains_ci(ua, "iphone");
    let is_apple_pad = contains_ci(ua, "ipad");
    let is_android = contains_ci(ua, "android");
    if is_apple_phone {
        parts.push("iPhone".into());
    } else if is_apple_pad {
        parts.push("iPad".into());
    } else if is_android {
        parts.push(if contains_ci(ua, "mobile") {
            "Android phone".into()
        } else {
            "Android".into()
        });
    }

    let ios = ios_version(ua);
    let android = android_version(ua);
    if (is_apple_phone || is_apple_pad)
        && let Some(v) = ios
    {
        parts.push(format!("iOS {v}"));
    } else if is_android && let Some(v) = android {
        parts.push(format!("Android {v}"));
    } else if contains_ci(ua, "windows nt") {
        parts.push("Windows".into());
    } else if contains_ci(ua, "mac os x") {
        parts.push("macOS".into());
    } else if contains_ci(ua, "linux") {
        parts.push("Linux".into());
    } else if contains_ci(ua, "cros") {
        parts.push("ChromeOS".into());
    }

    let browser = if let Some(v) = digits_after(ua, "FxiOS/") {
        Some(format!("Firefox iOS {v}"))
    } else if let Some(v) = digits_after(ua, "CriOS/") {
        Some(format!("Chrome iOS {v}"))
    } else if let Some(v) = digits_after(ua, "EdgiOS/") {
        Some(format!("Edge iOS {v}"))
    } else if let Some(v) = digits_after(ua, "Edg/").or_else(|| digits_after(ua, "EdgA/")) {
        Some(format!("Edge {v}"))
    } else if let Some(v) = digits_after(ua, "OPR/") {
        Some(format!("Opera {v}"))
    } else if let Some(v) = digits_after(ua, "Firefox/") {
        Some(format!("Firefox {v}"))
    } else if let Some(v) = digits_after(ua, "Chrome/") {
        Some(format!("Chrome {v}"))
    } else if contains_ci(ua, "safari") {
        digits_after(ua, "Version/").map(|v| format!("Safari {v}"))
    } else {
        None
    };
    if let Some(b) = browser {
        parts.push(b);
    }
    parts.join(" · ")
}

fn contains_ci(haystack: &str, needle: &str) -> bool {
    haystack
        .to_ascii_lowercase()
        .contains(&needle.to_ascii_lowercase())
}

/// The decimal digits directly after `marker` (empty = no match).
fn digits_after(ua: &str, marker: &str) -> Option<String> {
    let idx = ua.find(marker)? + marker.len();
    let n: String = ua[idx..]
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .collect();
    (!n.is_empty()).then_some(n)
}

/// `OS (\d+(?:[_.]\d+)+)` (case-insensitive), underscores turned into dots.
fn ios_version(ua: &str) -> Option<String> {
    let lower = ua.to_ascii_lowercase();
    let mut search = 0usize;
    while let Some(pos) = lower[search..].find("os ") {
        let start = search + pos + 3;
        let token: String = ua[start..]
            .chars()
            .take_while(|c| c.is_ascii_digit() || *c == '.' || *c == '_')
            .collect();
        let token = token.trim_end_matches(['.', '_']);
        if token.chars().next().is_some_and(|c| c.is_ascii_digit())
            && token.chars().any(|c| c == '.' || c == '_')
        {
            return Some(token.replace('_', "."));
        }
        search = start;
    }
    None
}

/// `Android (\d+(?:\.\d+)*)` (case-insensitive).
fn android_version(ua: &str) -> Option<String> {
    let lower = ua.to_ascii_lowercase();
    let pos = lower.find("android ")?;
    let start = pos + "android ".len();
    let token: String = ua[start..]
        .chars()
        .take_while(|c| c.is_ascii_digit() || *c == '.')
        .collect();
    let token = token.trim_end_matches('.');
    token
        .chars()
        .next()
        .is_some_and(|c| c.is_ascii_digit())
        .then(|| token.to_string())
}

/// A resolved geo lookup (`ipwho.is`). Every field is optional: a partial answer still renders what it can.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct VisitorGeo {
    pub city: Option<String>,
    pub region: Option<String>,
    pub country: Option<String>,
    pub country_code: Option<String>,
    pub latitude: Option<f64>,
    pub longitude: Option<f64>,
    pub isp: Option<String>,
    pub org: Option<String>,
    pub asn: Option<i64>,
}

#[derive(Deserialize)]
struct IpWhoIs {
    #[serde(default)]
    success: bool,
    #[serde(default)]
    city: Option<String>,
    #[serde(default)]
    region: Option<String>,
    #[serde(default)]
    country: Option<String>,
    #[serde(default)]
    country_code: Option<String>,
    #[serde(default)]
    latitude: Option<f64>,
    #[serde(default)]
    longitude: Option<f64>,
    #[serde(default)]
    connection: Option<IpWhoConnection>,
}

#[derive(Deserialize)]
struct IpWhoConnection {
    #[serde(default)]
    asn: Option<i64>,
    #[serde(default)]
    org: Option<String>,
    #[serde(default)]
    isp: Option<String>,
}

/// Resolve the visitor's geo from `api_base` (`https://ipwho.is`), bounded by `timeout`. Fails open (`None`) on
/// an unset base, a non-public IP, any transport/status/parse error or `success: false`.
pub async fn lookup_geo(
    http: &reqwest::Client,
    api_base: Option<&str>,
    timeout: Duration,
    ip: &str,
) -> Option<VisitorGeo> {
    let base = api_base?.trim().trim_end_matches('/');
    if base.is_empty() {
        return None;
    }
    let ip: IpAddr = ip.trim().parse().ok()?;
    if !crate::netguard::is_public(ip) {
        return None;
    }
    let url = format!("{base}/{ip}");
    let resp = http
        .get(&url)
        .header(reqwest::header::ACCEPT, "application/json")
        .timeout(timeout)
        .send()
        .await
        .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let body: IpWhoIs = resp.json().await.ok()?;
    if !body.success {
        return None;
    }
    let (isp, org, asn) = match body.connection {
        Some(c) => (c.isp, c.org, c.asn),
        None => (None, None, None),
    };
    Some(VisitorGeo {
        city: body.city,
        region: body.region,
        country: body.country,
        country_code: body.country_code,
        latitude: body.latitude,
        longitude: body.longitude,
        isp,
        org,
        asn,
    })
}

/// The intel block shown on the card (chat-bridge `buildIntelBlock`): IP + place + cf hint, company/ASN, map
/// coordinates, device line, and the "location is approximate" caveat when there is a geo answer. Empty when
/// there is neither an IP nor a User-Agent.
pub fn build_intel_block(
    client_ip: Option<&str>,
    cf_country: Option<&str>,
    user_agent: Option<&str>,
    geo: Option<&VisitorGeo>,
) -> String {
    let client_ip = client_ip.map(str::trim).filter(|s| !s.is_empty());
    let ua = user_agent.map(str::trim).filter(|s| !s.is_empty());
    if client_ip.is_none() && ua.is_none() {
        return String::new();
    }
    let mut lines: Vec<String> = Vec::new();
    let place = geo
        .map(|g| {
            [
                g.city.as_deref(),
                g.region.as_deref(),
                g.country.as_deref().or(g.country_code.as_deref()),
            ]
            .into_iter()
            .flatten()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join(", ")
        })
        .unwrap_or_default();
    let cf = cf_country
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|c| format!(" (cf: {c})"))
        .unwrap_or_default();
    lines.push(format!(
        "🌍 {}{}{}",
        client_ip.unwrap_or("unknown IP"),
        if place.is_empty() {
            String::new()
        } else {
            format!(" — {place}")
        },
        cf
    ));
    if let Some(g) = geo {
        let company = [g.isp.as_deref(), g.org.as_deref()]
            .into_iter()
            .flatten()
            .map(str::trim)
            .find(|s| !s.is_empty());
        if company.is_some() || g.asn.is_some() {
            let tags: Vec<String> = g.asn.map(|a| format!("AS{a}")).into_iter().collect();
            lines.push(format!(
                "🏢 {}{}",
                company.unwrap_or("unknown org"),
                if tags.is_empty() {
                    String::new()
                } else {
                    format!(" · {}", tags.join(" · "))
                }
            ));
        }
        if let (Some(lat), Some(lon)) = (g.latitude, g.longitude)
            && lat.is_finite()
            && lon.is_finite()
        {
            lines.push(format!(
                "📍 {lat}, {lon} · https://maps.google.com/?q={lat},{lon}"
            ));
        }
    }
    let device = summarize_user_agent(ua.unwrap_or(""));
    if !device.is_empty() {
        lines.push(format!("💻 {device}"));
    }
    if geo.is_some_and(|g| g.city.is_some() || g.region.is_some() || g.latitude.is_some()) {
        lines.push(
            "ℹ️ Location is approximate — often the carrier/ISP hub (e.g. a cell tower), not the visitor's address."
                .to_string(),
        );
    }
    lines.join("\n")
}

/// What the web-chat session row contributes to the rich card before the geo lookup runs.
#[derive(Clone, Debug, PartialEq)]
pub struct SessionFacts {
    pub label: String,
    pub fingerprint: String,
    pub prior_sessions: Option<u32>,
    pub prior_topics: Option<u32>,
    pub presence: String,
    pub client_ip: Option<String>,
    pub user_agent: Option<String>,
    pub cf_country: Option<String>,
}

/// Gather the rich card facts for a web-chat conversation: the newest `web_chat_session` of the conversation, the
/// network's prior session/topic counts and the presence line. `None` when the conversation has no session row or
/// the read fails: the caller then keeps the plain card.
pub async fn session_facts(
    conn: &mut sqlx::PgConnection,
    conversation_id: &str,
    item_id: &str,
    customer: Option<&str>,
    now: DateTime<Utc>,
) -> Option<SessionFacts> {
    let row = sqlx::query(
        "SELECT id, created_at, last_seen_at, ip_hash, customer_name, client_ip, user_agent, cf_country \
           FROM web_chat_session \
          WHERE conversation_id = $1 \
          ORDER BY created_at DESC LIMIT 1",
    )
    .bind(conversation_id)
    .fetch_optional(&mut *conn)
    .await
    .ok()??;
    let id: Uuid = row.get("id");
    let created_at: DateTime<Utc> = row.get("created_at");
    let last_seen_at: DateTime<Utc> = row.get("last_seen_at");
    let ip_hash: Vec<u8> = row.get("ip_hash");
    let customer_name: Option<String> = row.get("customer_name");
    let client_ip: Option<String> = row.get("client_ip");
    let user_agent: Option<String> = row.get("user_agent");
    let cf_country: Option<String> = row.get("cf_country");
    let label = visitor_label(
        customer_name.as_deref(),
        Some(created_at),
        customer.unwrap_or(""),
    );
    let fingerprint = visitor_fingerprint(&ip_hash);
    let prior_sessions = prior_sessions(conn, &ip_hash, id, created_at).await;
    let prior_topics = prior_topics(conn, &ip_hash, item_id, created_at).await;
    Some(SessionFacts {
        label,
        fingerprint,
        prior_sessions,
        prior_topics,
        presence: describe_presence(last_seen_at, now),
        client_ip,
        user_agent,
        cf_country,
    })
}

/// Sessions from the same network (full `ip_hash`) created no later than this one, excluding this session.
/// `None` on a failed count: the formatter then prints the fingerprint with no claim attached.
async fn prior_sessions(
    conn: &mut sqlx::PgConnection,
    ip_hash: &[u8],
    session_id: Uuid,
    created_at: DateTime<Utc>,
) -> Option<u32> {
    let n: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM web_chat_session \
          WHERE ip_hash = $1 AND id <> $2 AND created_at <= $3",
    )
    .bind(ip_hash)
    .bind(session_id)
    .bind(created_at)
    .fetch_one(&mut *conn)
    .await
    .ok()?;
    Some(u32::try_from(n).unwrap_or(u32::MAX))
}

/// Earlier handovers from the same network that opened a worker topic, excluding this item.
/// `None` on a failed count.
async fn prior_topics(
    conn: &mut sqlx::PgConnection,
    ip_hash: &[u8],
    item_id: &str,
    created_at: DateTime<Utc>,
) -> Option<u32> {
    let n: i64 = sqlx::query_scalar(
        "SELECT count(DISTINCT h.id) FROM agent_handover_items h \
           JOIN web_chat_session s ON s.tenant_id = h.tenant_id AND s.job_id = h.job_id \
                AND s.conversation_id = h.conversation_id \
           JOIN channel_conversation_refs r ON r.tenant_id = h.tenant_id AND r.job_id = h.job_id \
                AND r.conversation_id = h.conversation_id AND r.item_id = h.id AND r.side = 'worker' \
                AND r.channel = 'telegram' \
          WHERE s.ip_hash = $1 AND h.id <> $2 AND s.created_at <= $3",
    )
    .bind(ip_hash)
    .bind(item_id)
    .bind(created_at)
    .fetch_one(&mut *conn)
    .await
    .ok()?;
    Some(u32::try_from(n).unwrap_or(u32::MAX))
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn utc(h: u32, m: u32, s: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 12, 28, h, m, s).unwrap()
    }

    #[test]
    fn user_agent_summarises_like_chat_bridge() {
        assert_eq!(
            summarize_user_agent(
                "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) \
                 Chrome/131.0.0.0 Safari/537.36"
            ),
            "macOS · Chrome 131"
        );
        assert_eq!(
            summarize_user_agent(
                "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) \
                 Chrome/158.0.0.0 Safari/537.36 Edg/158.0.0.0"
            ),
            "Windows · Edge 158"
        );
        assert_eq!(
            summarize_user_agent(
                "Mozilla/5.0 (iPhone; CPU iPhone OS 17_2 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) \
                 Version/17.2 Mobile/15E148 Safari/604.1"
            ),
            "iPhone · iOS 17.2 · Safari 17"
        );
        assert_eq!(
            summarize_user_agent(
                "Mozilla/5.0 (Linux; Android 14; Pixel 8) AppleWebKit/537.36 (KHTML, like Gecko) \
                 Chrome/120.0.0.0 Mobile Safari/537.36"
            ),
            "Android phone · Android 14 · Chrome 120"
        );
        assert_eq!(
            summarize_user_agent(
                "Mozilla/5.0 (Windows NT 10.0; Win64; x64; rv:121.0) Gecko/20100101 Firefox/121.0"
            ),
            "Windows · Firefox 121"
        );
        assert_eq!(summarize_user_agent(""), "");
    }

    #[test]
    fn fingerprint_is_v_plus_the_first_eight_hex_of_ip_hash() {
        let hash: Vec<u8> = (0..32u8).collect();
        // 0x0001020304050607 -> first 4 bytes 00 01 02 03
        assert_eq!(visitor_fingerprint(&hash), "#v00010203");
        assert_eq!(visitor_fingerprint(&[]), "");
    }

    #[test]
    fn presence_says_on_the_page_or_the_last_seen_age() {
        let now = utc(12, 0, 0);
        assert_eq!(
            describe_presence(utc(11, 59, 0), now),
            "🟢 On the page right now — reply and they will see it live."
        );
        assert_eq!(
            describe_presence(utc(11, 58, 0), now),
            "🔴 Not on the page — last seen 2 min ago. A reply is saved and shown when they return."
        );
        assert_eq!(
            describe_presence(utc(9, 0, 0), now),
            "🔴 Not on the page — last seen 3h ago. A reply is saved and shown when they return."
        );
        assert_eq!(
            describe_presence(
                utc(12, 0, 0)
                    .checked_sub_days(chrono::Days::new(2))
                    .unwrap(),
                now
            ),
            "🔴 Not on the page — last seen 2d ago. A reply is saved and shown when they return."
        );
    }

    #[test]
    fn visitor_label_prefers_name_then_session_time_then_customer_id() {
        let created = utc(18, 22, 5);
        assert_eq!(visitor_label(Some(" Ada "), Some(created), "wc:1"), "Ada");
        assert_eq!(visitor_label(None, Some(created), "wc:1"), "Visitor 18:22");
        assert_eq!(visitor_label(Some("  "), None, "wc:1"), "wc:1");
        assert_eq!(visitor_label(None, None, ""), "Visitor");
    }

    #[test]
    fn intel_block_matches_the_legacy_lines_and_fails_open() {
        let geo = VisitorGeo {
            city: Some("Wroclaw".into()),
            region: Some("Lower Silesian Voivodeship".into()),
            country: Some("Poland".into()),
            country_code: Some("PL".into()),
            latitude: Some(51.1028565),
            longitude: Some(17.0300577),
            isp: Some("P4 Sp. z o.o.".into()),
            org: Some("P4 Sp. z o.o.".into()),
            asn: Some(9141),
        };
        let intel = build_intel_block(
            Some("77.236.10.28"),
            Some("PL"),
            Some("Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) Chrome/131.0.0.0 Safari/537.36"),
            Some(&geo),
        );
        let expected = "🌍 77.236.10.28 — Wroclaw, Lower Silesian Voivodeship, Poland (cf: PL)\n\
                        🏢 P4 Sp. z o.o. · AS9141\n\
                        📍 51.1028565, 17.0300577 · https://maps.google.com/?q=51.1028565,17.0300577\n\
                        💻 macOS · Chrome 131\n\
                        ℹ️ Location is approximate — often the carrier/ISP hub (e.g. a cell tower), not the visitor's address.";
        assert_eq!(intel, expected);
        // no IP and no UA: nothing to show
        assert_eq!(build_intel_block(None, Some("PL"), None, None), "");
        // no geo: the IP line and the device still render, with no caveat
        let plain = build_intel_block(
            Some("203.0.113.7"),
            Some("NL"),
            Some("Mozilla/5.0 (Windows NT 10.0; Win64; x64) Edg/158.0"),
            None,
        );
        assert_eq!(plain, "🌍 203.0.113.7 (cf: NL)\n💻 Windows · Edge 158");
    }
}
