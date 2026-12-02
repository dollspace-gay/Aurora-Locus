//! Spaces whose authority is an account here: `com.atproto.space.createSpace`,
//! `updateSpace`, `deleteSpace`, `getSpace`, and the memberspace member
//! list (`com.atproto.memberspace.putMembers`, `removeMembers`,
//! `listMembers`).
//!
//! The policy is normalized by umbrae-core (defaults filled in, unknown
//! fields dropped), so what's stored is exactly what's enforced. A policy
//! that asks for it is published as `com.atproto.space.policy/self`, and a
//! member list as `com.atproto.memberspace.member/<did>` records, in the
//! authority's own repo in the space: an ordinary space write, readable
//! only by the space's readers. A personal space publishes nothing.

use std::sync::Arc;

use axum::Json;
use axum::extract::{Query, State};
use axum::http::HeaderMap;
use locus_auth::scopes::{ManageOp, Operation};
use locus_umbrae::umbrae_core::policy::{MemberAccess, did_to_record_key};
use locus_umbrae::umbrae_core::{Policy, PolicyError, SpaceRef};
use locus_umbrae::{policy_from_json, policy_to_json};
use serde::Deserialize;
use serde_json::{Value, json};

use super::write::{SpaceWrite, apply_published_writes};
use super::{parse_space, space_not_found, target};
use crate::auth;
use crate::error::{XrpcError, XrpcResult};
use crate::state::AppState;

type St = State<Arc<AppState>>;

const POLICY_RECORD: &str = "com.atproto.space.policy";
const MEMBER_RECORD: &str = "com.atproto.memberspace.member";

fn policy_error(e: &PolicyError) -> XrpcError {
    match e {
        PolicyError::Unsupported(t) => {
            XrpcError::named("UnsupportedPolicy", format!("Unsupported policy: {t}"))
        }
        PolicyError::Invalid(why) => XrpcError::invalid_request(format!("Invalid policy: {why}")),
    }
}

fn not_authority() -> XrpcError {
    XrpcError::named("NotAuthorized", "Not the space authority")
}

/// The caller, checked as the space's authority: a full session or OAuth
/// token (with the grant for `op`), and the space's authority. `active`
/// also refuses a taken-down or deactivated account.
async fn authority(
    s: &AppState,
    headers: &HeaderMap,
    space: &SpaceRef,
    op: Operation<'_>,
    active: bool,
) -> XrpcResult<String> {
    let authed = auth::authorization(s, headers, auth::FULL, &[], auth::any_scope).await?;
    if active {
        auth::account_checked(s, &authed.did, true).await?;
    }
    auth::require(&authed, |p| p.assert_space(&target(space), &op))?;
    if space.authority() != authed.did {
        return Err(not_authority());
    }
    Ok(authed.did)
}

/// The policy of a live space here.
pub(crate) async fn active_policy(s: &AppState, space: &str) -> XrpcResult<Policy> {
    match s.store.space(space).await? {
        Some(sp) if sp.deleted_at.is_none() => {}
        _ => return Err(space_not_found()),
    }
    let raw = s
        .store
        .space_policy(space)
        .await?
        .ok_or_else(space_not_found)?;
    let json: Value = serde_json::from_str(&raw).map_err(|e| XrpcError::hidden(&e))?;
    policy_from_json(&json).map_err(|e| XrpcError::hidden(&e))
}

/// A put of `value` at `collection/rkey` in the authority's repo, or its
/// removal (`None`), as a write: nothing when it's already so.
async fn published_write(
    s: &AppState,
    authority: &str,
    space: &str,
    collection: &str,
    rkey: &str,
    value: Option<Value>,
) -> XrpcResult<Option<SpaceWrite>> {
    let exists = s
        .store
        .space_record(authority, space, collection, rkey)
        .await?
        .is_some();
    Ok(match (value, exists) {
        (Some(value), true) => Some(SpaceWrite::Update {
            collection: collection.into(),
            rkey: rkey.into(),
            value,
        }),
        (Some(value), false) => Some(SpaceWrite::Create {
            collection: collection.into(),
            rkey: Some(rkey.into()),
            value,
        }),
        (None, true) => Some(SpaceWrite::Delete {
            collection: collection.into(),
            rkey: rkey.into(),
        }),
        (None, false) => None,
    })
}

