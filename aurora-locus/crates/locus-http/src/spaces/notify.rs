//! How space writes travel, as the reference:
//! - a write to a space repo tells the space's host (`notifyRepoUpdate`):
//!   in-process when the authority is an account here, else over HTTP with
//!   service auth from the writer, retried for 24 hours when it can be;
//! - the host checks the writer against the space's policy (asking a
//!   managed space's app, failing closed), records it in the writer set
//!   under a new space rev, and tells registered syncers
//!   (`notifySpaceUpdate`), best effort;
//! - expiry and deletion notices to syncers are retried for 72 hours.
//!
//! Also the host's `notifyRepoUpdate`, `listWriters` and `removeWriter`.

use std::sync::Arc;
use std::time::Duration;

use axum::Json;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode};
use locus_auth::scopes::{ManageOp, Operation};
use locus_core::CoreResult;
use locus_store::accounts::Status;
use locus_umbrae::umbrae_core::SpaceRef;
use locus_umbrae::umbrae_core::policy::{Access, Decision, MemberAccess, authorize_repo};
use serde::Deserialize;
use serde_json::{Value, json};

use super::host::active_policy;
use super::write::SpaceWriteOutcome;
use super::{parse_space, space_not_found};
use crate::auth;
use crate::error::{XrpcError, XrpcResult};
use crate::state::AppState;

type St = State<Arc<AppState>>;

const TIMEOUT: Duration = Duration::from_secs(10);
const MINUTE_MS: i64 = 60_000;
const HOUR_MS: i64 = 60 * MINUTE_MS;
const REPO_NOTIFY_WINDOW_MS: i64 = 24 * HOUR_MS;
const SYNCER_NOTICE_WINDOW_MS: i64 = 72 * HOUR_MS;
/// A rev further ahead than this is refused (`FutureRev`).
const FUTURE_REV_MS: i64 = 5 * MINUTE_MS;

fn now_ms() -> i64 {
    locus_core::time::now_ms()
}

/// 50–100% of `ms`.
fn jitter(ms: i64) -> i64 {
    let half = (ms / 2).max(1);
    half + i64::try_from(rand::random::<u64>() % u64::try_from(half).unwrap_or(1)).unwrap_or(0)
}

fn bytes_json(b: &[u8]) -> Value {
    use base64::Engine;
    json!({"$bytes": base64::engine::general_purpose::STANDARD_NO_PAD.encode(b)})
}

fn bytes_from_json(v: &Value) -> Option<Vec<u8>> {
    use base64::Engine;
    let s = v.get("$bytes")?.as_str()?;
    base64::engine::general_purpose::STANDARD_NO_PAD
        .decode(s.trim_end_matches('='))
        .ok()
}

/// What a delivery came to.
enum Delivery {
    Done,
    /// Refused for good (a 4xx): not retried.
    Refused(String),
    /// Worth trying again.
    Retry(String),
}

// ---------------------------------------------------------------- writers

/// After a committed write to `writer`'s repo in `space`: tells the
/// space's host, queueing a retry when that can help.
pub async fn after_write(
    s: &AppState,
    writer: &str,
    space: &SpaceRef,
    outcome: &SpaceWriteOutcome,
) {
    match deliver_repo_update(s, writer, space, &outcome.rev, &outcome.data).await {
        Delivery::Done => {}
        Delivery::Refused(why) => tracing::info!("space host refused a write notice: {why}"),
        Delivery::Retry(why) => {
            tracing::info!("space write notice queued for retry: {why}");
            let now = now_ms();
            if let Err(e) = s
                .store
                .queue_repo_notify(
                    writer,
                    &space.to_string(),
                    &outcome.rev,
                    &outcome.data,
                    now + jitter(MINUTE_MS),
                    now + REPO_NOTIFY_WINDOW_MS,
                )
                .await
            {
                tracing::warn!("couldn't queue a space write notice: {e}");
            }
        }
    }
}

