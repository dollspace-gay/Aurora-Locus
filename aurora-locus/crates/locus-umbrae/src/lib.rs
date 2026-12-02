//! Umbrae for Locus: the permissioned-data protocol pieces a PDS hosts, on
//! the published Umbrae crates (`umbrae-core`, `umbrae-lexicons`).
//!
//! Locus encodes records with proto-blue; Umbrae has its own DRISL, CID
//! and curve types. The two meet here, at strings and bytes, and nowhere
//! else: a record's CID goes across as its base32 string, a record's
//! bytes as the DAG-CBOR proto-blue wrote (which Umbrae's strict decoder
//! must accept as canonical).
//!
//! No I/O, no database, no HTTP: callers in locus-store and locus-http
//! own those.

use proto_blue_lex_data::Cid;
use thiserror::Error;

pub mod kem;

pub use umbrae;
pub use umbrae_core;
pub use umbrae_lexicons;
pub use umbrae_sync;

/// Bytes proto-blue wrote that Umbrae can't take as they are.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum BridgeError {
    #[error("not canonical DRISL: {0:?}")]
    Drisl(umbrae_core::DrislError),
    #[error("not a CID Umbrae reads: {0:?}")]
    Cid(umbrae_core::CidError),
}

/// A proto-blue CID as Umbrae's.
pub fn cid(cid: &Cid) -> Result<umbrae_core::Cid, BridgeError> {
    umbrae_core::Cid::parse(&cid.to_string_base32()).map_err(BridgeError::Cid)
}

/// A record proto-blue encoded, as Umbrae's DRISL value. Refuses bytes
/// that aren't canonical, so a record Locus stores is one every
/// implementation of the protocol hashes the same way.
pub fn record_value(bytes: &[u8]) -> Result<umbrae_core::Value, BridgeError> {
    umbrae_core::drisl::decode(bytes).map_err(BridgeError::Drisl)
}

/// An account's signing key (a secp256k1 scalar, as Locus stores it) as
/// the signer Umbrae's tokens take.
pub fn k256_signer(private_key: &[u8]) -> Option<umbrae_core::tokens::Signer> {
    k256::ecdsa::SigningKey::from_slice(private_key)
        .ok()
        .map(umbrae_core::tokens::Signer::K256)
}

/// A syncer's key for a space credential: the P-256 key the credential is
/// bound to (`cnf.kid`), signing each use of it.
pub struct CredentialKey(p256::ecdsa::SigningKey);

impl CredentialKey {
    #[must_use]
    pub fn generate() -> Self {
        Self(p256::ecdsa::SigningKey::random(&mut rand_core::OsRng))
    }

    /// The `did:key` a credential is bound to.
    #[must_use]
    pub fn did_key(&self) -> String {
        umbrae_core::didkey::format_p256(&self.0.verifying_key().into())
    }

    /// The `Signature-Input` and `Signature` values for presenting a
    /// credential (the whole `Authorization` value) to `audience`.
    #[must_use]
    pub fn sign_use(
        &self,
        authorization: &str,
        audience: &str,
    ) -> umbrae_core::httpsig::SignatureFields {
        umbrae_core::httpsig::sign_credential_use(authorization, audience, &self.0)
    }

    /// The credential `token` (already verified: issued by the space's
    /// authority, for `space`, bound to this key) with this key, as
    /// umbrae-sync presents it. For an app authorized by its own client
    /// attestation, with no delegation, which umbrae-sync's `authorize`
    /// doesn't make.
    #[must_use]
    pub fn into_sync_credential(
        self,
        space: &umbrae_core::SpaceRef,
        token: &str,
        expires_at: i64,
        space_rev: Option<&str>,
    ) -> Option<umbrae_sync::Credential> {
        use base64::Engine as _;
        let key = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(self.0.to_bytes());
        serde_json::from_value(serde_json::json!({
            "space": space.to_string(),
            "token": token,
            "key": key,
            "expires_at": expires_at,
            "space_rev": space_rev,
        }))
        .ok()
    }
}

/// An app's client key (P-256): published in its client metadata's JWKS,
/// signing its client attestations to space hosts.
pub struct AppKey(p256::ecdsa::SigningKey);

