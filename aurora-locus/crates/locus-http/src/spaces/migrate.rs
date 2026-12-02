//! Moving space data between hosts, as the reference:
//! - `com.atproto.space.importRepo`: an account's repo in a space, from a
//!   STAR archive its previous host exported (`getRepo`), replacing what's
//!   held here. The op log is reset and the repo moves to a new rev, so
//!   syncers resync. The published configuration records are left out; in
//!   the authority's own repo they're published again from the space's
//!   configuration;
//! - `exportSpaceMeta` / `importSpaceMeta`: a space's configuration (its
//!   policy, member list and writer set) for its authority's move.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, HeaderValue, header};
use axum::response::{IntoResponse, Response};
use locus_auth::scopes::{ManageOp, Operation, SpaceAction};
use locus_store::spaces::{PutSpaceRecord, SpaceRepo};
use locus_umbrae::policy_to_json;
use locus_umbrae::umbrae_core::policy::{MemberAccess, parse_policy_state};
use locus_umbrae::umbrae_core::repo_archive::read_repo_archive;
use locus_umbrae::umbrae_core::space_meta::{SpaceMetaArchive, Writer};
use locus_umbrae::umbrae_core::{LtHash, Policy, SpaceRef};
use serde::Deserialize;
use serde_json::{Value, json};

use super::host::{active_policy, member_write, policy_write};
use super::write::apply_published_writes;
use super::{PUBLISHED_COLLECTIONS, parse_space, space_not_found, target};
use crate::auth;
use crate::error::{XrpcError, XrpcResult};
use crate::state::AppState;

type St = State<Arc<AppState>>;

/// Republishes the authority's configuration records in its repo.
async fn republish(s: &AppState, authority: &str, space: &SpaceRef) -> XrpcResult<()> {
    let uri = space.to_string();
    let policy = active_policy(s, &uri).await?;
    let mut writes: Vec<_> = policy_write(s, authority, &uri, &policy)
        .await?
        .into_iter()
        .collect();
    let mut tx = s.store.begin().await?;
    let members = tx.all_space_members(&uri).await?;
    tx.rollback().await?;
    for (did, read, write) in members {
        if let Some(w) = member_write(
            s,
            authority,
            &uri,
            &policy,
            &did,
            Some(MemberAccess { read, write }),
        )
        .await?
        {
            writes.push(w);
        }
    }
    apply_published_writes(s, authority, space, &writes).await?;
    Ok(())
}

