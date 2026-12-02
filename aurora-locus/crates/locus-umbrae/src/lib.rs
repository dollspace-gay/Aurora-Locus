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

pub use umbrae_core;
pub use umbrae_lexicons;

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

/// The record's contribution to a space repo's set hash.
pub fn set_hash_element(collection: &str, rkey: &str, cid: &Cid) -> String {
    umbrae_core::lthash::record_element(collection, rkey, &cid.to_string_base32())
}

#[cfg(test)]
mod tests;