pub(crate) async fn policy_write(
    s: &AppState,
    authority: &str,
    space: &str,
    policy: &Policy,
) -> XrpcResult<Option<SpaceWrite>> {
    let value = policy
        .is_published()
        .then(|| json!({"$type": POLICY_RECORD, "policy": policy_to_json(policy)}));
    published_write(s, authority, space, POLICY_RECORD, "self", value).await
}

pub(crate) async fn member_write(
    s: &AppState,
    authority: &str,
    space: &str,
    policy: &Policy,
    did: &str,
    access: Option<MemberAccess>,
) -> XrpcResult<Option<SpaceWrite>> {
    let value = access
        .filter(|_| policy.members_published())
        .map(|a| json!({"$type": MEMBER_RECORD, "read": a.read, "write": a.write}));
    published_write(
        s,
        authority,
        space,
        MEMBER_RECORD,
        &did_to_record_key(did),
        value,
    )
    .await
}

/// Commits the published configuration's changes, if any.
async fn publish(
    s: &AppState,
    authority: &str,
    space: &SpaceRef,
    writes: Vec<SpaceWrite>,
) -> XrpcResult<()> {
    apply_published_writes(s, authority, space, &writes).await?;
    Ok(())
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateSpaceInput {
    space_type: String,
    skey: Option<String>,
    policy: Value,
}

pub async fn create_space(
    State(s): St,
    headers: HeaderMap,
    Json(input): Json<CreateSpaceInput>,
) -> XrpcResult<Json<Value>> {
    let authed = auth::authorization(&s, &headers, auth::FULL, &[], auth::any_scope).await?;
    let account = auth::account_checked(&s, &authed.did, true).await?;
    let skey = input.skey.clone().unwrap_or_else(|| s.repo.tids().next());
    let space = SpaceRef::new(&account.did, &input.space_type, &skey)
        .map_err(|e| XrpcError::invalid_request(e.to_string()))?;
    auth::require(&authed, |p| {
        p.assert_space(&target(&space), &Operation::Manage(ManageOp::Create))
    })?;
    let policy = policy_from_json(&input.policy).map_err(|e| policy_error(&e))?;
    let uri = space.to_string();
    if s.store.space_policy(&uri).await?.is_some() {
        return Err(XrpcError::named(
            "SpaceAlreadyExists",
            "Space already exists",
        ));
    }
    let mut tx = s.store.begin().await?;
    tx.create_space(
        &locus_store::spaces::Space {
            uri: uri.clone(),
            authority: account.did.clone(),
            space_type: input.space_type.clone(),
            skey,
            created_at: locus_core::time::now_ms(),
            deleted_at: None,
        },
        &policy_to_json(&policy).to_string(),
    )
    .await?;
    tx.commit().await?;
    let writes: Vec<SpaceWrite> = policy_write(&s, &account.did, &uri, &policy)
        .await?
        .into_iter()
        .collect();
    publish(&s, &account.did, &space, writes).await?;
    Ok(Json(json!({"space": uri})))
}

#[derive(Deserialize)]
pub struct UpdateSpaceInput {
    space: String,
    policy: Value,
}

pub async fn update_space(
    State(s): St,
    headers: HeaderMap,
    Json(input): Json<UpdateSpaceInput>,
) -> XrpcResult<Json<Value>> {
    let space = parse_space(&input.space)?;
    let did = authority(
        &s,
        &headers,
        &space,
        Operation::Manage(ManageOp::Update),
        true,
    )
    .await?;
    let uri = space.to_string();
    let current = active_policy(&s, &uri).await?;
    let next = policy_from_json(&input.policy).map_err(|e| policy_error(&e))?;
    let mut writes: Vec<SpaceWrite> = policy_write(&s, &did, &uri, &next)
        .await?
        .into_iter()
        .collect();
    let mut tx = s.store.begin().await?;
    // The member records follow whether the next policy publishes them;
    // decided on the current members, before a change of type drops them.
    if current.members_published() != next.members_published() {
        for (member, read, write) in tx.all_space_members(&uri).await? {
            let access = MemberAccess { read, write };
            if let Some(w) = member_write(&s, &did, &uri, &next, &member, Some(access)).await? {
                writes.push(w);
            }
        }
    }
    tx.set_space_policy(&uri, &policy_to_json(&next).to_string())
        .await?;
    if current.is_migration_to(&next) {
        tx.remove_all_space_members(&uri).await?;
    }
    tx.commit().await?;
    publish(&s, &did, &space, writes).await?;
    Ok(Json(json!({})))
}

#[derive(Deserialize)]
pub struct SpaceInput {
    space: String,
}

pub async fn delete_space(
    State(s): St,
    headers: HeaderMap,
    Json(input): Json<SpaceInput>,
) -> XrpcResult<Json<Value>> {
    let space = parse_space(&input.space)?;
    let did = authority(
        &s,
        &headers,
        &space,
        Operation::Manage(ManageOp::Delete),
        true,
    )
    .await?;
    let uri = space.to_string();
    match s.store.space(&uri).await? {
        None => return Err(space_not_found()),
        Some(sp) if sp.deleted_at.is_some() => return Ok(Json(json!({}))),
        Some(_) => {}
    }
    let registrations = s.store.space_registrations(&uri, true).await?;
    // The authority's blobs in the space, to mark those left unlinked.
    let mut blobs = Vec::new();
    let mut after: Option<String> = None;
    loop {
        let page = s
            .store
            .list_space_blobs(&did, &uri, after.as_deref(), 1000)
            .await?;
        let Some(last) = page.last().cloned() else {
            break;
        };
        blobs.extend(page);
        after = Some(last);
    }
    let mut tx = s.store.begin().await?;
    tx.lock_space_repo(&did, &uri).await?;
    tx.tombstone_space(&uri, locus_core::time::now_ms()).await?;
    for cid in &blobs {
        tx.orphan_blob_if_unreferenced(&did, cid).await?;
    }
    tx.commit().await?;
    super::notify::space_deleted(&s, &space, registrations).await;
    Ok(Json(json!({})))
}

pub async fn get_space(
    State(s): St,
    headers: HeaderMap,
    Query(p): Query<SpaceInput>,
) -> XrpcResult<Json<Value>> {
    let space = parse_space(&p.space)?;
    authority(&s, &headers, &space, Operation::ReadSelf, false).await?;
    let policy = active_policy(&s, &space.to_string()).await?;
    Ok(Json(
        json!({"space": space.to_string(), "policy": policy_to_json(&policy)}),
    ))
}

fn policy_mismatch() -> XrpcError {
    XrpcError::named("PolicyMismatch", "The space isn't a memberspace")
}

#[derive(Deserialize)]
pub struct MemberInput {
    did: String,
    read: bool,
    write: bool,
}

#[derive(Deserialize)]
pub struct PutMembersInput {
    space: String,
    members: Vec<MemberInput>,
}

pub async fn put_members(
    State(s): St,
    headers: HeaderMap,
    Json(input): Json<PutMembersInput>,
) -> XrpcResult<Json<Value>> {
    let space = parse_space(&input.space)?;
    let did = authority(
        &s,
        &headers,
        &space,
        Operation::Manage(ManageOp::Update),
        true,
    )
    .await?;
    if input.members.len() > 100 {
        return Err(XrpcError::invalid_request("At most 100 members at a time"));
    }
    if input
        .members
        .iter()
        .any(|m| !locus_umbrae::umbrae_core::uri::is_valid_did(&m.did))
    {
        return Err(XrpcError::invalid_request("Each member must be a DID"));
    }
    crate::ratelimit::limit_space_write(&s, &did, 2 * input.members.len() as i64).await?;
    let uri = space.to_string();
    let policy = active_policy(&s, &uri).await?;
    if !matches!(policy, Policy::Member(_)) {
        return Err(policy_mismatch());
    }
    // Duplicates: the last entry wins.
    let members: std::collections::BTreeMap<&str, MemberAccess> = input
        .members
        .iter()
        .map(|m| {
            (
                m.did.as_str(),
                MemberAccess {
                    read: m.read,
                    write: m.write,
                },
            )
        })
        .collect();
    let mut writes = Vec::new();
    let mut removed = Vec::new();
    let mut tx = s.store.begin().await?;
    tx.lock_space_repo("#writers", &uri).await?;
    let mut space_rev = tx.space_rev_for_update(&uri).await?;
    for (member, access) in &members {
        tx.put_space_member(&uri, member, access.read, access.write)
            .await?;
        // Losing write takes the account out of the writer set.
        if !access.write {
            let next = s.repo.tids().next_after(space_rev.as_deref());
            if tx
                .remove_space_writer(&uri, member, &next, locus_core::time::now_ms())
                .await?
            {
                removed.push(((*member).to_owned(), next.clone(), space_rev.clone()));
                space_rev = Some(next);
            }
        }
        if let Some(w) = member_write(&s, &did, &uri, &policy, member, Some(*access)).await? {
            writes.push(w);
        }
    }
    tx.commit().await?;
    super::notify::writers_removed(&s, &space, removed).await;
    publish(&s, &did, &space, writes).await?;
    Ok(Json(json!({})))
}

#[derive(Deserialize)]
pub struct RemoveMembersInput {
    space: String,
    dids: Vec<String>,
}

pub async fn remove_members(
    State(s): St,
    headers: HeaderMap,
    Json(input): Json<RemoveMembersInput>,
) -> XrpcResult<Json<Value>> {
    let space = parse_space(&input.space)?;
    let did = authority(
        &s,
        &headers,
        &space,
        Operation::Manage(ManageOp::Update),
        true,
    )
    .await?;
    if input.dids.len() > 100 {
        return Err(XrpcError::invalid_request("At most 100 members at a time"));
    }
    crate::ratelimit::limit_space_write(&s, &did, input.dids.len() as i64).await?;
    let uri = space.to_string();
    let policy = active_policy(&s, &uri).await?;
    if !matches!(policy, Policy::Member(_)) {
        return Err(policy_mismatch());
    }
    let mut writes = Vec::new();
    let mut removed = Vec::new();
    let mut tx = s.store.begin().await?;
    tx.lock_space_repo("#writers", &uri).await?;
    let mut space_rev = tx.space_rev_for_update(&uri).await?;
    for member in &input.dids {
        // Not a member: nothing to do, the writer set included.
        if !tx.remove_space_member(&uri, member).await? {
            continue;
        }
        let next = s.repo.tids().next_after(space_rev.as_deref());
        if tx
            .remove_space_writer(&uri, member, &next, locus_core::time::now_ms())
            .await?
        {
            removed.push((member.clone(), next.clone(), space_rev.clone()));
            space_rev = Some(next);
        }
        if let Some(w) = member_write(&s, &did, &uri, &policy, member, None).await? {
            writes.push(w);
        }
    }
    tx.commit().await?;
    super::notify::writers_removed(&s, &space, removed).await;
    publish(&s, &did, &space, writes).await?;
    Ok(Json(json!({})))
}

#[derive(Deserialize)]
pub struct ListMembersParams {
    space: String,
    limit: Option<i64>,
    cursor: Option<String>,
}

pub async fn list_members(
    State(s): St,
    headers: HeaderMap,
    Query(p): Query<ListMembersParams>,
) -> XrpcResult<Json<Value>> {
    let space = parse_space(&p.space)?;
    authority(&s, &headers, &space, Operation::ReadSelf, false).await?;
    let uri = space.to_string();
    let policy = active_policy(&s, &uri).await?;
    if !matches!(policy, Policy::Member(_)) {
        return Err(policy_mismatch());
    }
    let limit = p.limit.unwrap_or(100);
    if !(1..=1000).contains(&limit) {
        return Err(XrpcError::invalid_request(
            "limit must be between 1 and 1000",
        ));
    }
    if let Some(c) = &p.cursor
        && !locus_umbrae::umbrae_core::uri::is_valid_did(c)
    {
        return Err(XrpcError::named("InvalidCursor", "Invalid cursor"));
    }
    let rows = s
        .store
        .list_space_members(&uri, p.cursor.as_deref().unwrap_or(""), limit)
        .await?;
    let mut out = json!({"members": rows.iter().map(|(d, r, w)| json!({"did": d, "read": r, "write": w})).collect::<Vec<_>>()});
    if let Some((last, _, _)) = rows.last() {
        out["cursor"] = json!(last);
    }
    Ok(Json(out))
}

pub fn routes() -> axum::Router<Arc<AppState>> {
    use axum::routing::{get, post};
    axum::Router::new()
        .route("/xrpc/com.atproto.space.createSpace", post(create_space))
        .route("/xrpc/com.atproto.space.updateSpace", post(update_space))
        .route("/xrpc/com.atproto.space.deleteSpace", post(delete_space))
        .route("/xrpc/com.atproto.space.getSpace", get(get_space))
        .route(
            "/xrpc/com.atproto.memberspace.putMembers",
            post(put_members),
        )
        .route(
            "/xrpc/com.atproto.memberspace.removeMembers",
            post(remove_members),
        )
        .route(
            "/xrpc/com.atproto.memberspace.listMembers",
            get(list_members),
        )
}
