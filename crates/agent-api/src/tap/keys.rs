//! Public keys for signed-agent requests: JWK parsing, RFC 7638 thumbprints (the signature's `keyid`)
//! and signature verification. Port of `web-bot-auth/crypto` (`verifierFromJWK`) with the two
//! chat-bridge TAP algorithms (Ed25519, RSA-PSS/SHA-512) plus the JOSE pair ES256 and PS384 the
//! approved plan names, verified through `ring`.

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use ring::signature::{self, UnparsedPublicKey};
use serde_json::Value;
use sha2::{Digest, Sha256};

/// The signature algorithms a key directory may publish.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SigAlg {
    /// Ed25519 — the Web Bot Auth default (`alg="ed25519"`).
    Ed25519,
    /// RSA-PSS with SHA-512 (`alg="rsa-pss-sha512"`, JWK `alg: "PS512"`).
    RsaPssSha512,
    /// RSA-PSS with SHA-384 (`alg="PS384"`).
    Ps384,
    /// ECDSA P-256 with SHA-256 (`alg="ES256"`).
    Es256,
}

impl SigAlg {
    /// The algorithm name as RFC 9421 / Web Bot Auth writes it in the signature parameters.
    pub fn as_str(self) -> &'static str {
        match self {
            SigAlg::Ed25519 => "ed25519",
            SigAlg::RsaPssSha512 => "rsa-pss-sha512",
            SigAlg::Ps384 => "PS384",
            SigAlg::Es256 => "ES256",
        }
    }

    /// Parse a claimed `alg` parameter. Aliases JOSE/Web Bot Auth spellings map to the same verifier.
    pub fn parse_claimed(raw: &str) -> Option<Self> {
        match raw {
            "ed25519" | "EdDSA" => Some(SigAlg::Ed25519),
            "rsa-pss-sha512" | "PS512" => Some(SigAlg::RsaPssSha512),
            "PS384" | "rsa-pss-sha384" => Some(SigAlg::Ps384),
            "ES256" | "ecdsa-p256-sha256" => Some(SigAlg::Es256),
            _ => None,
        }
    }
}

#[derive(Clone, Debug)]
pub enum KeyMaterial {
    Ed25519(Vec<u8>),
    Rsa { n: Vec<u8>, e: Vec<u8> },
    EcP256 { x: Vec<u8>, y: Vec<u8> },
}

/// One directory key: its derived RFC 7638 thumbprint (`keyid`), algorithm and public material.
#[derive(Clone, Debug)]
pub struct VerifierKey {
    pub keyid: String,
    pub alg: SigAlg,
    pub material: KeyMaterial,
}

impl VerifierKey {
    /// Verify `signature` over `message`; any malformed key/signature is simply "does not verify".
    pub fn verify(&self, message: &[u8], signature: &[u8]) -> bool {
        match (&self.material, self.alg) {
            (KeyMaterial::Ed25519(pubkey), SigAlg::Ed25519) => {
                UnparsedPublicKey::new(&signature::ED25519, pubkey)
                    .verify(message, signature)
                    .is_ok()
            }
            (KeyMaterial::Rsa { n, e }, SigAlg::RsaPssSha512) => {
                let parts = signature::RsaPublicKeyComponents {
                    n: n.as_slice(),
                    e: e.as_slice(),
                };
                parts
                    .verify(&signature::RSA_PSS_2048_8192_SHA512, message, signature)
                    .is_ok()
            }
            (KeyMaterial::Rsa { n, e }, SigAlg::Ps384) => {
                let parts = signature::RsaPublicKeyComponents {
                    n: n.as_slice(),
                    e: e.as_slice(),
                };
                parts
                    .verify(&signature::RSA_PSS_2048_8192_SHA384, message, signature)
                    .is_ok()
            }
            (KeyMaterial::EcP256 { x, y }, SigAlg::Es256) if x.len() == 32 && y.len() == 32 => {
                let mut point = Vec::with_capacity(65);
                point.push(0x04);
                point.extend_from_slice(x);
                point.extend_from_slice(y);
                let key = UnparsedPublicKey::new(&signature::ECDSA_P256_SHA256_FIXED, &point);
                if key.verify(message, signature).is_ok() {
                    return true;
                }
                // JOSE/WebCrypto produce r||s (P1363); some RFC 9421 signers emit ASN.1 DER.
                UnparsedPublicKey::new(&signature::ECDSA_P256_SHA256_ASN1, &point)
                    .verify(message, signature)
                    .is_ok()
            }
            _ => false,
        }
    }
}

fn b64url(raw: &str) -> Option<Vec<u8>> {
    if let Ok(bytes) = URL_SAFE_NO_PAD.decode(raw) {
        return Some(bytes);
    }
    let trimmed = raw.trim_end_matches('=');
    URL_SAFE_NO_PAD.decode(trimmed).ok()
}

