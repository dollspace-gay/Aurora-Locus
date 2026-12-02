//! `com.atproto.space.authorizeSpaceSync`: a space credential for a syncer,
//! from the space's host (the authority's PDS, here), as the reference.
//!
//! The syncer brings a fresh P-256 key to bind the credential to, and may
//! bring:
//! - a delegation token, the user's (single use, signed with their
//!   `#atproto` key, addressed to this host): the account it reads as;
//! - a client attestation, the app's (single use, signed with a key from
//!   its OAuth client metadata's JWKS): the app it is;
//! - a notification registration, confirmed with a challenge the first
//!   time, then kept as long as the credential lives.
//!
//! The space's policy decides; a managed space asks its app, failing
//! closed. A refused account is told the space doesn't exist.

use std::sync::Arc;
use std::time::Duration;

use axum::Json;
use axum::extract::State;
use locus_store::accounts::Status;
use locus_umbrae::umbrae_core::policy::{Access, CredentialRefusal, authorize_credential};
use locus_umbrae::umbrae_core::tokens::{self, Expect, TokenKind};
use locus_umbrae::umbrae_core::{SpaceRef, didkey};
use serde::Deserialize;
use serde_json::{Value, json};

use super::host::active_policy;
use super::notify::authorized;
use super::{parse_space, space_not_found};
use crate::error::{XrpcError, XrpcResult};
use crate::state::AppState;

/// How long a credential lives (the reference's default; at most an hour).
const CREDENTIAL_TTL_S: i64 = 600;

fn now_s() -> i64 {
    locus_core::time::now_ms() / 1000
}