impl AppKey {
    /// A new key's 32-byte scalar, for storing.
    #[must_use]
    pub fn generate_bytes() -> zeroize::Zeroizing<Vec<u8>> {
        zeroize::Zeroizing::new(
            p256::ecdsa::SigningKey::random(&mut rand_core::OsRng)
                .to_bytes()
                .to_vec(),
        )
    }

    #[must_use]
    pub fn from_bytes(bytes: &[u8]) -> Option<Self> {
        p256::ecdsa::SigningKey::from_slice(bytes).ok().map(Self)
    }

    /// The public key as a JWK.
    #[must_use]
    pub fn jwk(&self, kid: &str) -> serde_json::Value {
        use base64::Engine;
        let b64 = |b: &[u8]| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(b);
        let point = self.0.verifying_key().to_encoded_point(false);
        serde_json::json!({
            "kty": "EC", "crv": "P-256", "alg": "ES256", "use": "sig", "kid": kid,
            "x": b64(point.x().map(|x| x.as_slice()).unwrap_or_default()),
            "y": b64(point.y().map(|y| y.as_slice()).unwrap_or_default()),
        })
    }

    /// A client attestation to the host of `authority`'s spaces.
    #[must_use]
    pub fn attestation(&self, client_id: &str, authority: &str, kid: &str, now: i64) -> String {
        umbrae_core::tokens::create_client_attestation(
            client_id,
            authority,
            Some(kid),
            &umbrae_core::tokens::Signer::P256(self.0.clone()),
            now,
        )
    }
}

/// A JSON value as a DRISL value (atproto JSON: no floats; `$bytes` and
/// `$link` objects stay maps, which policy objects never hold).
#[must_use]
pub fn drisl_from_json(v: &serde_json::Value) -> umbrae_core::Value {
    use serde_json::Value as J;
    use umbrae_core::Value as D;
    match v {
        J::Null => D::Null,
        J::Bool(b) => D::Bool(*b),
        J::Number(n) => n.as_i64().map_or(D::Null, D::Integer),
        J::String(s) => D::Text(s.clone()),
        J::Array(a) => D::Array(a.iter().map(drisl_from_json).collect()),
        J::Object(m) => D::Map(
            m.iter()
                .map(|(k, v)| (k.clone(), drisl_from_json(v)))
                .collect(),
        ),
    }
}

/// A DRISL value as JSON (bytes as `$bytes`, links as `$link`).
#[must_use]
pub fn drisl_to_json(v: &umbrae_core::Value) -> serde_json::Value {
    use base64::Engine;
    use serde_json::{Value as J, json};
    use umbrae_core::Value as D;
    match v {
        D::Null => J::Null,
        D::Bool(b) => J::Bool(*b),
        D::Integer(i) => json!(i),
        D::Float(f) => json!(f),
        D::Bytes(b) => {
            json!({"$bytes": base64::engine::general_purpose::STANDARD_NO_PAD.encode(b)})
        }
        D::Text(s) => J::String(s.clone()),
        D::Array(a) => J::Array(a.iter().map(drisl_to_json).collect()),
        D::Map(m) => J::Object(
            m.iter()
                .map(|(k, v)| (k.clone(), drisl_to_json(v)))
                .collect(),
        ),
        D::Link(c) => json!({"$link": c.to_string()}),
    }
}

/// A space policy object from JSON, normalized (defaults filled in,
/// unknown fields dropped).
pub fn policy_from_json(
    v: &serde_json::Value,
) -> Result<umbrae_core::Policy, umbrae_core::PolicyError> {
    match drisl_from_json(v) {
        umbrae_core::Value::Map(m) => umbrae_core::Policy::from_map(&m),
        _ => Err(umbrae_core::PolicyError::Invalid(
            "policy must be an object",
        )),
    }
}

/// A policy as the JSON object it's stored and answered as.
#[must_use]
pub fn policy_to_json(p: &umbrae_core::Policy) -> serde_json::Value {
    drisl_to_json(&umbrae_core::Value::Map(p.to_map()))
}

/// The record's contribution to a space repo's set hash.
pub fn set_hash_element(collection: &str, rkey: &str, cid: &Cid) -> String {
    umbrae_core::lthash::record_element(collection, rkey, &cid.to_string_base32())
}

#[cfg(test)]
mod tests;
