//! Putting accounts' `#atproto_kem` keys in their DID documents: the
//! operator's `identity publish-kem-keys`, for accounts created before
//! Locus had KEM keys and for keys created unpublished (accounts that
//! migrated in).
//!
//! An account without a key gets one first. Then, by DID method:
//! - **did:plc:** a PLC operation adding the key, signed with a rotation
//!   key this PDS holds, then `#identity`. It can't be done when the
//!   document lists none of this PDS's rotation keys, or names another
//!   signing key (the account isn't fully here), or the DID is tombstoned.
//! - **a did:web this PDS hosts:** the key goes into the served document,
//!   then `#identity`.
//! - **any other did:web:** its controller has to add the key; this only
//!   notices when they have.
//!
//! Deactivated accounts are passed over until they're active again. Each
//! outcome is recorded on the key (published, or why it can't be), so a
//! run picks up where the last one stopped.

use std::sync::Arc;

use axum::Json;
use axum::extract::State;
use axum::http::HeaderMap;
use locus_core::locus_nsid;
use locus_store::accounts::Status;
use locus_umbrae::kem::{KemKey, VERIFICATION_METHOD};
use proto_blue_crypto::Keypair;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::admin_auth::{self, Role, Surface};
use crate::error::{XrpcError, XrpcResult};
use crate::identity::{PlcStep, emit_identity, plc_state, plc_update};
use crate::state::AppState;

