//! atproto spaces: an account's own space repos (writes, reads, sync),
//! and the spaces whose authority is an account here.
//!
//! Space data never reaches the public repo, the firehose or the public
//! sync routes. Handlers here answer 5xx only through
//! [`XrpcError::hidden`], and never log space refs, DIDs or record content.

pub mod app;
pub mod app_admin;
pub mod appsync;
pub mod authorize;
pub mod community;
pub mod community_posts;
pub mod community_read;
pub mod handoff;
pub mod host;
pub mod migrate;
pub mod moving;
pub mod notifications;
pub mod notify;
pub mod private;
pub mod profile;
pub mod read;
pub mod write;

use axum::http::StatusCode;
use locus_auth::scopes::Target;
use locus_umbrae::umbrae_core::SpaceRef;

use crate::error::XrpcError;

/// Collections the PDS publishes from a space's configuration; nobody
/// writes them directly.
pub const PUBLISHED_COLLECTIONS: [&str; 2] =
    ["com.atproto.space.policy", "com.atproto.memberspace.member"];

/// The largest space record (DAG-CBOR): the spec's record limit.
pub const MAX_RECORD_BYTES: usize = 1024 * 1024;

/// A `space` parameter, strictly (`at:space/{did}/{type}/{skey}`).
pub(crate) fn parse_space(space: &str) -> Result<SpaceRef, XrpcError> {
    SpaceRef::parse(space).map_err(|e| XrpcError::invalid_request(format!("Invalid space: {e}")))
}

/// What a `space:` grant is checked against.
pub(crate) fn target(space: &SpaceRef) -> Target<'_> {
    Target {
        space_type: space.space_type(),
        authority: space.authority(),
        skey: space.skey(),
    }
}

pub(crate) fn space_not_found() -> XrpcError {
    XrpcError::named("SpaceNotFound", "Space not found")
}

/// `repo` must be the caller's own.
pub(crate) fn own_repo(repo: &str, caller: &str) -> Result<(), XrpcError> {
    if repo == caller {
        Ok(())
    } else {
        Err(XrpcError::new(
            StatusCode::FORBIDDEN,
            "Forbidden",
            "repo must match authenticated user",
        ))
    }
}

/// A record's `at:space/` URI.
pub(crate) fn record_uri(space: &SpaceRef, author: &str, collection: &str, rkey: &str) -> String {
    space
        .record(author, collection, rkey)
        .map_or_else(|_| String::new(), |u| u.to_string())
}