async fn deliver_repo_update(
    s: &AppState,
    writer: &str,
    space: &SpaceRef,
    rev: &str,
    data: &[u8],
) -> Delivery {
    let authority = space.authority();
    let mut moved = false;
    match s.store.account_by_did(authority).await {
        // Hosted here (a deactivated account may have moved away: its
        // spaces are wherever its DID document now says).
        Ok(Some(a)) if a.status != Status::Deleted && a.status != Status::Deactivated => {
            return match repo_updated(s, space, writer, rev, data).await {
                Ok(()) => Delivery::Done,
                Err(e) if e.status == StatusCode::BAD_GATEWAY || e.status.is_server_error() => {
                    Delivery::Retry(e.message)
                }
                Err(e) => Delivery::Refused(e.message),
            };
        }
        Ok(Some(_)) => moved = true,
        Ok(None) => {}
        Err(e) => return Delivery::Retry(e.to_string()),
    }
    // An authority that moved away: its document is read fresh, since a
    // cached one may still name this PDS.
    let Ok(Some(doc)) = s.resolve_did_doc(authority, moved).await else {
        return Delivery::Retry("the space's authority doesn't resolve".into());
    };
    let Some(endpoint) =
        proto_blue_common::did_doc::get_service_endpoint(&doc, "#atproto_pds", None)
    else {
        return Delivery::Retry("the space's authority has no PDS".into());
    };
    if moved && endpoint.trim_end_matches('/') == s.public_url.trim_end_matches('/') {
        return Delivery::Retry("the moved authority's document still names this PDS".into());
    }
    let key = match s.signing_key(writer).await {
        Ok(k) => k,
        Err(e) => return Delivery::Refused(e.message),
    };
    let now = now_ms() / 1000;
    let lxm = "com.atproto.space.notifyRepoUpdate";
    let Ok(token) = locus_auth::service_jwt::create(
        &key,
        writer,
        &format!("{authority}#atproto_pds"),
        None,
        Some(lxm),
        now,
    ) else {
        return Delivery::Refused("couldn't sign the notice".into());
    };
    let body = json!({"space": space.to_string(), "repo": writer, "repoRev": rev, "data": bytes_json(data)});
    post(s, &endpoint, lxm, Some(&token), &body).await
}

async fn post(
    s: &AppState,
    endpoint: &str,
    nsid: &str,
    token: Option<&str>,
    body: &Value,
) -> Delivery {
    // This PDS's own Umbrae app takes its notifications in process.
    if nsid == "com.atproto.space.notifySpaceUpdate" && super::appsync::is_own_endpoint(s, endpoint)
    {
        return if super::appsync::notified_in_process(s, body).await {
            Delivery::Done
        } else {
            Delivery::Refused("not a registration here".into())
        };
    }
    let client = match crate::pipethrough::client(s, true) {
        Ok(c) => c,
        Err(e) => return Delivery::Retry(e.message),
    };
    let mut req = client
        .post(format!("{}/xrpc/{nsid}", endpoint.trim_end_matches('/')))
        .json(body)
        .timeout(TIMEOUT);
    if let Some(t) = token {
        req = req.bearer_auth(t);
    }
    match req.send().await {
        Ok(r) if r.status().is_success() => Delivery::Done,
        Ok(r) => {
            let st = r.status();
            if st.is_client_error()
                && st != StatusCode::REQUEST_TIMEOUT
                && st != StatusCode::TOO_MANY_REQUESTS
            {
                Delivery::Refused(format!("answered {st}"))
            } else {
                Delivery::Retry(format!("answered {st}"))
            }
        }
        Err(e) => Delivery::Retry(e.to_string()),
    }
}

/// A managed space's app's answer for `repo` (or an app with `client_id`
/// and no account). It fails closed: no answer is a 502, never a "no".
pub(crate) async fn check_access(
    s: &AppState,
    space: &SpaceRef,
    app: &str,
    repo: Option<&str>,
    client_id: Option<&str>,
) -> XrpcResult<MemberAccess> {
    let fail = || {
        XrpcError::new(
            StatusCode::BAD_GATEWAY,
            "UpstreamFailure",
            "Managing app did not answer",
        )
    };
    // This PDS's own app answers in process, by the same rules.
    if super::app::enabled(s) && app == super::app::service_ref(s) {
        return super::app::check_access_answer(s, space, repo, client_id).await;
    }
    let (did, service) = app.split_once('#').ok_or_else(fail)?;
    let doc = s
        .resolve_did_doc(did, false)
        .await
        .ok()
        .flatten()
        .ok_or_else(fail)?;
    let endpoint =
        proto_blue_common::did_doc::get_service_endpoint(&doc, &format!("#{service}"), None)
            .ok_or_else(fail)?;
    let key = s.signing_key(space.authority()).await.map_err(|_| fail())?;
    let lxm = "com.atproto.managedspace.checkAccess";
    let token = locus_auth::service_jwt::create(
        &key,
        space.authority(),
        app,
        None,
        Some(lxm),
        now_ms() / 1000,
    )
    .map_err(|_| fail())?;
    let mut query = vec![("space", space.to_string())];
    if let Some(r) = repo {
        query.push(("repo", r.to_owned()));
    }
    if let Some(c) = client_id {
        query.push(("clientId", c.to_owned()));
    }
    let client = crate::pipethrough::client(s, true).map_err(|_| fail())?;
    let res = client
        .get(format!("{}/xrpc/{lxm}", endpoint.trim_end_matches('/')))
        .query(&query)
        .bearer_auth(token)
        .timeout(TIMEOUT)
        .send()
        .await
        .map_err(|_| fail())?;
    if !res.status().is_success() {
        return Err(fail());
    }
    let v: Value = res.json().await.map_err(|_| fail())?;
    match (
        v.get("read").and_then(Value::as_bool),
        v.get("write").and_then(Value::as_bool),
    ) {
        (Some(read), Some(write)) => Ok(MemberAccess { read, write }),
        _ => Err(fail()),
    }
}