pub async fn import_repo(State(s): St, headers: HeaderMap, body: Bytes) -> XrpcResult<Json<Value>> {
    let authed = auth::authorization(&s, &headers, auth::FULL, &[], auth::any_scope).await?;
    let account = auth::account_checked(&s, &authed.did, false).await?;
    let did = account.did;
    let (commit, records) = read_repo_archive(&body)
        .map_err(|e| XrpcError::named("InvalidRepoFile", format!("Invalid STAR: {e:?}")))?;
    if commit.repo() != did {
        return Err(XrpcError::named(
            "RepoMismatch",
            "Repo does not match the authenticated account",
        ));
    }
    let space = commit.space().clone();
    // Replacing the whole repo takes full access to the space.
    auth::require(&authed, |p| {
        p.assert_space(&target(&space), &Operation::Read)?;
        for a in [
            SpaceAction::Create,
            SpaceAction::Update,
            SpaceAction::Delete,
        ] {
            p.assert_space(&target(&space), &Operation::Write(a, "*"))?;
        }
        Ok(())
    })?;
    let uri = space.to_string();
    let mut tx = s.store.begin().await?;
    tx.lock_space_repo(&did, &uri).await?;
    if space.authority() == did {
        match tx.space_for_update(&uri).await? {
            Some(sp) if sp.deleted_at.is_none() => {}
            _ => return Err(space_not_found()),
        }
    }
    let mut existing: BTreeMap<(String, String), String> = tx
        .space_record_cids(&did, &uri)
        .await?
        .into_iter()
        .map(|(c, r, cid)| ((c, r), cid))
        .collect();
    let state = tx.space_repo(&did, &uri).await?;
    let rev = s
        .repo
        .tids()
        .next_after(state.as_ref().map(|st| st.rev.as_str()));
    let mut set = LtHash::new();
    let mut dropped = BTreeSet::new();
    for r in records
        .iter()
        .filter(|r| !PUBLISHED_COLLECTIONS.contains(&r.collection.as_str()))
    {
        let cid = r.cid.to_string();
        set.add_record(&r.collection, &r.rkey, &cid);
        let prev = existing.remove(&(r.collection.clone(), r.rkey.clone()));
        if prev.as_deref() == Some(cid.as_str()) {
            continue;
        }
        if prev.is_some() {
            dropped.extend(
                tx.space_record_blob_cids(&did, &uri, &r.collection, &r.rkey)
                    .await?,
            );
        }
        let value = proto_blue_lex_cbor::decode(&r.bytes).map_err(|_| {
            XrpcError::named("InvalidRepoFile", "Invalid STAR: a record isn't DAG-CBOR")
        })?;
        let blobs = locus_repo::import::import_blob_cids(&value);
        tx.put_space_record(
            &did,
            &uri,
            &PutSpaceRecord {
                collection: &r.collection,
                rkey: &r.rkey,
                cid: &cid,
                value: &r.bytes,
                repo_rev: &rev,
                blobs: &blobs,
            },
        )
        .await?;
    }
    // What's held here and not in the archive goes.
    for ((collection, rkey), cid) in existing {
        // The authority's published configuration stays (and counts in the
        // set hash); publishing again below brings it in line.
        if PUBLISHED_COLLECTIONS.contains(&collection.as_str()) && space.authority() == did {
            set.add_record(&collection, &rkey, &cid);
            continue;
        }
        dropped.extend(
            tx.space_record_blob_cids(&did, &uri, &collection, &rkey)
                .await?,
        );
        tx.delete_space_record(&did, &uri, &collection, &rkey)
            .await?;
    }
    for cid in &dropped {
        tx.orphan_blob_if_unreferenced(&did, cid).await?;
    }
    tx.clear_space_oplog(&did, &uri).await?;
    tx.set_space_repo(
        &did,
        &uri,
        &SpaceRepo {
            rev,
            set_hash: set.state().to_vec(),
        },
    )
    .await?;
    tx.commit().await?;
    if space.authority() == did {
        republish(&s, &did, &space).await?;
    }
    Ok(Json(json!({})))
}

#[derive(Deserialize)]
pub struct SpaceParam {
    space: String,
}

/// A space's configuration, for its authority's move: its policy, member
/// list and live writers.
pub async fn export_space_meta(
    State(s): St,
    headers: HeaderMap,
    Query(p): Query<SpaceParam>,
) -> XrpcResult<Response> {
    let space = parse_space(&p.space)?;
    let authed = auth::authorization(
        &s,
        &headers,
        auth::FULL,
        &[locus_auth::session::SCOPE_TAKENDOWN],
        auth::any_scope,
    )
    .await?;
    auth::require(&authed, |perm| {
        perm.assert_space(&target(&space), &Operation::ReadSelf)
    })?;
    if space.authority() != authed.did {
        return Err(XrpcError::named("NotAuthorized", "Not the space authority"));
    }
    let uri = space.to_string();
    let policy = active_policy(&s, &uri).await?;
    let mut policy_state = Vec::new();
    if matches!(policy, Policy::Member(_)) {
        let mut tx = s.store.begin().await?;
        let members = tx.all_space_members(&uri).await?;
        tx.rollback().await?;
        for (did, read, write) in members {
            policy_state.push(locus_umbrae::umbrae_core::policy::member_state_entry(
                &did,
                MemberAccess { read, write },
            ));
        }
    }
    let mut writers = Vec::new();
    let mut after = String::new();
    loop {
        let page = s.store.list_space_writers(&uri, &after, 1000).await?;
        let Some(last) = page.last().map(|w| w.1.clone()) else {
            break;
        };
        for (did, space_rev, repo_rev, data, removed) in page {
            if removed {
                continue;
            }
            let data: [u8; 32] = data
                .try_into()
                .map_err(|_| XrpcError::hidden(&"a writer's data isn't 32 bytes"))?;
            writers.push(Writer {
                did,
                repo_rev,
                data,
                space_rev,
            });
        }
        after = last;
    }
    let archive = SpaceMetaArchive {
        space: space.clone(),
        policy: policy.to_map(),
        policy_state,
        writers,
    };
    let bytes = archive
        .encode()
        .map_err(|e| XrpcError::hidden(&format!("{e:?}")))?;
    Ok((
        [(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/vnd.dasl.star"),
        )],
        bytes,
    )
        .into_response())
}

