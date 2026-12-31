//! Poppy 1.0 discovery documents (spec §3): `/.well-known/poppy.json`, the domain's RFC 9728
//! protected-resource metadata and the issuer's RFC 8414 authorization-server metadata. Generated
//! from one [`PoppyConfig`], so the document, the issuer and the endpoints agree by construction.
//!
//! This company offers signed-out Sessions only, so `auth.disabled` is true (§3.2): an issuer exists
//! as the identifier a future sign-in would use, and no Personal Agent may start a sign-in with it.
use serde_json::{Value, json};

use crate::config::PoppyConfig;

const AGENT_DESCRIPTION: &str = "Anything about Non-Agentic: our applications, the Conveyor, care-bus, commonpractice, the MCP server, \
     open-source projects, the Common Practice book and free ebook, how to work with us, and handing a \
     conversation to George.";

pub fn poppy_document(cfg: &PoppyConfig) -> Value {
    let base = &cfg.public_base_url;
    json!({
        "protocol_version": "1.0",
        "organization": {"name": "Non-Agentic", "domain": cfg.domain()},
        "auth": {"issuer": cfg.issuer(), "disabled": true},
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
pub fn protected_resource_metadata(cfg: &PoppyConfig) -> Value {
    json!({
        "resource": format!("https://{}", cfg.domain()),
        "authorization_servers": [cfg.issuer()],
    })
}

/// RFC 8414 authorization-server metadata. No sign-in is offered; the grant list still names
/// `refresh_token` (§3.2) and the token endpoint answers every refresh with `invalid_grant`.
pub fn authorization_server_metadata(cfg: &PoppyConfig) -> Value {
    let base = &cfg.public_base_url;
    json!({
        "issuer": cfg.issuer(),
        "token_endpoint": format!("{base}/poppy/token"),
        "revocation_endpoint": format!("{base}/poppy/revoke"),
        "grant_types_supported": ["refresh_token"],
        "protected_resources": [format!("https://{}", cfg.domain())],
        "token_endpoint_auth_methods_supported": ["private_key_jwt"],
        "token_endpoint_auth_signing_alg_values_supported": ["ES256", "PS384"],
        "revocation_endpoint_auth_methods_supported": ["private_key_jwt"],
        "revocation_endpoint_auth_signing_alg_values_supported": ["ES256", "PS384"],
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config() -> PoppyConfig {
        PoppyConfig::from_lookup(&|_: &str| None::<String>).expect("defaults")
    }

    /// @verify=poppy-identity-discovery: the discovery documents are served and agree on one issuer and domain
    /// The three documents must agree on one issuer and one domain, or a Personal Agent cannot resolve us.
    #[test]
    fn the_documents_name_one_issuer_and_one_domain() {
        let cfg = config();
        let doc = poppy_document(&cfg);
        let resource = protected_resource_metadata(&cfg);
        let server = authorization_server_metadata(&cfg);
        assert_eq!(doc["protocol_version"], "1.0");
        assert_eq!(doc["organization"]["domain"], cfg.domain());
        assert_eq!(doc["auth"]["issuer"], cfg.issuer());
        assert_eq!(doc["auth"]["disabled"], true);
        assert_eq!(resource["authorization_servers"][0], cfg.issuer());
        assert_eq!(server["issuer"], cfg.issuer());
        assert_eq!(resource["resource"], server["protected_resources"][0]);
        // every endpoint is absolute and under the same issuer base
        for key in ["token_endpoint", "revocation_endpoint"] {
            let url = server[key].as_str().unwrap();
            assert!(
                url.starts_with(&format!("{}/poppy/", cfg.public_base_url)),
                "{key}: {url}"
            );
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
        let cfg = PoppyConfig::from_lookup(&|k: &str| {
            (k == "POPPY_PUBLIC_BASE_URL").then(|| "https://nonagentic.ai/".to_string())
        })
        .expect("defaults");
        assert_eq!(cfg.domain(), "nonagentic.ai");
        assert!(cfg.issuer().ends_with("/poppy"));
        assert!(!cfg.issuer().contains("//poppy"));
        assert_eq!(cfg.public_base_url, "https://nonagentic.ai");
    }
}