/// Whether `repo` may do `access` in the space, under its policy.
pub(crate) async fn authorized(
    s: &AppState,
    space: &SpaceRef,
    policy: &locus_umbrae::umbrae_core::Policy,
    repo: Option<&str>,
    access: Access,
    client_id: Option<&str>,
) -> XrpcResult<bool> {
    let member = match repo {
        Some(r) => s
            .store
            .space_member(&space.to_string(), r)
            .await?
            .map(|(read, write)| MemberAccess { read, write }),
        None => None,
    };
    Ok(
        match authorize_repo(policy, space.authority(), repo, access, member) {
            Decision::Allow => true,
            Decision::Deny => false,
            Decision::AskManagingApp(app) => check_access(s, space, &app, repo, client_id)
                .await?
                .allows(access),
        },
    )
}

/// The host's side of a write notice: `repo` wrote `rev` (with commit
/// data `data`) to its repo in `space`, whose authority is an account here.
pub(crate) async fn repo_updated(
    s: &AppState,
    space: &SpaceRef,
    repo: &str,
    rev: &str,
    data: &[u8],
) -> XrpcResult<()> {
    if s.store.account_by_did(space.authority()).await?.is_none() {
        return Err(space_not_found());
    }
    // A TID is microseconds << 10 | clock id.
    let micros = locus_repo::tid::decode(rev)
        .ok_or_else(|| XrpcError::invalid_request("repoRev must be a TID"))?
        >> 10;
    let ahead = i64::try_from(micros / 1000).unwrap_or(i64::MAX) - now_ms();
    if ahead > FUTURE_REV_MS {
        return Err(XrpcError::named("FutureRev", "repoRev is in the future"));
    }
    let uri = space.to_string();
    let policy = active_policy(s, &uri).await?;
    if !authorized(s, space, &policy, Some(repo), Access::Write, None).await? {
        return Err(XrpcError::new(
            StatusCode::FORBIDDEN,
            "Forbidden",
            "Repo is not authorized to write to the space",
        ));
    }
    let mut tx = s.store.begin().await?;
    // One writer-set change at a time per space.
    tx.lock_space_repo("#writers", &uri).await?;
    if let Some((had, _)) = tx.space_writer(&uri, repo).await?
        && had.as_str() >= rev
    {
        tx.rollback().await?;
        return Ok(());
    }
    let prev = tx.space_rev_for_update(&uri).await?;
    let next = s.repo.tids().next_after(prev.as_deref());
    tx.put_space_writer(&uri, repo, &next, rev, data).await?;
    tx.commit().await?;
    let mut update = json!({
        "$type": "com.atproto.space.defs#repoWrite",
        "repo": repo, "repoRev": rev, "data": bytes_json(data), "spaceRev": next,
    });
    if let Some(p) = prev {
        update["prevSpaceRev"] = json!(p);
    }
    fan_out(s, space, update, &next).await;
    Ok(())
}

/// Tells syncers the writers removed from a space (did, space rev, prev).
pub async fn writers_removed(
    s: &AppState,
    space: &SpaceRef,
    removed: Vec<(String, String, Option<String>)>,
) {
    for (repo, space_rev, prev) in removed {
        let mut update = json!({
            "$type": "com.atproto.space.defs#repoRemoved",
            "repo": repo, "spaceRev": space_rev,
        });
        if let Some(p) = prev {
            update["prevSpaceRev"] = json!(p);
        }
        fan_out(s, space, update, &space_rev).await;
    }
}

