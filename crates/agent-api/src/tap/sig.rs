//! RFC 9421 HTTP Message Signatures — the signature-base construction and strict field parsing
//! chat-bridge got from `http-message-sig`. Request and response snapshots are built from axum's
//! `HeaderMap`; component identifiers are re-serialized with their parsed parameters, exactly as
//! `structured-headers` did, so a signature made by any compliant signer verifies.

use axum::http::HeaderMap;
use reqwest::Url;

use crate::http_sf::{
    Bare, Dictionary, Item, Member, parse_dictionary, serialize_inner_list, serialize_item,
};

const DERIVED: [&str; 8] = [
    "@method",
    "@target-uri",
    "@authority",
    "@scheme",
    "@request-target",
    "@path",
    "@query",
    "@status",
];

#[derive(Clone, Debug, PartialEq)]
pub struct Component {
    pub name: String,
    pub params: Vec<(String, Bare)>,
}

impl Component {
    pub fn bare(&self, name: &str) -> bool {
        self.name == name && self.params.is_empty()
    }

    pub fn param(&self, name: &str) -> Option<&Bare> {
        self.params.iter().find(|(k, _)| k == name).map(|(_, v)| v)
    }
}

/// A parsed and validated `Signature-Input` member (one label's inner list).
#[derive(Clone, Debug)]
pub struct ParsedSigInput {
    pub components: Vec<Component>,
    /// The original component items, preserved for the `@signature-params` serialization.
    pub items: Vec<Item>,
    pub params: Vec<(String, Bare)>,
}

pub enum Snapshot<'a> {
    Request {
        method: &'a str,
        target_uri: &'a str,
        headers: &'a HeaderMap,
    },
    Response {
        status: u16,
        headers: &'a HeaderMap,
        /// The related request (for `;req` components).
        request_method: &'a str,
        request_target_uri: &'a str,
    },
}

fn is_field_name_char(b: u8) -> bool {
    b.is_ascii_alphanumeric()
        || matches!(
            b,
            b'!' | b'#'
                | b'$'
                | b'%'
                | b'&'
                | b'\''
                | b'*'
                | b'+'
                | b'.'
                | b'-'
                | b'^'
                | b'_'
                | b'`'
                | b'|'
                | b'~'
        )
}

fn is_field_name(name: &str) -> bool {
    !name.is_empty() && name.bytes().all(is_field_name_char)
}

fn validate_component_params(name: &str, params: &[(String, Bare)]) -> Result<(), String> {
    for (pn, pv) in params {
        if matches!(pn.as_str(), "sf" | "bs" | "tr") {
            return Err(format!("{pn} is not supported"));
        }
        match pn.as_str() {
            "req" => {
                if pv != &Bare::Bool(true) {
                    return Err("req must be true".into());
                }
            }
            "key" => {
                if !matches!(pv, Bare::String(_)) {
                    return Err("key must be a string".into());
                }
                if name.starts_with('@') {
                    return Err(format!("key is invalid on derived component {name}"));
                }
            }
            other => return Err(format!("Component parameter {other} is not supported")),
        }
    }
    Ok(())
}

/// Parse one `Signature-Input` dictionary member. Everything that is not a lowercase inner list of
/// valid component identifiers is a `MalformedField` style refusal.
pub fn parse_sig_input(member: &Member) -> Result<ParsedSigInput, String> {
    let Member::InnerList { items, params } = member else {
        return Err("Signature-Input members must be inner lists".into());
    };
    let mut components = Vec::with_capacity(items.len());
    for item in items {
        let Bare::String(name) = &item.value else {
            return Err("Component identifiers must be strings".into());
        };
        if name != &name.to_ascii_lowercase() {
            return Err(format!("Component identifier {name} must be lowercase"));
        }
        if name.starts_with('@') {
            if name == "@query-param" || !DERIVED.contains(&name.as_str()) {
                return Err(format!("Unknown derived component {name}"));
            }
        } else if !is_field_name(name) {
            return Err(format!("Invalid field component {name}"));
        }
        validate_component_params(name, &item.params)?;
        components.push(Component {
            name: name.clone(),
            params: item.params.clone(),
        });
    }
    Ok(ParsedSigInput {
        components,
        items: items.clone(),
        params: params.clone(),
    })
}

/// Parse a `Signature` dictionary, requiring every member to be an unparameterized byte sequence.
pub fn parse_signature_dictionary(input: &str) -> Result<Dictionary, String> {
    let dict = parse_dictionary(input)?;
    for (label, member) in dict.iter() {
        match member {
            Member::Item(item)
                if matches!(&item.value, Bare::Bytes(_)) && item.params.is_empty() => {}
            _ => {
                return Err(format!(
                    "Signature member {label} must be an unparameterized byte sequence"
                ));
            }
        }
    }
    Ok(dict)
}

