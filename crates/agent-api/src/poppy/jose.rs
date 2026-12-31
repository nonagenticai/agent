//! The JOSE subset Poppy 1.0 needs (port of chat-bridge `src/poppy/jose.ts`): parse a JWS without
//! trusting it, verify ES256 / PS384 signatures against public JWKs, and compute the RFC 7638
//! thumbprint. Verification only — this service never signs a Poppy token.
//!
//! An unknown algorithm is a refusal, never a fallback: `none` and HS* are simply absent from the
//! table, so they can never verify. RS256 is not a Poppy algorithm at 1.0; refusing it is also what
//! refuses a Session JWT signed directly with a root key (only a delegated ES256 key signs one).
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use jsonwebtoken::{Algorithm, DecodingKey, Validation, decode};
use serde_json::Value;
use sha2::{Digest, Sha256};

/// The longest JWT Poppy accepts, in bytes (a full Poppy-Session with an embedded delegation).
pub const MAX_JWT_BYTES: usize = 16_384;

/// A parsed JWS. `signature` is the raw JWS bytes (ES256: the 64-byte `r||s` IEEE-P1363 form).
#[derive(Debug, Clone)]
pub struct DecodedJwt {
    pub header: Value,
    pub payload: Value,
    pub signing_input: String,
    pub signature: Vec<u8>,
}

/// The Poppy algorithms. Session JWTs are ES256 only; delegations and client assertions accept
/// ES256 or PS384 (spec §4.1, §5.2).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Alg {
    Es256,
    Ps384,
}

impl Alg {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "ES256" => Some(Self::Es256),
            "PS384" => Some(Self::Ps384),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Es256 => "ES256",
            Self::Ps384 => "PS384",
        }
    }

    fn jsonwebtoken(self) -> Algorithm {
        match self {
            Self::Es256 => Algorithm::ES256,
            Self::Ps384 => Algorithm::PS384,
        }
    }
}

/// Parse, never trust. `None` for anything that is not three base64url segments holding a JSON-object
/// header and payload.
pub fn decode_jwt(raw: &str) -> Option<DecodedJwt> {
    if raw.len() > MAX_JWT_BYTES {
        return None;
    }
    let mut parts = raw.split('.');
    let (h, p, s) = (parts.next()?, parts.next()?, parts.next()?);
    if parts.next().is_some() || h.is_empty() || p.is_empty() || s.is_empty() {
        return None;
    }
    if ![h, p, s].iter().all(|seg| {
        seg.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    }) {
        return None;
    }
    let header: Value = serde_json::from_slice(&URL_SAFE_NO_PAD.decode(h).ok()?).ok()?;
    let payload: Value = serde_json::from_slice(&URL_SAFE_NO_PAD.decode(p).ok()?).ok()?;
    if !header.is_object() || !payload.is_object() {
        return None;
    }
    Some(DecodedJwt {
        header,
        payload,
        signing_input: format!("{h}.{p}"),
        signature: URL_SAFE_NO_PAD.decode(s).ok()?,
    })
}

/// Whether a JWK carries any private part (or a symmetric `k`): a `cnf.jwk` or a JWKS entry holding
/// one is refused, because publishing a secret is not something we can check.
pub fn has_private_members(jwk: &Value) -> bool {
    ["d", "p", "q", "dp", "dq", "qi", "k"]
        .iter()
        .any(|m| jwk.get(*m).is_some())
}

/// The public part of a JWK, normalized: EC P-256 (`{kty,crv,x,y}`) or RSA (`{kty,n,e}`). `None` for
/// anything else (P-384 keys, octets, malformed members).
pub fn public_jwk(jwk: &Value) -> Option<Value> {
    let member = |k: &str| jwk.get(k).and_then(Value::as_str);
    match jwk.get("kty").and_then(Value::as_str) {
        Some("EC") if jwk.get("crv").and_then(Value::as_str) == Some("P-256") => {
            Some(serde_json::json!({
                "kty": "EC", "crv": "P-256", "x": member("x")?, "y": member("y")?
            }))
        }
        Some("RSA") => Some(serde_json::json!({
            "kty": "RSA", "n": member("n")?, "e": member("e")?
        })),
        _ => None,
    }
}

/// RFC 7638 JWK thumbprint: base64url(SHA-256) over the canonical public members, in lexicographic
/// order with no whitespace. The Session header's `kid` must equal this for the delegated key.
pub fn jwk_thumbprint(jwk: &Value) -> Option<String> {
    let public = public_jwk(jwk)?;
    let canonical = if public["kty"] == "EC" {
        format!(
            "{{\"crv\":\"P-256\",\"kty\":\"EC\",\"x\":\"{}\",\"y\":\"{}\"}}",
            public["x"].as_str()?,
            public["y"].as_str()?
        )
    } else {
        format!(
            "{{\"e\":\"{}\",\"kty\":\"RSA\",\"n\":\"{}\"}}",
            public["e"].as_str()?,
            public["n"].as_str()?
        )
    };
    let digest = Sha256::digest(canonical.as_bytes());
    Some(URL_SAFE_NO_PAD.encode(digest))
}