// ---------------------------------------------------------------- syncers

/// Whether the space's authority is up (not gone, taken down or
/// deactivated): nothing goes to syncers otherwise.
async fn authority_up(s: &AppState, space: &SpaceRef) -> bool {
    matches!(
        s.store.account_by_did(space.authority()).await,
        Ok(Some(a)) if a.status == Status::Active
    )
}

/// A writer-set update to every live registration, best effort; a lapsed
/// registration is told once that it lapsed instead.
async fn fan_out(s: &AppState, space: &SpaceRef, update: Value, space_rev: &str) {
    if !authority_up(s, space).await {
        return;
    }
    let uri = space.to_string();
    if let Ok(live) = s.store.space_registrations(&uri, false).await {
        for (endpoint, token, _) in live {
            let body = json!({"space": uri, "token": token, "update": update});
            let _ = post(
                s,
                &endpoint,
                "com.atproto.space.notifySpaceUpdate",
                None,
                &body,
            )
            .await;
        }
    }
    let lapsed = async {
        let mut tx = s.store.begin().await?;
        let l = tx.claim_lapsed_registrations(&uri, now_ms()).await?;
        tx.commit().await?;
        Ok::<_, locus_core::CoreError>(l)
    }
    .await
    .unwrap_or_default();
    if !lapsed.is_empty() {
        let notice = json!({"$type": "com.atproto.space.notifySpaceUpdate#registrationExpired", "spaceRev": space_rev});
        reliable_notices(s, space, lapsed, notice, false).await;
    }
}

/// Notices that must arrive (expiry, deletion): sent now, then retried for
/// 72 hours. A deletion notice replaces one pending; an expiry never does.
async fn reliable_notices(
    s: &AppState,
    space: &SpaceRef,
    to: Vec<(String, String)>,
    notice: Value,
    replace: bool,
) {
    let uri = space.to_string();
    for (endpoint, token) in to {
        let body = json!({"space": uri, "token": token, "update": notice});
        match post(
            s,
            &endpoint,
            "com.atproto.space.notifySpaceUpdate",
            None,
            &body,
        )
        .await
        {
            Delivery::Done => {}
            Delivery::Refused(_) => abandon(s, &uri, &endpoint, &token, &notice).await,
            Delivery::Retry(_) => {
                let now = now_ms();
                let _ = s
                    .store
                    .queue_syncer_notice(
                        &uri,
                        &endpoint,
                        &token,
                        &notice.to_string(),
                        now + jitter(MINUTE_MS),
                        now + SYNCER_NOTICE_WINDOW_MS,
                        replace,
                    )
                    .await;
            }
        }
    }
}

/// A notice that can't be delivered: an expired registration goes (if it's
/// still lapsed).
async fn abandon(s: &AppState, space: &str, endpoint: &str, token: &str, notice: &Value) {
    if notice["$type"] == "com.atproto.space.notifySpaceUpdate#registrationExpired" {
        let _ = s
            .store
            .remove_space_registration(space, endpoint, token, true)
            .await;
    }
}

/// After a space was deleted: tells every registration, lapsed ones too.
pub async fn space_deleted(
    s: &AppState,
    space: &SpaceRef,
    registrations: Vec<(String, String, i64)>,
) {
    let to = registrations.into_iter().map(|(e, t, _)| (e, t)).collect();
    reliable_notices(
        s,
        space,
        to,
        json!({"$type": "com.atproto.space.notifySpaceUpdate#spaceDeleted"}),
        true,
    )
    .await;
}

/// The delay before a syncer notice's `attempts`-th retry.
fn syncer_delay(attempts: i64) -> i64 {
    let base = match attempts {
        ..=1 => MINUTE_MS,
        2 => 10 * MINUTE_MS,
        3 => HOUR_MS,
        4 => 6 * HOUR_MS,
        _ => 12 * HOUR_MS,
    };
    jitter(base)
}

