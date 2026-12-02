//! Locus as an Umbrae app (setting `umbrae.app`): the service
//! (`#umbrae_app` on this PDS's service DID) that Umbrae communities and
//! private accounts name as their spaces' managing app, and its identity as
//! an OAuth client: client metadata with a JWKS, whose key signs the client
//! attestations it presents to space hosts when it syncs spaces kept on
//! other PDSes.

use std::sync::Arc;

use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use locus_umbrae::AppKey;
use serde_json::json;

use crate::error::{XrpcError, XrpcResult};
use crate::state::AppState;

/// The service fragment the app is reached at.
pub const SERVICE_FRAGMENT: &str = "umbrae_app";

/// The secret holding the app's client key.
const KEY_SECRET: &str = "umbrae/app_client_key";
const KID: &str = "umbrae-app-1";

/// Whether this PDS runs as an Umbrae app.
#[must_use]
pub fn enabled(s: &AppState) -> bool {
    s.snapshot().bool("umbrae.app")
}

/// The app's service reference (`did#umbrae_app`): what a policy's
/// `managingApp` names.
#[must_use]
pub fn service_ref(s: &AppState) -> String {
    format!("{}#{SERVICE_FRAGMENT}", s.service_did)
}

/// The app's OAuth client_id: its client metadata's URL.
#[must_use]
pub fn client_id(s: &AppState) -> String {
    format!("{}/umbrae/client-metadata.json", s.public_url)
}

/// The app's client key, made on first use.
async fn key(s: &AppState) -> XrpcResult<AppKey> {
    if let Some(bytes) = s.store.get_secret(KEY_SECRET, &s.master_key).await? {
        return AppKey::from_bytes(&bytes).ok_or_else(|| XrpcError::hidden(&"a bad app key"));
    }
    let mut tx = s.store.begin().await?;
    tx.put_secret_if_absent(KEY_SECRET, &AppKey::generate_bytes(), &s.master_key)
        .await?;
    tx.commit().await?;
    let bytes = s
        .store
        .get_secret(KEY_SECRET, &s.master_key)
        .await?
        .ok_or_else(|| XrpcError::hidden(&"the app key vanished"))?;
    AppKey::from_bytes(&bytes).ok_or_else(|| XrpcError::hidden(&"a bad app key"))
}

/// A client attestation to the host of `authority`'s spaces.
pub async fn attestation(s: &AppState, authority: &str) -> XrpcResult<String> {
    let k = key(s).await?;
    Ok(k.attestation(
        &client_id(s),
        authority,
        KID,
        locus_core::time::now_ms() / 1000,
    ))
}

fn not_found() -> Response {
    StatusCode::NOT_FOUND.into_response()
}

/// `/umbrae/client-metadata.json`.
pub async fn client_metadata(State(s): State<Arc<AppState>>) -> Response {
    if !enabled(&s) {
        return not_found();
    }
    let base = &s.public_url;
    Json(json!({
        "client_id": client_id(&s),
        "client_name": "Umbrae",
        "client_uri": base,
        "application_type": "web",
        "grant_types": ["authorization_code", "refresh_token"],
        "response_types": ["code"],
        "redirect_uris": [format!("{base}/umbrae/callback")],
        "scope": "atproto",
        "token_endpoint_auth_method": "private_key_jwt",
        "token_endpoint_auth_signing_alg": "ES256",
        "dpop_bound_access_tokens": true,
        "jwks_uri": format!("{base}/umbrae/jwks.json"),
    }))
    .into_response()
}

/// `/umbrae/jwks.json`.
pub async fn jwks(State(s): State<Arc<AppState>>) -> Response {
    if !enabled(&s) {
        return not_found();
    }
    match key(&s).await {
        Ok(k) => Json(json!({"keys": [k.jwk(KID)]})).into_response(),
        Err(e) => e.into_response(),
    }
}

pub fn routes() -> axum::Router<Arc<AppState>> {
    use axum::routing::get;
    axum::Router::new()
        .route("/umbrae/client-metadata.json", get(client_metadata))
        .route("/umbrae/jwks.json", get(jwks))
}