fn b64url_encode(bytes: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(bytes)
}

fn thumbprint(canonical: &str) -> String {
    b64url_encode(Sha256::digest(canonical.as_bytes()).as_slice())
}

/// Build a directory verifier from a public JWK. `None` for an unsupported or malformed key (a key
/// we cannot use is skipped, never fatal). The `kid` member is ignored on purpose: the key id is
/// DERIVED from the key (RFC 7638), so a document cannot claim one.
pub fn verifier_from_jwk(jwk: &Value) -> Option<VerifierKey> {
    let obj = jwk.as_object()?;
    let member = |k: &str| obj.get(k).and_then(Value::as_str);
    let kty = member("kty")?;
    let declared_alg = member("alg");
    match kty {
        "OKP" if member("crv") == Some("Ed25519") => {
            if declared_alg.is_some_and(|a| a != "EdDSA" && a != "ed25519") {
                return None;
            }
            let x = member("x")?;
            let bytes = b64url(x)?;
            if bytes.len() != 32 {
                return None;
            }
            let canonical = format!(r#"{{"crv":"Ed25519","kty":"OKP","x":"{x}"}}"#);
            Some(VerifierKey {
                keyid: thumbprint(&canonical),
                alg: SigAlg::Ed25519,
                material: KeyMaterial::Ed25519(bytes),
            })
        }
        "RSA" => {
            let alg = match declared_alg? {
                "PS512" => SigAlg::RsaPssSha512,
                "PS384" => SigAlg::Ps384,
                _ => return None,
            };
            let (n, e) = (member("n")?, member("e")?);
            let n_bytes = b64url(n)?;
            let e_bytes = b64url(e)?;
            // A modulus below 2048 bits cannot carry a PSS signature with the SHA-512/384 salt.
            if n_bytes.len() < 256 || e_bytes.is_empty() {
                return None;
            }
            let canonical = format!(r#"{{"e":"{e}","kty":"RSA","n":"{n}"}}"#);
            Some(VerifierKey {
                keyid: thumbprint(&canonical),
                alg,
                material: KeyMaterial::Rsa {
                    n: n_bytes,
                    e: e_bytes,
                },
            })
        }
        "EC" if member("crv") == Some("P-256") => {
            if declared_alg.is_some_and(|a| a != "ES256" && a != "ecdsa-p256-sha256") {
                return None;
            }
            let (x, y) = (member("x")?, member("y")?);
            let xb = b64url(x)?;
            let yb = b64url(y)?;
            if xb.len() != 32 || yb.len() != 32 {
                return None;
            }
            let canonical = format!(r#"{{"crv":"P-256","kty":"EC","x":"{x}","y":"{y}"}}"#);
            Some(VerifierKey {
                keyid: thumbprint(&canonical),
                alg: SigAlg::Es256,
                material: KeyMaterial::EcP256 { x: xb, y: yb },
            })
        }
        _ => None,
    }
}

/// RFC 7638 thumbprint of any supported public JWK (used by tests and the committed test directory).
pub fn jwk_thumbprint(jwk: &Value) -> Option<String> {
    verifier_from_jwk(jwk).map(|v| v.keyid)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn thumbprints_are_the_rfc_7638_form() {
        // OKP: crv < kty < x. Public test key from RFC 9421 Appendix B.1.4.
        let x = concat!("JrQLj5P_89iXES9-vFgrIy29clF9", "CC_oPPsw3c5D0bs");
        let jwk = serde_json::json!({"kty": "OKP", "crv": "Ed25519", "x": x});
        let canonical = format!(r#"{{"crv":"Ed25519","kty":"OKP","x":"{x}"}}"#);
        assert_eq!(
            jwk_thumbprint(&jwk).as_deref(),
            Some(b64url_encode(Sha256::digest(canonical.as_bytes()).as_slice()).as_str())
        );
        // Unsupported key types are skipped, not fatal.
        assert!(verifier_from_jwk(&serde_json::json!({"kty": "oct", "k": "x"})).is_none());
    }

    #[test]
    fn the_catalog_public_test_key_thumbprint_matches_the_committed_directory() {
        let x = concat!("4nkINtJ8FehTtYKwSpjbfRPr", "O1E_3pvIRqJrpRSKULE");
        let jwk = serde_json::json!({"kty": "OKP", "crv": "Ed25519", "x": x});
        assert_eq!(
            jwk_thumbprint(&jwk).as_deref(),
            Some(concat!("4HaQRMmY3NdcpZHTMNMzXl86pTY5", "OGj6J2YiSuOWk18"))
        );
    }
}