#[derive(Deserialize)]
pub struct Notify {
    endpoint: String,
    token: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AuthorizeInput {
    space: String,
    credential_key: String,
    delegation_token: Option<String>,
    client_attestation: Option<String>,
    notify: Option<Notify>,
}

/// The account a delegation token is from, for this space.
async fn verify_delegation(s: &AppState, jwt: &str, space: &SpaceRef) -> XrpcResult<String> {
    let bad = |m: &str| XrpcError::named("InvalidDelegationToken", m.to_owned());
    let parsed = tokens::parse(TokenKind::Delegation, jwt).map_err(|e| bad(&e.to_string()))?;
    let space_str = space.to_string();
    tokens::check_claims(
        &parsed,
        now_s(),
        &Expect {
            aud: None,
            sub: Some(&space_str),
        },
    )
    .map_err(|e| bad(&e.to_string()))?;
    let iss = parsed.claims.iss.clone();
    let verifies = |k: &Option<String>| {
        k.as_deref()
            .and_then(|k| didkey::parse_any(k).ok())
            .is_some_and(|key| tokens::verify_signature(&parsed, &key).is_ok())
    };
    let first = super::read::issuer_key(s, &iss, false).await;
    if !verifies(&first) {
        let fresh = super::read::issuer_key(s, &iss, true).await;
        if fresh == first || !verifies(&fresh) {
            return Err(bad("invalid token signature"));
        }
    }
    // Single use, until it would expire.
    let ttl_ms = ((parsed.claims.exp - now_s()).max(1) + tokens::CLOCK_SKEW_SEC) * 1000;
    if !s
        .unique(
            &format!("Space:delegation@{iss}"),
            &parsed.claims.jti,
            ttl_ms,
        )
        .await?
    {
        return Err(bad("token replayed"));
    }
    Ok(iss)
}

/// The client_id a client attestation proves, addressed to this space's
/// host.
async fn verify_attestation(s: &AppState, jwt: &str, space: &SpaceRef) -> XrpcResult<String> {
    let bad = |m: &str| XrpcError::named("InvalidClientAttestation", m.to_owned());
    let parsed =
        tokens::parse(TokenKind::ClientAttestation, jwt).map_err(|e| bad(&e.to_string()))?;
    let aud = tokens::space_host_aud(space.authority());
    tokens::check_claims(
        &parsed,
        now_s(),
        &Expect {
            aud: Some(&aud),
            sub: None,
        },
    )
    .map_err(|e| bad(&e.to_string()))?;
    let client_id = parsed.claims.iss.clone();
    if url::Url::parse(&client_id).is_err() {
        return Err(bad("client_id must be a URL"));
    }
    let jwks = crate::oauth::attestation_client_keys(s, &client_id)
        .await
        .map_err(|e| bad(&format!("couldn't get the client's keys: {e}")))?;
    let keys = jwks
        .get("keys")
        .and_then(Value::as_array)
        .cloned()
        .ok_or_else(|| bad("the client publishes no keys"))?;
    let kid = parsed.header.kid.as_deref();
    let ok = keys.iter().any(|k| {
        (kid.is_none() || k.get("kid").and_then(Value::as_str) == kid)
            && k.get("crv").and_then(Value::as_str) == Some("P-256")
            && match (
                k.get("x").and_then(Value::as_str),
                k.get("y").and_then(Value::as_str),
            ) {
                (Some(x), Some(y)) => tokens::p256_from_jwk(x, y)
                    .is_some_and(|key| tokens::verify_signature(&parsed, &key).is_ok()),
                _ => false,
            }
    });
    if !ok {
        return Err(bad("invalid attestation signature"));
    }
    let ttl_ms = ((parsed.claims.exp - now_s()).max(1) + tokens::CLOCK_SKEW_SEC) * 1000;
    if !s
        .unique(
            &format!("Space:attestation@{client_id}"),
            &parsed.claims.jti,
            ttl_ms,
        )
        .await?
    {
        return Err(bad("attestation replayed"));
    }
    Ok(client_id)
}

/// Confirms a new registration: the endpoint must echo a fresh challenge.
async fn confirm_registration(s: &AppState, space: &str, n: &Notify) -> XrpcResult<()> {
    let refused = || {
        XrpcError::named(
            "RegistrationNotConfirmed",
            "The notification endpoint didn't confirm the registration",
        )
    };
    // This PDS's own Umbrae app answers in process.
    if super::appsync::is_own_endpoint(s, &n.endpoint) {
        return if super::appsync::confirm_in_process(s, space, &n.token).await {
            Ok(())
        } else {
            Err(refused())
        };
    }
    let challenge = hex::encode(rand::random::<[u8; 16]>());
    let client = crate::pipethrough::client(s, true).map_err(|_| refused())?;
    let res = client
        .post(format!(
            "{}/xrpc/com.atproto.space.confirmRegistration",
            n.endpoint.trim_end_matches('/')
        ))
        .json(&json!({"space": space, "token": n.token, "challenge": challenge}))
        .timeout(Duration::from_secs(10))
        .send()
        .await
        .map_err(|_| refused())?;
    if !res.status().is_success() {
        return Err(refused());
    }
    let v: Value = res.json().await.map_err(|_| refused())?;
    if v.get("challenge").and_then(Value::as_str) == Some(challenge.as_str()) {
        Ok(())
    } else {
        Err(refused())
    }
}

pub async fn authorize_space_sync(
    State(s): State<Arc<AppState>>,
    Json(input): Json<AuthorizeInput>,
) -> XrpcResult<Json<Value>> {
    let space = parse_space(&input.space)?;
    if !didkey::is_p256(&input.credential_key) {
        return Err(XrpcError::invalid_request(
            "credentialKey must be a P-256 did:key",
        ));
    }
    if let Some(n) = &input.notify
        && (url::Url::parse(&n.endpoint).is_err() || n.token.is_empty() || n.token.len() > 512)
    {
        return Err(XrpcError::invalid_request("Invalid notify registration"));
    }
    let authority = space.authority();
    match s.store.account_by_did(authority).await? {
        Some(a) if a.status == Status::Takendown || a.status == Status::Suspended => {
            return Err(XrpcError::named("RepoTakendown", "Repo has been takendown"));
        }
        Some(a) if a.status == Status::Deactivated => {
            return Err(XrpcError::named(
                "RepoDeactivated",
                "Repo has been deactivated",
            ));
        }
        Some(a) if a.status != Status::Deleted => {}
        _ => return Err(space_not_found()),
    }
    let uri = space.to_string();
    // A deleted space says so, whoever asks.
    if s.store
        .space(&uri)
        .await?
        .is_some_and(|sp| sp.deleted_at.is_some())
    {
        return Err(XrpcError::named("SpaceDeleted", "Space has been deleted"));
    }
    let repo = match &input.delegation_token {
        Some(t) => Some(verify_delegation(&s, t, &space).await?),
        None => None,
    };
    let client_id = match &input.client_attestation {
        Some(a) => Some(verify_attestation(&s, a, &space).await?),
        None => None,
    };
    let policy = active_policy(&s, &uri).await?;
    let decided = async {
        let may_read = authorized(
            &s,
            &space,
            &policy,
            repo.as_deref(),
            Access::Read,
            client_id.as_deref(),
        )
        .await?;
        authorize_credential(&policy, may_read, client_id.as_deref()).map_err(|r| match r {
            CredentialRefusal::SpaceNotFound => space_not_found(),
            CredentialRefusal::AppNotAuthorized => {
                XrpcError::named("AppNotAuthorized", "App is not authorized for the space")
            }
        })
    }
    .await;
    if let Err(e) = decided {
        // A refusal ends the registration; an app that didn't answer doesn't.
        if e.status.is_client_error()
            && let Some(n) = &input.notify
        {
            let _ = s
                .store
                .remove_space_registration(&uri, &n.endpoint, &n.token, false)
                .await;
        }
        return Err(e);
    }
    if let Some(n) = &input.notify
        && !s
            .store
            .space_registration_exists(&uri, &n.endpoint, &n.token)
            .await?
    {
        confirm_registration(&s, &uri, n).await?;
    }
    let (_, private) = s
        .store
        .get_signing_key(authority, &s.master_key)
        .await?
        .ok_or_else(|| XrpcError::hidden(&"a space authority without a signing key"))?;
    let signer = locus_umbrae::k256_signer(&private)
        .ok_or_else(|| XrpcError::hidden(&"a signing key that isn't secp256k1"))?;
    let now = now_s();
    let credential = tokens::create_space_credential(
        &space,
        &input.credential_key,
        &signer,
        now,
        CREDENTIAL_TTL_S,
    )
    .map_err(|e| XrpcError::invalid_request(e.to_string()))?;
    if let Some(n) = &input.notify {
        let mut tx = s.store.begin().await?;
        // Not for a space deleted meanwhile.
        match tx.space_for_update(&uri).await? {
            Some(sp) if sp.deleted_at.is_none() => {}
            Some(_) => return Err(XrpcError::named("SpaceDeleted", "Space has been deleted")),
            None => return Err(space_not_found()),
        }
        tx.put_space_registration(&uri, &n.endpoint, &n.token, (now + CREDENTIAL_TTL_S) * 1000)
            .await?;
        tx.commit().await?;
    }
    let mut out = json!({"credential": credential});
    if let Some(rev) = s.store.space_rev(&uri).await? {
        out["spaceRev"] = json!(rev);
    }
    Ok(Json(out))
}

pub fn routes() -> axum::Router<Arc<AppState>> {
    axum::Router::new().route(
        "/xrpc/com.atproto.space.authorizeSpaceSync",
        axum::routing::post(authorize_space_sync),
    )
}