/// One pass of the retry queues: write notices to space hosts, and
/// syncer notices. Returns how many were handled.
pub async fn retry_pass(s: &AppState) -> CoreResult<usize> {
    let now = now_ms();
    let mut done = 0;
    for (repo, space, rev, data, attempts, expires_at) in s.store.due_repo_notifies(now, 5).await? {
        done += 1;
        let Ok(space_ref) = SpaceRef::parse(&space) else {
            s.store.finish_repo_notify(&repo, &space, &rev).await?;
            continue;
        };
        match s.store.account_by_did(&repo).await? {
            Some(a) if a.status == Status::Active => {}
            Some(a) if a.status != Status::Deleted && now < expires_at => {
                s.store
                    .reschedule_repo_notify(&repo, &space, attempts, now + jitter(MINUTE_MS))
                    .await?;
                continue;
            }
            _ => {
                s.store.finish_repo_notify(&repo, &space, &rev).await?;
                continue;
            }
        }
        match deliver_repo_update(s, &repo, &space_ref, &rev, &data).await {
            Delivery::Done | Delivery::Refused(_) => {
                s.store.finish_repo_notify(&repo, &space, &rev).await?
            }
            Delivery::Retry(_) if now >= expires_at => {
                s.store.finish_repo_notify(&repo, &space, &rev).await?
            }
            Delivery::Retry(_) => {
                let delay = (MINUTE_MS << (attempts - 1).clamp(0, 6)).min(HOUR_MS);
                s.store
                    .reschedule_repo_notify(&repo, &space, attempts + 1, now + jitter(delay))
                    .await?;
            }
        }
    }
    for (space, endpoint, token, notice_json, attempts, expires_at) in
        s.store.due_syncer_notices(now, 5).await?
    {
        done += 1;
        let notice: Value = serde_json::from_str(&notice_json).unwrap_or(Value::Null);
        let Ok(space_ref) = SpaceRef::parse(&space) else {
            s.store
                .settle_syncer_notice(&space, &endpoint, &token, None)
                .await?;
            continue;
        };
        match s.store.account_by_did(space_ref.authority()).await? {
            Some(a) if a.status == Status::Active => {}
            Some(a) if a.status != Status::Deleted => {
                s.store
                    .settle_syncer_notice(
                        &space,
                        &endpoint,
                        &token,
                        Some((attempts, now + syncer_delay(attempts))),
                    )
                    .await?;
                continue;
            }
            _ => {
                s.store
                    .settle_syncer_notice(&space, &endpoint, &token, None)
                    .await?;
                continue;
            }
        }
        // Still owed? An expiry only while the registration is still
        // lapsed; a deletion only while the space is still deleted.
        let owed = if notice["$type"] == "com.atproto.space.notifySpaceUpdate#spaceDeleted" {
            s.store
                .space(&space)
                .await?
                .is_some_and(|sp| sp.deleted_at.is_some())
        } else {
            s.store
                .space_registrations(&space, true)
                .await?
                .iter()
                .any(|(e, t, exp)| *e == endpoint && *t == token && *exp <= now)
        };
        if !owed {
            s.store
                .settle_syncer_notice(&space, &endpoint, &token, None)
                .await?;
            continue;
        }
        let body = json!({"space": space, "token": token, "update": notice});
        match post(
            s,
            &endpoint,
            "com.atproto.space.notifySpaceUpdate",
            None,
            &body,
        )
        .await
        {
            Delivery::Done => {
                s.store
                    .settle_syncer_notice(&space, &endpoint, &token, None)
                    .await?
            }
            Delivery::Retry(_) if now < expires_at => {
                s.store
                    .settle_syncer_notice(
                        &space,
                        &endpoint,
                        &token,
                        Some((attempts + 1, now + syncer_delay(attempts + 1))),
                    )
                    .await?;
            }
            _ => {
                s.store
                    .settle_syncer_notice(&space, &endpoint, &token, None)
                    .await?;
                abandon(s, &space, &endpoint, &token, &notice).await;
            }
        }
    }
    Ok(done)
}

// ---------------------------------------------------------------- XRPC

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NotifyRepoUpdateInput {
    space: String,
    repo: String,
    repo_rev: String,
    data: Value,
}

/// A writer's PDS tells this host (the authority's) about a write.
pub async fn notify_repo_update(
    State(s): St,
    headers: HeaderMap,
    Json(input): Json<NotifyRepoUpdateInput>,
) -> XrpcResult<Json<Value>> {
    let lxm = "com.atproto.space.notifyRepoUpdate";
    let (iss, aud) = auth::service_auth_with(&s, &headers, lxm, &|_| true).await?;
    crate::ratelimit::limit_space_notify(&s, &iss).await?;
    let forbidden = |m: &str| XrpcError::new(StatusCode::FORBIDDEN, "Forbidden", m);
    if iss != input.repo {
        return Err(forbidden("jwt iss must be the repo"));
    }
    let space = parse_space(&input.space)?;
    let authority = space.authority();
    if aud != authority && aud != format!("{authority}#atproto_pds") {
        return Err(forbidden("jwt aud must be the space's host"));
    }
    let data = bytes_from_json(&input.data)
        .filter(|d| d.len() == 32)
        .ok_or_else(|| XrpcError::invalid_request("data must be 32 bytes"))?;
    repo_updated(&s, &space, &input.repo, &input.repo_rev, &data).await?;
    Ok(Json(json!({})))
}

