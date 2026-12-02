//! The Umbrae app's community membership methods
//! (`tools.umbrae.community.*`).
//!
//! A caller reaches them two ways: an account here calls with its own
//! session and `atproto-proxy` naming this app (answered in-process), or
//! another PDS forwards the call with a service token addressed to the
//! app. A call proxied to any other app is forwarded as the catch-all
//! would, and with the app off these routes behave as if absent.

use std::sync::Arc;

use axum::Json;
use axum::body::{Body, Bytes};
use axum::extract::{Query, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use locus_store::spaces::{Community, Standing};
use locus_umbrae::umbrae_lexicons::CommunityRef;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use super::app;
use crate::error::{XrpcError, XrpcResult};
use crate::state::AppState;

const NS: &str = "tools.umbrae.community.";

/// The queries and procedures served here.
const QUERIES: &[&str] = &["getCommunity", "listMyCommunities", "listMembers"];
const PROCEDURES: &[&str] = &[
    "join",
    "leave",
    "decide",
    "invite",
    "remove",
    "cancelInvitation",
];

/// A page of `listMyCommunities`.
const MY_PAGE: i64 = 50;

/// Who's calling, or that the call is for another app.
enum Caller {
    Here(String),
    Elsewhere,
}

async fn caller(s: &AppState, headers: &HeaderMap, lxm: &str) -> XrpcResult<Caller> {
    if !app::enabled(s) {
        return Ok(Caller::Elsewhere);
    }
    let me = app::service_ref(s);
    match headers.get("atproto-proxy").map(HeaderValue::to_str) {
        Some(Ok(p)) if p == me => {
            let authed = crate::auth::authorization(
                s,
                headers,
                crate::auth::STANDARD,
                &[],
                crate::pipethrough::rpc_check(s, headers, lxm),
            )
            .await?;
            Ok(Caller::Here(authed.did))
        }
        Some(_) => Ok(Caller::Elsewhere),
        None => {
            let did = s.service_did.clone();
            let (iss, _) =
                crate::auth::service_auth_with(s, headers, lxm, &|aud| aud == me || aud == did)
                    .await?;
            Ok(Caller::Here(iss))
        }
    }
}

/// Every method's entry: who's calling, then the method's answer.
async fn handle(
    State(s): State<Arc<AppState>>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let lxm = uri.path().trim_start_matches("/xrpc/").to_owned();
    match caller(&s, &headers, &lxm).await {
        Err(e) => e.into_response(),
        Ok(Caller::Elsewhere) => {
            match crate::pipethrough::proxy_inner(
                &s,
                &lxm,
                method,
                &uri,
                &headers,
                Body::from(body),
            )
            .await
            {
                Ok(r) | Err(r) => r,
            }
        }
        Ok(Caller::Here(did)) => {
            let mut res = match answer(&s, &lxm, &did, &uri, &body).await {
                Ok(v) => Json(v).into_response(),
                Err(e) => e.into_response(),
            };
            let h = res.headers_mut();
            h.insert(
                header::CACHE_CONTROL,
                HeaderValue::from_static("private, no-store"),
            );
            h.insert(header::VARY, HeaderValue::from_static("Authorization"));
            res
        }
    }
}

async fn answer(
    s: &AppState,
    lxm: &str,
    caller: &str,
    uri: &Uri,
    body: &[u8],
) -> XrpcResult<Value> {
    match lxm.strip_prefix(NS).unwrap_or_default() {
        "getCommunity" => get_community(s, caller, params(uri)?).await,
        "listMyCommunities" => list_my_communities(s, caller, params(uri)?).await,
        "listMembers" => list_members(s, caller, params(uri)?).await,
        "join" => join(s, caller, input(body)?).await,
        "leave" => leave(s, caller, input(body)?).await,
        "decide" => decide(s, caller, input(body)?).await,
        "invite" => invite(s, caller, input(body)?).await,
        "remove" => remove(s, caller, input(body)?).await,
        "cancelInvitation" => cancel_invitation(s, caller, input(body)?).await,
        _ => Err(XrpcError::new(
            StatusCode::NOT_IMPLEMENTED,
            "MethodNotImplemented",
            "Method Not Implemented",
        )),
    }
}

fn params<T: DeserializeOwned>(uri: &Uri) -> XrpcResult<T> {
    Query::<T>::try_from_uri(uri)
        .map(|q| q.0)
        .map_err(|e| XrpcError::invalid_request(e.body_text()))
}

fn input<T: DeserializeOwned>(body: &[u8]) -> XrpcResult<T> {
    serde_json::from_slice(body).map_err(|e| XrpcError::invalid_request(e.to_string()))
}

// ---------------------------------------------------------------- answers

fn community_not_found() -> XrpcError {
    XrpcError::named("CommunityNotFound", "Community not found")
}

fn not_allowed() -> XrpcError {
    XrpcError::new(
        StatusCode::FORBIDDEN,
        "NotAllowed",
        "Only the community's moderators may do this",
    )
}

fn valid_did(did: &str) -> XrpcResult<()> {
    if locus_umbrae::umbrae_core::uri::is_valid_did(did) {
        Ok(())
    } else {
        Err(XrpcError::invalid_request("invalid did"))
    }
}

fn valid_role(role: Option<&str>) -> XrpcResult<()> {
    match role {
        None | Some("reader" | "writer") => Ok(()),
        Some(_) => Err(XrpcError::invalid_request("role must be reader or writer")),
    }
}

/// The community `key` names, as anyone may see it exists: a malformed
/// key is `InvalidRequest`.
async fn community(s: &AppState, key: &str) -> XrpcResult<Community> {
    if CommunityRef::new(&app::service_ref(s), key).is_err() {
        return Err(XrpcError::invalid_request("invalid community key"));
    }
    s.store
        .community(key)
        .await?
        .ok_or_else(community_not_found)
}

/// Whether a standing lets an account see an unlisted community: a
/// member, and an account with a pending invitation or request (it came
/// by a link and is waiting on the answer).
fn sees_unlisted(st: Option<&Standing>) -> bool {
    st.is_some_and(|st| matches!(st.state.as_str(), "member" | "invited" | "requested"))
}

/// The community and the caller's standing, where the caller may see it:
/// an unlisted one is `CommunityNotFound` to anyone else, the same bytes
/// as one that doesn't exist.
async fn visible(
    s: &AppState,
    key: &str,
    caller: &str,
) -> XrpcResult<(Community, Option<Standing>)> {
    let c = community(s, key).await?;
    let st = s.store.community_standing(key, caller).await?;
    if !c.listed && !sees_unlisted(st.as_ref()) {
        return Err(community_not_found());
    }
    Ok((c, st))
}

/// The community, where the caller is one of its moderators.
async fn moderated(s: &AppState, key: &str, caller: &str) -> XrpcResult<Community> {
    let (c, st) = visible(s, key, caller).await?;
    match st {
        Some(st) if st.state == "member" && st.moderator => Ok(c),
        _ => Err(not_allowed()),
    }
}

fn community_ref(s: &AppState, key: &str) -> Value {
    json!({"app": app::service_ref(s), "key": key})
}

#[derive(Deserialize)]
struct KeyParam {
    key: String,
}

async fn get_community(s: &AppState, caller: &str, p: KeyParam) -> XrpcResult<Value> {
    let (c, st) = visible(s, &p.key, caller).await?;
    let mut viewer = json!({
        "state": st.as_ref().map_or("none", |st| st.state.as_str()),
        "moderator": st.as_ref().is_some_and(|st| st.state == "member" && st.moderator),
    });
    if let Some(st) = st
        .as_ref()
        .filter(|st| matches!(st.state.as_str(), "member" | "invited"))
    {
        viewer["role"] = json!(st.role);
    }
    let mut out = json!({
        "community": community_ref(s, &c.key),
        "name": c.name,
        "joinMode": c.join_mode,
        "listed": c.listed,
        "appClientId": app::client_id(s),
        "viewer": viewer,
    });
    if !c.description.is_empty() {
        out["description"] = json!(c.description);
    }
    if let Some(l) = &c.labeler {
        out["labeler"] = json!(l);
    }
    Ok(out)
}

#[derive(Deserialize)]
struct CursorParam {
    cursor: Option<String>,
}

async fn list_my_communities(s: &AppState, caller: &str, p: CursorParam) -> XrpcResult<Value> {
    if let Some(c) = &p.cursor
        && CommunityRef::new(&app::service_ref(s), c).is_err()
    {
        return Err(XrpcError::invalid_request("malformed cursor"));
    }
    let rows = s
        .store
        .member_communities(caller, p.cursor.as_deref(), MY_PAGE)
        .await?;
    let cursor = (rows.len() == MY_PAGE as usize)
        .then(|| rows.last().map(|(c, _)| c.key.clone()))
        .flatten();
    let communities: Vec<Value> = rows
        .into_iter()
        .map(|(c, (role, moderator))| {
            json!({
                "community": community_ref(s, &c.key),
                "name": c.name,
                "role": role,
                "moderator": moderator,
            })
        })
        .collect();
    let mut out = json!({ "communities": communities });
    if let Some(c) = cursor {
        out["cursor"] = json!(c);
    }
    Ok(out)
}

#[derive(Deserialize)]
struct ListMembersParams {
    key: String,
    state: Option<String>,
    limit: Option<i64>,
    cursor: Option<String>,
}

async fn list_members(s: &AppState, caller: &str, p: ListMembersParams) -> XrpcResult<Value> {
    let state = p.state.as_deref().unwrap_or("member");
    if !matches!(state, "member" | "requested" | "invited" | "removed") {
        return Err(XrpcError::invalid_request("unknown state"));
    }
    let limit = locus_umbrae::umbrae::app::page_limit(p.limit)
        .ok_or_else(|| XrpcError::invalid_request("limit must be 1 to 100"))?;
    if let Some(c) = &p.cursor {
        valid_did(c).map_err(|_| XrpcError::invalid_request("malformed cursor"))?;
    }
    let c = moderated(s, &p.key, caller).await?;
    let limit = i64::try_from(limit).unwrap_or(100);
    let rows = s
        .store
        .community_standings(&c.key, state, p.cursor.as_deref(), limit)
        .await?;
    let cursor = (rows.len() as i64 == limit)
        .then(|| rows.last().map(|(did, _)| did.clone()))
        .flatten();
    let mut members = Vec::with_capacity(rows.len());
    for (did, st) in rows {
        let mut m = json!({
            "did": did,
            "state": st.state,
            "moderator": st.state == "member" && st.moderator,
            "since": locus_core::time::iso8601(st.since),
        });
        if matches!(st.state.as_str(), "member" | "invited") {
            m["role"] = json!(st.role);
        }
        if let Some(a) = s.store.account_by_did(&did).await?
            && a.status != locus_store::accounts::Status::Deleted
        {
            m["handle"] = json!(a.handle);
        }
        members.push(m);
    }
    let mut out = json!({ "members": members });
    if let Some(c) = cursor {
        out["cursor"] = json!(c);
    }
    Ok(out)
}

async fn join(s: &AppState, caller: &str, p: KeyParam) -> XrpcResult<Value> {
    let c = community(s, &p.key).await?;
    let st = s.store.community_standing(&c.key, caller).await?;
    let state = match st.as_ref().map(|st| st.state.as_str()) {
        Some("member") => "member",
        Some("requested") => "requested",
        Some("removed") => {
            return Err(XrpcError::named(
                "Removed",
                "You were removed from this community",
            ));
        }
        Some(_invited) => {
            let role = st
                .as_ref()
                .map_or(c.default_role.as_str(), |st| st.role.as_str());
            s.store
                .set_community_standing(&c.key, caller, "member", role, false, None)
                .await?;
            "member"
        }
        None => match c.join_mode.as_str() {
            "open" => {
                s.store
                    .set_community_standing(&c.key, caller, "member", &c.default_role, false, None)
                    .await?;
                "member"
            }
            "request" => {
                s.store
                    .set_community_standing(
                        &c.key,
                        caller,
                        "requested",
                        &c.default_role,
                        false,
                        None,
                    )
                    .await?;
                "requested"
            }
            _ => {
                return Err(XrpcError::named(
                    "JoinClosed",
                    "This community joins by invitation only",
                ));
            }
        },
    };
    Ok(json!({ "state": state }))
}

async fn leave(s: &AppState, caller: &str, p: KeyParam) -> XrpcResult<Value> {
    let c = community(s, &p.key).await?;
    // A removal stays: leaving doesn't clear it.
    if let Some(st) = s.store.community_standing(&c.key, caller).await?
        && st.state != "removed"
    {
        s.store.remove_community_member(&c.key, caller).await?;
    }
    Ok(json!({}))
}

#[derive(Deserialize)]
struct DecideInput {
    key: String,
    did: String,
    accept: bool,
}

async fn decide(s: &AppState, caller: &str, p: DecideInput) -> XrpcResult<Value> {
    valid_did(&p.did)?;
    let c = moderated(s, &p.key, caller).await?;
    let requested = s
        .store
        .community_standing(&c.key, &p.did)
        .await?
        .is_some_and(|st| st.state == "requested");
    if !requested {
        return Err(XrpcError::named(
            "NoRequest",
            "That account hasn't asked to join",
        ));
    }
    if p.accept {
        s.store
            .set_community_standing(&c.key, &p.did, "member", &c.default_role, false, None)
            .await?;
        Ok(json!({"state": "member"}))
    } else {
        s.store.remove_community_member(&c.key, &p.did).await?;
        Ok(json!({"state": "none"}))
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct InviteInput {
    key: String,
    did: String,
    role: Option<String>,
    #[serde(default)]
    name_inviter: bool,
}

async fn invite(s: &AppState, caller: &str, p: InviteInput) -> XrpcResult<Value> {
    valid_did(&p.did)?;
    valid_role(p.role.as_deref())?;
    let c = moderated(s, &p.key, caller).await?;
    let role = p.role.as_deref().unwrap_or(&c.default_role);
    let st = s.store.community_standing(&c.key, &p.did).await?;
    let state = match st.as_ref().map(|st| st.state.as_str()) {
        Some("member") => "member",
        Some("requested") => {
            s.store
                .set_community_standing(&c.key, &p.did, "member", role, false, None)
                .await?;
            "member"
        }
        _ => {
            let by = p.name_inviter.then_some(caller);
            s.store
                .set_community_standing(&c.key, &p.did, "invited", role, false, by)
                .await?;
            "invited"
        }
    };
    Ok(json!({ "state": state }))
}

#[derive(Deserialize)]
struct TargetInput {
    key: String,
    did: String,
}

async fn remove(s: &AppState, caller: &str, p: TargetInput) -> XrpcResult<Value> {
    valid_did(&p.did)?;
    let c = moderated(s, &p.key, caller).await?;
    let role = s
        .store
        .community_standing(&c.key, &p.did)
        .await?
        .map_or_else(|| c.default_role.clone(), |st| st.role);
    s.store
        .set_community_standing(&c.key, &p.did, "removed", &role, false, None)
        .await?;
    Ok(json!({}))
}

async fn cancel_invitation(s: &AppState, caller: &str, p: TargetInput) -> XrpcResult<Value> {
    valid_did(&p.did)?;
    let c = moderated(s, &p.key, caller).await?;
    let invited = s
        .store
        .community_standing(&c.key, &p.did)
        .await?
        .is_some_and(|st| st.state == "invited");
    if !invited {
        return Err(XrpcError::named(
            "InvitationNotPending",
            "That account has no pending invitation",
        ));
    }
    s.store.remove_community_member(&c.key, &p.did).await?;
    Ok(json!({}))
}

pub fn routes() -> axum::Router<Arc<AppState>> {
    use axum::routing::{get, post};
    let mut r = axum::Router::new();
    for m in QUERIES {
        r = r.route(&format!("/xrpc/{NS}{m}"), get(handle));
    }
    for m in PROCEDURES {
        r = r.route(&format!("/xrpc/{NS}{m}"), post(handle));
    }
    r
}