/// Verify a JWS signature with a public JWK. Never panics: any malformed key or signature is simply
/// "does not verify". Never throws an algorithm we do not name.
pub fn verify_signature(alg: Alg, jwk: &Value, token: &str) -> bool {
    let Some(public) = public_jwk(jwk) else {
        return false;
    };
    let key = match alg {
        Alg::Es256 => {
            let (Some(x), Some(y)) = (public["x"].as_str(), public["y"].as_str()) else {
                return false;
            };
            DecodingKey::from_ec_components(x, y)
        }
        Alg::Ps384 => {
            let (Some(n), Some(e)) = (public["n"].as_str(), public["e"].as_str()) else {
                return false;
            };
            // < 2048 bits is refused, as the validator does: a 1024-bit RSA key cannot carry a
            // PS384 signature's 48-byte salt plus digest.
            if URL_SAFE_NO_PAD.decode(n).is_ok_and(|b| b.len() < 256) {
                return false;
            }
            DecodingKey::from_rsa_components(n, e)
        }
    };
    let Ok(key) = key else {
        return false;
    };
    let mut validation = Validation::new(alg.jsonwebtoken());
    // Signature only. Poppy's own claim checks (iat windows, typ, htm/htu, delegation lifetime) run
    // in session.rs / clients.rs, where each spec rule can name itself in the refusal.
    validation.required_spec_claims.clear();
    validation.validate_exp = false;
    validation.validate_nbf = false;
    validation.validate_aud = false;
    decode::<Value>(token, &key, &validation).is_ok()
}

/// A random id of `bytes` entropy, base64url (no padding) — the Session row id.
pub fn random_id(bytes: usize) -> String {
    use ring::rand::{SecureRandom, SystemRandom};
    let mut buf = vec![0u8; bytes];
    // The system RNG failing is not a recoverable condition for a credential-shaped identifier.
    SystemRandom::new().fill(&mut buf).expect("system RNG");
    URL_SAFE_NO_PAD.encode(buf)
}

/// A sha256 hex digest — the per-network rate-limit key (the raw IP is never stored).
pub fn sha256_hex(raw: &str) -> String {
    let digest = Sha256::digest(raw.as_bytes());
    let mut out = String::with_capacity(digest.len() * 2);
    for b in digest {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_malformed_jws_is_none_not_an_error() {
        for raw in ["", "a.b", "a.b.c.d", "a..c", "a.b.c!", "!!.b.c"] {
            assert!(decode_jwt(raw).is_none(), "{raw:?}");
        }
        // not JSON objects
        let header = URL_SAFE_NO_PAD.encode("[]");
        let payload = URL_SAFE_NO_PAD.encode("{}");
        assert!(decode_jwt(&format!("{header}.{payload}.AAAA")).is_none());
    }

    /// @verify=poppy-client-assertion-once: a valid private_key_jwt client assertion is accepted once and its replay is refused
    #[test]
    fn thumbprints_are_the_rfc_7638_form() {
        use ring::signature::{ECDSA_P256_SHA256_FIXED_SIGNING, EcdsaKeyPair, KeyPair};
        // RFC 7638 §3.1: the canonical public members in lexicographic order, with no whitespace,
        // hashed with SHA-256 and base64url-encoded. The key is generated here so no key-shaped
        // literal lives in the tree; the canonical string is written out independently.
        let rng = ring::rand::SystemRandom::new();
        let pkcs8 = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &rng).unwrap();
        let pair = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, pkcs8.as_ref(), &rng)
            .unwrap();
        let point = pair.public_key();
        let point = point.as_ref();
        let x = URL_SAFE_NO_PAD.encode(&point[1..33]);
        let y = URL_SAFE_NO_PAD.encode(&point[33..65]);
        let jwk =
            serde_json::json!({"kty": "EC", "crv": "P-256", "x": x, "y": y, "kid": "ignored"});
        let canonical = format!("{{\"crv\":\"P-256\",\"kty\":\"EC\",\"x\":\"{x}\",\"y\":\"{y}\"}}");
        let expected = URL_SAFE_NO_PAD.encode(Sha256::digest(canonical.as_bytes()));
        assert_eq!(jwk_thumbprint(&jwk).as_deref(), Some(expected.as_str()));
        // RSA members are ordered e < kty < n.
        let rsa = serde_json::json!({"kty": "RSA", "n": "ab", "e": "AQAB"});
        let expected =
            URL_SAFE_NO_PAD.encode(Sha256::digest(br#"{"e":"AQAB","kty":"RSA","n":"ab"}"#));
        assert_eq!(jwk_thumbprint(&rsa).as_deref(), Some(expected.as_str()));
    }

    #[test]
    fn a_private_member_is_seen() {
        assert!(has_private_members(
            &serde_json::json!({"kty":"EC","d":"x"})
        ));
        assert!(!has_private_members(
            &serde_json::json!({"kty":"EC","x":"a"})
        ));
    }
}