/// A space's configuration from its previous host: the space (a deleted
/// one comes back), policy, member list and writer set. Nothing is
/// published here; importRepo does that.
pub async fn import_space_meta(
    State(s): St,
    headers: HeaderMap,
    body: Bytes,
) -> XrpcResult<Json<Value>> {
    let bad = |m: String| XrpcError::named("InvalidSpaceMeta", m);
    let archive = SpaceMetaArchive::decode(&body).map_err(|e| bad(format!("{e:?}")))?;
    let space = archive.space.clone();
    let authed = auth::authorization(&s, &headers, auth::FULL, &[], auth::any_scope).await?;
    auth::account_checked(&s, &authed.did, false).await?;
    auth::require(&authed, |p| {
        p.assert_space(&target(&space), &Operation::Manage(ManageOp::Create))?;
        p.assert_space(&target(&space), &Operation::Manage(ManageOp::Update))
    })?;
    if space.authority() != authed.did {
        return Err(XrpcError::named("NotAuthorized", "Not the space authority"));
    }
    let policy = Policy::from_map(&archive.policy).map_err(|e| match e {
        locus_umbrae::umbrae_core::PolicyError::Unsupported(t) => {
            XrpcError::named("UnsupportedPolicy", format!("Unsupported policy: {t}"))
        }
        e => bad(e.to_string()),
    })?;
    let members = parse_policy_state(&policy, &archive.policy_state)
        .map_err(|e| bad(format!("Unrecognized policy state: {e}")))?;
    let uri = space.to_string();
    let mut tx = s.store.begin().await?;
    tx.create_space(
        &locus_store::spaces::Space {
            uri: uri.clone(),
            authority: authed.did.clone(),
            space_type: space.space_type().to_owned(),
            skey: space.skey().to_owned(),
            created_at: locus_core::time::now_ms(),
            deleted_at: None,
        },
        &policy_to_json(&policy).to_string(),
    )
    .await?;
    tx.remove_all_space_members(&uri).await?;
    for (did, access) in &members {
        tx.put_space_member(&uri, did, access.read, access.write)
            .await?;
    }
    let writers: Vec<_> = archive
        .writers
        .iter()
        .map(|w| {
            (
                w.did.clone(),
                w.repo_rev.clone(),
                w.data.to_vec(),
                w.space_rev.clone(),
            )
        })
        .collect();
    tx.import_space_writers(&uri, &writers).await?;
    tx.commit().await?;
    Ok(Json(json!({})))
}

pub fn routes() -> axum::Router<Arc<AppState>> {
    use axum::routing::{get, post};
    axum::Router::new()
        .route("/xrpc/com.atproto.space.importRepo", post(import_repo))
        .route(
            "/xrpc/com.atproto.space.exportSpaceMeta",
            get(export_space_meta),
        )
        .route(
            "/xrpc/com.atproto.space.importSpaceMeta",
            post(import_space_meta),
        )
}
