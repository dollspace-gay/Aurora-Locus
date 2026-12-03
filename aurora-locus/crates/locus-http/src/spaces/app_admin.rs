//! The operator's side of the Umbrae app: creating and changing the
//! communities it keeps, and naming their members and moderators. Admin
//! endpoints, for the CLI (`aurora-locus umbrae community …`) and the
//! console.

use std::sync::Arc;

use axum::Json;
use axum::extract::State;
use axum::http::HeaderMap;
use locus_core::locus_nsid;
use locus_store::spaces::Community;
use locus_umbrae::umbrae_lexicons::{CommunityRef, community_skey};
use serde::Deserialize;
use serde_json::{Value, json};

use super::app;
use crate::error::{XrpcError, XrpcResult};
use crate::state::AppState;

pub const PUT_COMMUNITY: &str = locus_nsid!("admin.putCommunity");
pub const LIST_COMMUNITIES: &str = locus_nsid!("admin.listCommunities");
pub const SET_MEMBER: &str = locus_nsid!("admin.setCommunityMember");

async fn admin(s: &AppState, headers: &HeaderMap, lxm: &str) -> XrpcResult<()> {
    crate::admin_auth::require(
        s,
        headers,
        lxm,
        crate::admin_auth::Surface::Locus,
        crate::admin_auth::Role::Admin,
    )
    .await
    .map(|_| ())
}

fn community_json(c: &Community, app: &str) -> Value {
    json!({
        "key": c.key, "app": app, "name": c.name, "description": c.description,
        "joinMode": c.join_mode, "defaultRole": c.default_role, "listed": c.listed,
        "labeler": c.labeler,
    })
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PutCommunityInput {
    key: String,
    name: Option<String>,
    description: Option<String>,
    join_mode: Option<String>,
    default_role: Option<String>,
    listed: Option<bool>,
    /// A DID, or empty to clear it.
    labeler: Option<String>,
}

/// `admin.putCommunity`: creates a community, or changes the fields given.
pub async fn put_community(
    State(s): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(p): Json<PutCommunityInput>,
) -> XrpcResult<Json<Value>> {
    admin(&s, &headers, PUT_COMMUNITY).await?;
    let me = app::service_ref(&s);
    let cref = CommunityRef::new(&me, &p.key).map_err(|_| {
        XrpcError::invalid_request(
            "A community's key is 1 to 63 lowercase letters, digits and hyphens",
        )
    })?;
    let existing = s.store.community(&p.key).await?;
    let mut c = existing.clone().unwrap_or(Community {
        key: p.key.clone(),
        skey: community_skey(&cref),
        name: String::new(),
        description: String::new(),
        join_mode: "invite".into(),
        default_role: "writer".into(),
        listed: false,
        labeler: None,
        created_at: locus_core::time::now_ms(),
    });
    if let Some(n) = p.name {
        c.name = n;
    }
    if c.name.trim().is_empty() {
        return Err(XrpcError::invalid_request("A community needs a name"));
    }
    if let Some(d) = p.description {
        c.description = d;
    }
    if let Some(j) = p.join_mode {
        if !matches!(j.as_str(), "open" | "request" | "invite") {
            return Err(XrpcError::invalid_request(
                "joinMode is open, request or invite",
            ));
        }
        c.join_mode = j;
    }
    if let Some(r) = p.default_role {
        if !matches!(r.as_str(), "reader" | "writer") {
            return Err(XrpcError::invalid_request(
                "defaultRole is reader or writer",
            ));
        }
        c.default_role = r;
    }
    if let Some(l) = p.listed {
        c.listed = l;
    }
    if let Some(l) = p.labeler {
        c.labeler = if l.trim().is_empty() {
            None
        } else if locus_umbrae::umbrae_core::uri::is_valid_did(l.trim()) {
            Some(l.trim().to_owned())
        } else {
            return Err(XrpcError::invalid_request("labeler must be a DID"));
        };
    }
    s.store.put_community(&c).await?;
    Ok(Json(json!({
        "created": existing.is_none(),
        "community": community_json(&c, &me),
    })))
}

/// `admin.listCommunities`: every community, with its member counts.
pub async fn list_communities(
    State(s): State<Arc<AppState>>,
    headers: HeaderMap,
) -> XrpcResult<Json<Value>> {
    admin(&s, &headers, LIST_COMMUNITIES).await?;
    let me = app::service_ref(&s);
    let mut out = Vec::new();
    for c in s.store.communities().await? {
        let members = s
            .store
            .community_standings(&c.key, "member", None, i64::MAX)
            .await?;
        let mut v = community_json(&c, &me);
        v["members"] = json!(members.len());
        v["moderators"] = json!(
            members
                .iter()
                .filter(|(_, st)| st.moderator)
                .map(|(d, _)| d.clone())
                .collect::<Vec<_>>()
        );
        out.push(v);
    }
    Ok(Json(
        json!({ "enabled": app::enabled(&s), "communities": out }),
    ))
}

#[derive(Deserialize)]
pub struct SetMemberInput {
    key: String,
    did: String,
    /// reader, writer, or none to take the account out.
    role: String,
    #[serde(default)]
    moderator: bool,
}

/// `admin.setCommunityMember`: makes an account a member with a role (and
/// a moderator, or not), or takes it out with `none`.
pub async fn set_member(
    State(s): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(p): Json<SetMemberInput>,
) -> XrpcResult<Json<Value>> {
    admin(&s, &headers, SET_MEMBER).await?;
    let c = s
        .store
        .community(&p.key)
        .await?
        .ok_or_else(|| XrpcError::invalid_request("No such community"))?;
    if !locus_umbrae::umbrae_core::uri::is_valid_did(&p.did) {
        return Err(XrpcError::invalid_request("did must be a DID"));
    }
    match p.role.as_str() {
        "reader" | "writer" => {
            s.store
                .put_community_member(&c.key, &p.did, &p.role, p.moderator)
                .await?;
        }
        "none" => {
            s.store.remove_community_member(&c.key, &p.did).await?;
            super::handoff::after_departure(&s, &p.did).await?;
        }
        _ => return Err(XrpcError::invalid_request("role is reader, writer or none")),
    }
    Ok(Json(json!({})))
}

pub fn routes() -> axum::Router<Arc<AppState>> {
    use axum::routing::{get, post};
    axum::Router::new()
        .route(&format!("/xrpc/{PUT_COMMUNITY}"), post(put_community))
        .route(&format!("/xrpc/{LIST_COMMUNITIES}"), get(list_communities))
        .route(&format!("/xrpc/{SET_MEMBER}"), post(set_member))
}