/// Parse a `Signature-Input` dictionary, requiring every member to be an inner list.
pub fn parse_signature_input_dictionary(input: &str) -> Result<Dictionary, String> {
    let dict = parse_dictionary(input)?;
    for (label, member) in dict.iter() {
        if !matches!(member, Member::InnerList { .. }) {
            return Err(format!(
                "Signature-Input member {label} must be an inner list"
            ));
        }
    }
    Ok(dict)
}

/// The bytes of a `Signature` dictionary member.
pub fn signature_bytes(member: &Member) -> Result<Vec<u8>, String> {
    match member {
        Member::Item(Item {
            value: Bare::Bytes(bytes),
            params,
        }) if params.is_empty() => Ok(bytes.clone()),
        _ => Err("Invalid Signature member".into()),
    }
}

/// A header's combined field value (multiple header lines joined with `, `), normalized as RFC 9421
/// requires (leading/trailing SP/HTAB stripped, obs-fold collapsed).
pub fn header_field(headers: &HeaderMap, name: &str) -> Option<String> {
    let mut values: Vec<String> = Vec::new();
    for value in headers.get_all(name) {
        let s = String::from_utf8_lossy(value.as_bytes());
        values.push(normalize_field_value(&s));
    }
    if values.is_empty() {
        None
    } else {
        Some(values.join(", "))
    }
}

fn normalize_field_value(raw: &str) -> String {
    // `\r\n[\t ]+` becomes one space; leading/trailing SP/HTAB are stripped.
    let mut collapsed = String::with_capacity(raw.len());
    let mut chars = raw.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\r' && chars.peek() == Some(&'\n') {
            chars.next();
            while matches!(chars.peek(), Some(' ') | Some('\t')) {
                chars.next();
            }
            collapsed.push(' ');
        } else if c == '\n' {
            while matches!(chars.peek(), Some(' ') | Some('\t')) {
                chars.next();
            }
            collapsed.push(' ');
        } else {
            collapsed.push(c);
        }
    }
    collapsed
        .trim_matches(|c| c == ' ' || c == '\t')
        .to_string()
}

fn host_with_port(url: &Url) -> String {
    let host = url.host_str().unwrap_or_default();
    let host = if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]")
    } else {
        host.to_string()
    };
    match url.port() {
        Some(p) => format!("{host}:{p}"),
        None => host,
    }
}

/// TS `requestTarget`: the raw path (default `/`) and raw query (`?...`, or `?` when absent).
fn raw_path_query(target_uri: &str) -> (String, String) {
    let scheme_end = target_uri.find("://");
    let after = scheme_end.map(|i| i + 3).unwrap_or(0);
    let path_pos = target_uri[after..].find('/').map(|i| i + after);
    let query_pos = target_uri[after..].find('?').map(|i| i + after);
    let path = match (path_pos, query_pos) {
        (Some(p), Some(q)) if p < q => target_uri[p..q].to_string(),
        (Some(p), None) => target_uri[p..].to_string(),
        _ => "/".to_string(),
    };
    let query = match query_pos {
        Some(q) => target_uri[q..].to_string(),
        None => "?".to_string(),
    };
    (path, query)
}

fn derive_component(
    method: &str,
    target_uri: &str,
    status: Option<u16>,
    name: &str,
) -> Result<String, String> {
    if name == "@status" {
        return status
            .map(|s| s.to_string())
            .ok_or_else(|| "@status requires a response".to_string());
    }
    if name == "@method" {
        return status
            .is_none()
            .then(|| method.to_string())
            .ok_or_else(|| "@method requires a request".to_string());
    }
    if status.is_some() {
        return Err(format!("{name} requires a request"));
    }
    let url =
        Url::parse(target_uri).map_err(|_| format!("{name} requires an absolute target URI"))?;
    if url.fragment().is_some() {
        return Err(format!("{name} target URI cannot contain a fragment"));
    }
    let (path, query) = raw_path_query(target_uri);
    match name {
        "@target-uri" => Ok(target_uri.to_string()),
        "@authority" => Ok(host_with_port(&url)),
        "@scheme" => Ok(url.scheme().to_string()),
        "@path" => Ok(path),
        "@query" => Ok(query),
        "@request-target" => Err("@request-target requires a descriptor requestTarget".into()),
        _ => Err(format!("Unknown derived component {name}")),
    }
}

