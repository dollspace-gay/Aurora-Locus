//! An account's `#atproto_kem` key: a P-256 key, separate from its signing
//! key, that a syncer encapsulates against for the shared secret behind
//! commit and record MACs. The PDS holds the private key (sealed like
//! signing keys) and publishes the public key in the DID document.

use p256::SecretKey;
use p256::elliptic_curve::Generate as _;
use thiserror::Error;
use zeroize::Zeroizing;

/// The DID document's verification method name for the key.
pub const VERIFICATION_METHOD: &str = "atproto_kem";

#[derive(Debug, Error, PartialEq, Eq)]
pub enum KemKeyError {
    #[error("not a P-256 private key")]
    PrivateKey,
    #[error("{0}")]
    KeyShare(String),
}

/// An account's KEM private key.
pub struct KemKey(SecretKey);

impl std::fmt::Debug for KemKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("KemKey").field(&self.did_key()).finish()
    }
}

impl KemKey {
    #[must_use]
    pub fn generate() -> Self {
        Self(SecretKey::generate())
    }

    /// From its 32-byte scalar, as [`KemKey::to_bytes`] gives it.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, KemKeyError> {
        SecretKey::from_slice(bytes)
            .map(Self)
            .map_err(|_| KemKeyError::PrivateKey)
    }

    /// The 32-byte scalar, for sealing.
    #[must_use]
    pub fn to_bytes(&self) -> Zeroizing<Vec<u8>> {
        Zeroizing::new(self.0.to_bytes().to_vec())
    }

    /// The public key as the `did:key` the DID document publishes.
    #[must_use]
    pub fn did_key(&self) -> String {
        umbrae_core::didkey::format_p256(&self.0.public_key())
    }

    /// The shared secret for a syncer's key share (a P-256 `did:key`).
    pub fn shared_secret(&self, key_share: &str) -> Result<Zeroizing<[u8; 32]>, KemKeyError> {
        umbrae_core::kem::decapsulate(&self.0, key_share)
            .map(Zeroizing::new)
            .map_err(|e| KemKeyError::KeyShare(e.to_string()))
    }
}

/// Whether `did_key` is a P-256 `did:key`, as a KEM key must be.
#[must_use]
pub fn is_kem_did_key(did_key: &str) -> bool {
    umbrae_core::didkey::is_p256(did_key)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_syncer_and_the_host_share_a_secret() {
        let key = KemKey::generate();
        let did_key = key.did_key();
        assert!(did_key.starts_with("did:key:zDn"), "{did_key}");
        assert!(is_kem_did_key(&did_key));
        let syncer = umbrae_core::kem::encapsulate(&did_key).unwrap();
        assert_eq!(
            *key.shared_secret(&syncer.key_share).unwrap(),
            syncer.shared_secret
        );
        // Sealed and opened again, it's the same key.
        let again = KemKey::from_bytes(&key.to_bytes()).unwrap();
        assert_eq!(again.did_key(), did_key);
        // Another key derives another secret.
        let other = KemKey::generate();
        assert_ne!(
            *other.shared_secret(&syncer.key_share).unwrap(),
            syncer.shared_secret
        );
        assert!(key.shared_secret("did:key:zQ3shnotp256").is_err());
        assert!(KemKey::from_bytes(&[0u8; 32]).is_err());
        assert!(!is_kem_did_key(
            "did:key:zQ3shXjHeiBuRCKmM36cuYnm7YEMzhGnCmCyW92sRJ9pribSF"
        ));
    }
}
