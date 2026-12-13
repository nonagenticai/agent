//! Poppy 1.0 discovery documents (spec §3): `/.well-known/poppy.json`, the domain's RFC 9728 protected-resource
//! metadata and the issuer's RFC 8414 authorization-server metadata. Generated from one base URL, so the document,
//! the issuer and the endpoints agree by construction.
//!
//! This company offers signed-out Sessions only, so `auth.disabled` is true (§3.2): an issuer exists as the
//! identifier a future sign-in would use, and no Personal Agent may start a sign-in with it.
use serde_json::{Value, json};

/// The public base URL the documents are built from: `POPPY_PUBLIC_BASE_URL`, else the estate default.
pub fn base_url() -> String {
    std::env::var("POPPY_PUBLIC_BASE_URL")
        .ok()
        .map(|v| v.trim().trim_end_matches('/').to_string())
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| "https://nonagentic.ai".to_string())
}

/// The organization's issuer: the base URL plus `/poppy` (§3.2). It is also the Session JWT audience.
pub fn issuer() -> String {
    format!("{}/poppy", base_url())
}

/// The host that serves `poppy.json` (`organization.domain`, §3.1), lowercased.
pub fn domain() -> String {
    base_url()
        .split("://")
        .nth(1)
        .unwrap_or_default()
        .split('/')
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase()
}

const AGENT_DESCRIPTION: &str = "Anything about Non-Agentic: our applications, the Conveyor, care-bus, commonpractice, the MCP server, \
     open-source projects, the Common Practice book and free ebook, how to work with us, and handing a \
     conversation to George.";

pub fn poppy_document() -> Value {
    let base = base_url();
    json!({
        "protocol_version": "1.0",
        "organization": {"name": "Non-Agentic", "domain": domain()},
        "auth": {"issuer": issuer(), "disabled": true},
        "agent": {
            "protocols": [{
                "type": "poppy",
                "endpoint": format!("{base}/poppy/conversations"),
                "description": AGENT_DESCRIPTION,
            }],
        },
        "tasks": {"endpoint": format!("{base}/poppy/tasks")},
        "extensions": {
            "links": [{"version": "1"}],
            "nonagentic.ai/a2ui": [{"version": "1"}],
        },
    })
}

/// RFC 9728 protected-resource metadata for the domain: how a Personal Agent finds the issuer.
pub fn protected_resource_metadata() -> Value {
    json!({
        "resource": format!("https://{}", domain()),
        "authorization_servers": [issuer()],
    })
}

/// RFC 8414 authorization-server metadata. No sign-in is offered; the grant list still names `refresh_token`
/// (§3.2) and the token endpoint answers every refresh with `invalid_grant`.
pub fn authorization_server_metadata() -> Value {
    let base = base_url();
    json!({
        "issuer": issuer(),
        "token_endpoint": format!("{base}/poppy/token"),
        "revocation_endpoint": format!("{base}/poppy/revoke"),
        "grant_types_supported": ["refresh_token"],
        "protected_resources": [format!("https://{}", domain())],
        "token_endpoint_auth_methods_supported": ["private_key_jwt"],
        "token_endpoint_auth_signing_alg_values_supported": ["ES256", "PS384"],
        "revocation_endpoint_auth_methods_supported": ["private_key_jwt"],
        "revocation_endpoint_auth_signing_alg_values_supported": ["ES256", "PS384"],
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The three documents must agree on one issuer and one domain, or a Personal Agent cannot resolve us.
    #[test]
    fn the_documents_name_one_issuer_and_one_domain() {
        let doc = poppy_document();
        let resource = protected_resource_metadata();
        let server = authorization_server_metadata();
        assert_eq!(doc["protocol_version"], "1.0");
        assert_eq!(doc["organization"]["domain"], domain());
        assert_eq!(doc["auth"]["issuer"], issuer());
        assert_eq!(doc["auth"]["disabled"], true);
        assert_eq!(resource["authorization_servers"][0], issuer());
        assert_eq!(server["issuer"], issuer());
        assert_eq!(resource["resource"], server["protected_resources"][0]);
        // every endpoint is absolute and under the same issuer base
        let base = base_url();
        for key in ["token_endpoint", "revocation_endpoint"] {
            let url = server[key].as_str().unwrap();
            assert!(url.starts_with(&format!("{base}/poppy/")), "{key}: {url}");
        }
        assert!(
            doc["agent"]["protocols"][0]["endpoint"]
                .as_str()
                .unwrap()
                .ends_with("/poppy/conversations")
        );
    }

    #[test]
    fn a_trailing_slash_in_the_base_never_doubles() {
        assert_eq!(domain(), "nonagentic.ai");
        assert!(issuer().ends_with("/poppy"));
        assert!(!issuer().contains("//poppy"));
    }
}