/// What publishing one account's key came to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// This call put it in the document.
    Published,
    /// The document already named it.
    AlreadyPublished,
    /// This PDS can't put it there (the recorded reason).
    Unpublishable(&'static str),
    /// Passed over until a later run (deactivated).
    Skipped(&'static str),
    /// It failed; a later run tries again.
    Failed(String),
}

impl Outcome {
    fn json(&self, did: &str) -> Value {
        match self {
            Self::Published => json!({"did": did, "outcome": "published"}),
            Self::AlreadyPublished => json!({"did": did, "outcome": "alreadyPublished"}),
            Self::Unpublishable(r) => json!({"did": did, "outcome": "unpublishable", "reason": r}),
            Self::Skipped(r) => json!({"did": did, "outcome": "skipped", "reason": r}),
            Self::Failed(m) => json!({"did": did, "outcome": "failed", "reason": m}),
        }
    }
}

/// The account's KEM key, created (unpublished) if it has none.
async fn ensure_key(s: &AppState, did: &str) -> XrpcResult<String> {
    if let Some(k) = s.store.kem_key(did).await? {
        return Ok(k.did_key);
    }
    let key = KemKey::generate();
    let mut tx = s.store.begin().await?;
    let held = tx
        .put_kem_key(did, &key.did_key(), &key.to_bytes(), &s.master_key, false)
        .await?;
    tx.commit().await?;
    Ok(held)
}

async fn record(s: &AppState, did: &str, published: bool, reason: Option<&str>) -> XrpcResult<()> {
    let mut tx = s.store.begin().await?;
    tx.set_kem_key_state(did, published, reason).await?;
    tx.commit().await?;
    Ok(())
}

/// Publishes one account's KEM key, as far as this PDS can.
pub async fn publish_one(s: &AppState, did: &str) -> XrpcResult<Outcome> {
    let Some(account) = s.store.account_by_did(did).await? else {
        return Ok(Outcome::Skipped("no account"));
    };
    let kem = ensure_key(s, did).await?;
    if account.status == Status::Deactivated {
        return Ok(Outcome::Skipped("deactivated"));
    }
    let outcome = if did.starts_with("did:plc:") {
        publish_plc(s, did, &kem).await?
    } else if let Some(web) = s.store.hosted_did_web(did).await? {
        publish_hosted_web(s, did, &kem, web.doc.as_deref()).await?
    } else {
        // Someone else's document: notice when its controller added it.
        let names_it = s
            .resolvers()?
            .resolve_did(did, true)
            .await
            .ok()
            .flatten()
            .is_some_and(|d| {
                d.verification_method.iter().any(|m| {
                    m.id.ends_with(&format!("#{VERIFICATION_METHOD}"))
                        && m.public_key_multibase
                            .as_deref()
                            .is_some_and(|k| format!("did:key:{k}") == kem)
                })
            });
        if names_it {
            Outcome::AlreadyPublished
        } else {
            Outcome::Unpublishable("did-web")
        }
    };
    match &outcome {
        Outcome::Published | Outcome::AlreadyPublished => record(s, did, true, None).await?,
        Outcome::Unpublishable(r) => record(s, did, false, Some(r)).await?,
        Outcome::Skipped(_) | Outcome::Failed(_) => {}
    }
    if outcome == Outcome::Published {
        let _ = s.store.clear_did_doc(did).await;
        emit_identity(s, did).await?;
    }
    Ok(outcome)
}

async fn publish_plc(s: &AppState, did: &str, kem: &str) -> XrpcResult<Outcome> {
    let names_it = |op: &locus_identity::plc::Operation| {
        op.verification_methods
            .get(VERIFICATION_METHOD)
            .map(String::as_str)
            == Some(kem)
    };
    let current = match plc_state(s, did).await {
        Ok((Some(op), _)) => op,
        Ok((None, _)) => return Ok(Outcome::Unpublishable("tombstoned")),
        Err(e) => return Ok(Outcome::Failed(e.message())),
    };
    if names_it(&current) {
        return Ok(Outcome::AlreadyPublished);
    }
    if s.secrets
        .plc_keys
        .signer_for(&current.rotation_keys)
        .is_none()
    {
        return Ok(Outcome::Unpublishable("rotation-key-not-held"));
    }
    let signing = s.signing_key(did).await?;
    if current.verification_methods.get("atproto") != Some(&signing.did()) {
        return Ok(Outcome::Unpublishable("signing-key-not-held"));
    }
    match plc_update(s, did, names_it, |op| {
        op.verification_methods
            .insert(VERIFICATION_METHOD.to_owned(), kem.to_owned());
    })
    .await
    {
        Ok(true) => Ok(Outcome::Published),
        Ok(false) => Ok(Outcome::AlreadyPublished),
        Err(PlcStep::Refused(e) | PlcStep::Ambiguous(e)) => Ok(Outcome::Failed(e.message)),
    }
}

async fn publish_hosted_web(
    s: &AppState,
    did: &str,
    kem: &str,
    doc: Option<&str>,
) -> XrpcResult<Outcome> {
    let Some(mut doc) = doc.and_then(|d| serde_json::from_str::<Value>(d).ok()) else {
        return Ok(Outcome::Failed("the hosted document is empty".into()));
    };
    let id = format!("{did}#{VERIFICATION_METHOD}");
    let multibase = kem.trim_start_matches("did:key:");
    let methods = doc
        .get_mut("verificationMethod")
        .and_then(Value::as_array_mut)
        .ok_or_else(|| XrpcError::internal("hosted document without verification methods"))?;
    if let Some(m) = methods.iter().find(|m| m["id"] == json!(id)) {
        return Ok(if m["publicKeyMultibase"] == json!(multibase) {
            Outcome::AlreadyPublished
        } else {
            // A document must never name a KEM key this PDS doesn't hold.
            Outcome::Failed("the hosted document names another KEM key".into())
        });
    }
    methods.push(json!({
        "id": id,
        "type": "Multikey",
        "controller": did,
        "publicKeyMultibase": multibase,
    }));
    let mut tx = s.store.begin().await?;
    tx.set_hosted_did_web_doc(did, Some(&doc.to_string()))
        .await?;
    tx.commit().await?;
    Ok(Outcome::Published)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PublishInput {
    #[serde(default)]
    after: String,
    #[serde(default = "default_limit")]
    limit: i64,
    /// Try again the accounts recorded as unpublishable.
    #[serde(default)]
    retry: bool,
}

fn default_limit() -> i64 {
    10
}

/// `admin.identity.publishKemKeys`: one batch of accounts after `after`
/// (by DID). Returns each account's outcome and the cursor for the next
/// batch (absent when there are no more).
pub async fn publish_kem_keys(
    State(s): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(input): Json<PublishInput>,
) -> XrpcResult<Json<Value>> {
    let who = admin_auth::require(
        &s,
        &headers,
        locus_nsid!("admin.identity.publishKemKeys"),
        Surface::Locus,
        Role::Admin,
    )
    .await?;
    if s.role == locus_core::bootstrap::Role::Shard {
        return Err(XrpcError::invalid_request(
            "A shard holds no PLC rotation key; run this on the entryway",
        ));
    }
    let limit = input.limit.clamp(1, 100);
    let dids = s
        .store
        .kem_key_candidates(&input.after, limit, input.retry)
        .await?;
    let mut results = Vec::with_capacity(dids.len());
    let mut published = 0;
    for did in &dids {
        let outcome = publish_one(&s, did).await?;
        if outcome == Outcome::Published {
            published += 1;
        }
        results.push(outcome.json(did));
    }
    admin_auth::audit(
        &s,
        &who,
        "identity.publishKemKeys",
        None,
        Some(json!({"accounts": dids.len(), "published": published})),
    )
    .await;
    let mut out = json!({"results": results});
    if dids.len() as i64 == limit
        && let Some(last) = dids.last()
    {
        out["cursor"] = json!(last);
    }
    Ok(Json(out))
}

pub fn routes() -> axum::Router<Arc<AppState>> {
    axum::Router::new().route(
        concat!("/xrpc/", locus_nsid!("admin.identity.publishKemKeys")),
        axum::routing::post(publish_kem_keys),
    )
}