#[derive(Deserialize)]
pub struct ListWritersParams {
    space: String,
    limit: Option<i64>,
    cursor: Option<String>,
}

/// The space's writer set, for a syncer with a credential addressed to
/// the authority.
pub async fn list_writers(
    State(s): St,
    headers: HeaderMap,
    Query(p): Query<ListWritersParams>,
) -> XrpcResult<Json<Value>> {
    let space = parse_space(&p.space)?;
    let cred = super::read::verify_credential(&s, &headers)
        .await?
        .ok_or_else(|| XrpcError::auth_required("A space credential is required"))?;
    if cred.audience != space.authority() {
        return Err(XrpcError::new(
            StatusCode::UNAUTHORIZED,
            "BadSpaceAudience",
            "Space credential audience must be the space's authority",
        ));
    }
    if cred.space != space.to_string() {
        return Err(XrpcError::named(
            "InvalidCredential",
            "Space credential is for another space",
        ));
    }
    match s.store.account_by_did(space.authority()).await? {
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
    active_policy(&s, &uri).await?;
    let limit = p.limit.unwrap_or(100);
    if !(1..=1000).contains(&limit) {
        return Err(XrpcError::invalid_request(
            "limit must be between 1 and 1000",
        ));
    }
    let rows = s
        .store
        .list_space_writers(&uri, p.cursor.as_deref().unwrap_or(""), limit)
        .await?;
    let repos: Vec<Value> = rows
        .iter()
        .map(|(did, space_rev, repo_rev, data, removed)| {
            if *removed {
                json!({"$type": "com.atproto.space.defs#repoRemoved", "repo": did, "spaceRev": space_rev})
            } else {
                json!({"$type": "com.atproto.space.defs#repoWrite", "repo": did,
                    "repoRev": repo_rev, "data": bytes_json(data), "spaceRev": space_rev})
            }
        })
        .collect();
    let mut out = json!({"repos": repos});
    if let Some((_, last, ..)) = rows.last() {
        out["cursor"] = json!(last);
    }
    Ok(Json(out))
}

#[derive(Deserialize)]
pub struct RemoveWriterInput {
    space: String,
    repo: String,
}

/// The authority takes a repo out of the writer set (until its next write
/// the policy allows).
pub async fn remove_writer(
    State(s): St,
    headers: HeaderMap,
    Json(input): Json<RemoveWriterInput>,
) -> XrpcResult<Json<Value>> {
    let space = parse_space(&input.space)?;
    let authed = auth::authorization(&s, &headers, auth::FULL, &[], auth::any_scope).await?;
    auth::account_checked(&s, &authed.did, true).await?;
    auth::require(&authed, |p| {
        p.assert_space(&super::target(&space), &Operation::Manage(ManageOp::Update))
    })?;
    if space.authority() != authed.did {
        return Err(XrpcError::named("NotAuthorized", "Not the space authority"));
    }
    crate::ratelimit::limit_space_write(&s, &authed.did, 1).await?;
    let uri = space.to_string();
    active_policy(&s, &uri).await?;
    let mut tx = s.store.begin().await?;
    tx.lock_space_repo("#writers", &uri).await?;
    let prev = tx.space_rev_for_update(&uri).await?;
    let next = s.repo.tids().next_after(prev.as_deref());
    let removed = tx
        .remove_space_writer(&uri, &input.repo, &next, now_ms())
        .await?;
    tx.commit().await?;
    if removed {
        writers_removed(&s, &space, vec![(input.repo, next, prev)]).await;
    }
    Ok(Json(json!({})))
}

pub fn routes() -> axum::Router<Arc<AppState>> {
    use axum::routing::{get, post};
    axum::Router::new()
        .route(
            "/xrpc/com.atproto.space.notifyRepoUpdate",
            post(notify_repo_update),
        )
        .route("/xrpc/com.atproto.space.listWriters", get(list_writers))
        .route("/xrpc/com.atproto.space.removeWriter", post(remove_writer))
}