fn field_component(headers: &HeaderMap, component: &Component) -> Result<String, String> {
    let value = header_field(headers, &component.name)
        .ok_or_else(|| format!("Missing field {}", component.name))?;
    let Some(key) = component.param("key") else {
        return Ok(value);
    };
    let Bare::String(key) = key else {
        return Err("key must be a string".into());
    };
    let dict =
        parse_dictionary(&value).map_err(|_| format!("Malformed field {}", component.name))?;
    let member = dict
        .get(key)
        .ok_or_else(|| format!("Field {} has no dictionary member {key}", component.name))?;
    Ok(match member {
        Member::Item(item) => serialize_item(item),
        Member::InnerList { items, params } => serialize_inner_list(items, params),
    })
}

fn component_value(snapshot: &Snapshot<'_>, component: &Component) -> Result<String, String> {
    match snapshot {
        Snapshot::Request {
            method,
            target_uri,
            headers,
        } => {
            if component.name.starts_with('@') {
                derive_component(method, target_uri, None, &component.name)
            } else {
                field_component(headers, component)
            }
        }
        Snapshot::Response {
            status,
            headers,
            request_method,
            request_target_uri,
        } => {
            let has_req = component.param("req").is_some();
            if has_req {
                if component.name.starts_with('@') {
                    derive_component(request_method, request_target_uri, None, &component.name)
                } else {
                    let empty = HeaderMap::new();
                    field_component(&empty, component)
                }
            } else if component.name.starts_with('@') {
                derive_component(
                    request_method,
                    request_target_uri,
                    Some(*status),
                    &component.name,
                )
            } else {
                field_component(headers, component)
            }
        }
    }
}

/// The RFC 9421 signature base: one line per covered component, then `"@signature-params"` carrying
/// the serialized inner list exactly as the signer wrote it.
pub fn build_signature_base(
    snapshot: &Snapshot<'_>,
    parsed: &ParsedSigInput,
) -> Result<Vec<u8>, String> {
    let mut lines: Vec<String> = Vec::with_capacity(parsed.components.len() + 1);
    for component in &parsed.components {
        let identifier = serialize_item(&Item {
            value: Bare::String(component.name.clone()),
            params: component.params.clone(),
        });
        let value = component_value(snapshot, component)?;
        lines.push(format!("{identifier}: {value}"));
    }
    lines.push(format!(
        "\"@signature-params\": {}",
        serialize_inner_list(&parsed.items, &parsed.params)
    ));
    Ok(lines.join("\n").into_bytes())
}

/// Whether `components` contains a component with exactly these parameters (`bare` or `key`/`req`).
pub fn has_component(components: &[Component], name: &str) -> bool {
    components
        .iter()
        .any(|c| c.name == name && c.params.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_the_rfc9421_request_signature_base() {
        let input = r#"sig1=("@authority" "signature-agent";key="sig1" "content-digest");created=1700000000;expires=1700000300;keyid="k";alg="ed25519";tag="web-bot-auth""#;
        let dict = parse_signature_input_dictionary(input).unwrap();
        let parsed = parse_sig_input(dict.get("sig1").unwrap()).unwrap();
        let mut headers = HeaderMap::new();
        headers.insert(
            "signature-agent",
            "sig1=\"https://chatgpt.com\"".parse().unwrap(),
        );
        headers.insert("content-digest", "sha-256=:Zm9v:".parse().unwrap());
        let base = build_signature_base(
            &Snapshot::Request {
                method: "POST",
                target_uri: "https://nonagentic.ai/ucp/checkout-sessions",
                headers: &headers,
            },
            &parsed,
        )
        .unwrap();
        let base = String::from_utf8(base).unwrap();
        assert_eq!(
            base,
            concat!(
                "\"@authority\": nonagentic.ai\n",
                "\"signature-agent\";key=\"sig1\": \"https://chatgpt.com\"\n",
                "\"content-digest\": sha-256=:Zm9v:\n",
                "\"@signature-params\": (\"@authority\" \"signature-agent\";key=\"sig1\" \"content-digest\");created=1700000000;expires=1700000300;keyid=\"k\";alg=\"ed25519\";tag=\"web-bot-auth\""
            )
        );
    }

    #[test]
    fn response_signature_base_resolves_req_components_from_the_request() {
        let input = r#"binding0=("@authority";req "content-digest");created=1700000000;keyid="k""#;
        let dict = parse_signature_input_dictionary(input).unwrap();
        let parsed = parse_sig_input(dict.get("binding0").unwrap()).unwrap();
        let mut headers = HeaderMap::new();
        headers.insert("content-digest", "sha-256=:Zm9v:".parse().unwrap());
        let base = build_signature_base(
            &Snapshot::Response {
                status: 200,
                headers: &headers,
                request_method: "GET",
                request_target_uri: "https://chatgpt.com/.well-known/http-message-signatures-directory",
            },
            &parsed,
        )
        .unwrap();
        let base = String::from_utf8(base).unwrap();
        assert!(
            base.starts_with("\"@authority\";req: chatgpt.com\n"),
            "{base}"
        );
    }
}
