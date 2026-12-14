//! RFC 9530 Content-Digest: `sha-256=:<base64>:` (and/or `sha-512`). A signature that covers the
//! header only proves the header was not changed; this proves the body is the one the header
//! describes. Every algorithm we know must match and at least one must be present — an unknown
//! algorithm alone proves nothing. Port of chat-bridge `src/tap/digest.ts`.

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use sha2::{Digest, Sha256, Sha512};

use crate::http_sf::{Bare, parse_dictionary};

pub fn check_content_digest(header: Option<&str>, body: &[u8]) -> bool {
    let Some(header) = header else {
        return false;
    };
    let Ok(dict) = parse_dictionary(header) else {
        return false;
    };
    let mut checked = 0;
    for (alg, member) in dict.iter() {
        let Some(want) = member.value().and_then(Bare::as_bytes) else {
            // A known algorithm with a non-byte value is malformed; an outer dictionary member that
            // is an inner list is not a digest either.
            if matches!(alg.as_str(), "sha-256" | "sha-512") {
                return false;
            }
            continue;
        };
        let got: Vec<u8> = match alg.as_str() {
            "sha-256" => Sha256::digest(body).as_slice().to_vec(),
            "sha-512" => Sha512::digest(body).as_slice().to_vec(),
            _ => continue,
        };
        if got.as_slice() != want {
            return false;
        }
        checked += 1;
    }
    checked > 0
}

/// The header for a body (`sha-256=:<base64>:`), for signers and tests.
pub fn content_digest_header(body: &[u8]) -> String {
    format!(
        "sha-256=:{}:",
        STANDARD.encode(Sha256::digest(body).as_slice())
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_its_own_body_and_nothing_else() {
        let body = br#"{"message":"hi"}"#;
        let header = content_digest_header(body);
        assert!(check_content_digest(Some(header.as_str()), body));
        assert!(!check_content_digest(
            Some(header.as_str()),
            br#"{"message":"ho"}"#
        ));
        assert!(!check_content_digest(None, body));
        assert!(!check_content_digest(Some("md5=:AAAA:"), body));
        assert!(!check_content_digest(Some("not a dictionary (("), body));
    }
}
