//! The Umbrae app's sync of the spaces it reads (its communities' writer
//! spaces), with umbrae-sync: credentials from the app's own client
//! attestation, the writer set, each repo's op log or whole repo, checked
//! end to end, and kept as synced copies.
//!
//! - A space starts syncing with [`start`] (`registerSpace`): authorize,
//!   registering for notifications at this PDS, then sync at once.
//! - A host's `notifySpaceUpdate` marks the space due; [`pass`] (the
//!   `umbrae-sync` job) syncs due spaces, renews credentials before they
//!   lapse, and fetches every repo whole once a day.
//! - A space on this PDS is read in process, through the router, by the
//!   same checks as any other host's.

use std::collections::HashMap;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use axum::Json;
use axum::body::{Body, Bytes};
use axum::extract::State;
use axum::http::StatusCode;
use futures::StreamExt;
use locus_umbrae::umbrae_core::cid::Cid;
use locus_umbrae::umbrae_core::drisl;
use locus_umbrae::umbrae_core::tokens::{self, Expect, TokenError, TokenKind};
use locus_umbrae::umbrae_core::{SpaceRef, Value as D};
use locus_umbrae::umbrae_sync::{
    self as us, Checked, Credential, Directory, Identity, RepoChange, ResolveError, SpaceCursor,
    SyncError, Transport, TransportError, XrpcName,
};
use serde_json::{Value, json};

use super::app;
use crate::error::{XrpcError, XrpcResult};
use crate::state::AppState;

/// Renew a credential this long before it lapses (seconds).
const RENEW_MARGIN_S: i64 = 120;
/// Fetch every repo whole this often (ms).
const FULL_EVERY_MS: i64 = 24 * 3600 * 1000;
/// The most bytes one answer may carry.
const MAX_BODY: usize = 64 * 1024 * 1024;
const TIMEOUT: Duration = Duration::from_secs(30);
/// Spaces handled per pass.
const PASS_LIMIT: i64 = 50;

fn credential_secret(space: &str) -> String {
    format!("umbrae/credential/{space}")
}

fn now_ms() -> i64 {
    locus_core::time::now_ms()
}

// ---------------------------------------------------------------- transport

/// umbrae-sync's transport: the guarded outbound client, or the router in
/// process for this PDS's own URL.
pub struct Net {
    s: Arc<AppState>,
    router: OnceLock<axum::Router>,
}

impl Net {
    #[must_use]
    pub fn new(s: &Arc<AppState>) -> Self {
        Self {
            s: Arc::clone(s),
            router: OnceLock::new(),
        }
    }

    async fn in_process(
        &self,
        url: &url::Url,
        req: &us::Request,
    ) -> Result<us::Response, TransportError> {
        use tower::ServiceExt as _;
        let router = self
            .router
            .get_or_init(|| crate::router(Arc::clone(&self.s)))
            .clone();
        let path = match url.query() {
            Some(q) => format!("{}?{q}", url.path()),
            None => url.path().to_owned(),
        };
        let mut b = axum::http::Request::builder()
            .method(match req.method {
                us::Method::Get => "GET",
                us::Method::Post => "POST",
            })
            .uri(path)
            .header("host", &self.s.hostname);
        for (k, v) in &req.headers {
            b = b.header(*k, v);
        }
        let body = match &req.body {
            Some(v) => {
                b = b.header("content-type", "application/json");
                Body::from(v.to_string())
            }
            None => Body::empty(),
        };
        let r = router
            .oneshot(b.body(body).map_err(|_| TransportError::Other)?)
            .await
            .map_err(|_| TransportError::Other)?;
        let status = r.status().as_u16();
        let headers = r
            .headers()
            .iter()
            .filter_map(|(k, v)| Some((k.to_string(), v.to_str().ok()?.to_owned())))
            .collect();
        let body = axum::body::to_bytes(r.into_body(), MAX_BODY)
            .await
            .map_err(|_| TransportError::TooLarge)?;
        Ok(us::Response {
            status,
            headers,
            body: body.to_vec(),
        })
    }
}

/// Whether `base` is this PDS.
fn is_here(s: &AppState, base: &str) -> bool {
    base.trim_end_matches('/') == s.public_url.trim_end_matches('/')
}

impl Transport for Net {
    async fn send(&self, req: us::Request) -> Result<us::Response, TransportError> {
        let mut url = url::Url::parse(&req.url()).map_err(|_| TransportError::Other)?;
        if !req.query.is_empty() {
            url.query_pairs_mut()
                .extend_pairs(req.query.iter().map(|(k, v)| (*k, v.as_str())));
        }
        if is_here(&self.s, &req.base) {
            return self.in_process(&url, &req).await;
        }
        let client =
            crate::pipethrough::client(&self.s, true).map_err(|_| TransportError::Other)?;
        let mut rb = match req.method {
            us::Method::Get => client.get(url),
            us::Method::Post => client.post(url),
        }
        .timeout(TIMEOUT);
        for (k, v) in &req.headers {
            rb = rb.header(*k, v);
        }
        if let Some(b) = &req.body {
            rb = rb.json(b);
        }
        let r = rb.send().await.map_err(|e| {
            if e.is_timeout() {
                TransportError::Timeout
            } else if e.is_connect() {
                TransportError::Unreachable
            } else {
                TransportError::Other
            }
        })?;
        let status = r.status().as_u16();
        let headers = r
            .headers()
            .iter()
            .filter_map(|(k, v)| Some((k.to_string(), v.to_str().ok()?.to_owned())))
            .collect();
        let mut body = Vec::new();
        let mut stream = r.bytes_stream();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|_| TransportError::Other)?;
            if body.len() + chunk.len() > MAX_BODY {
                return Err(TransportError::TooLarge);
            }
            body.extend_from_slice(&chunk);
        }
        Ok(us::Response {
            status,
            headers,
            body,
        })
    }
}

/// umbrae-sync's directory: Locus's DID resolution.
pub struct Dir<'a>(pub &'a AppState);

impl Directory for Dir<'_> {
    async fn resolve(&self, did: &str, refresh: bool) -> Result<Identity, ResolveError> {
        let doc = self
            .0
            .resolve_did_doc(did, refresh)
            .await
            .map_err(|_| ResolveError::Unreachable)?
            .ok_or(ResolveError::NotFound)?;
        let pds = proto_blue_common::get_pds_endpoint(&doc).ok_or(ResolveError::Invalid)?;
        let key = |id: &str| {
            proto_blue_common::did_doc::get_verification_material(&doc, id)
                .map(|k| format!("did:key:{}", k.public_key_multibase))
        };
        Ok(Identity {
            pds,
            signing_key: key("atproto"),
            kem_key: key("atproto_kem"),
            label_key: key("atproto_label"),
        })
    }
}

// ---------------------------------------------------------------- credentials

/// A credential for `space` on the app's own client attestation (no
/// delegation: a managed space whose policy names this app), registering
/// this PDS for its notifications with `token`.
async fn authorize(
    s: &Arc<AppState>,
    net: &Net,
    space: &SpaceRef,
    token: &str,
) -> Result<Credential, SyncError> {
    let dir = Dir(s);
    let authority = dir.resolve(space.authority(), false).await?;
    let key = locus_umbrae::CredentialKey::generate();
    let kid = key.did_key();
    let attestation = app::attestation(s, space.authority())
        .await
        .map_err(|_| SyncError::MissingKey("app client key"))?;
    let space_str = space.to_string();
    let r = net
        .send(us::Request {
            method: us::Method::Post,
            base: authority.pds.clone(),
            nsid: "com.atproto.space.authorizeSpaceSync",
            query: vec![],
            headers: vec![],
            body: Some(json!({
                "space": space_str,
                "credentialKey": kid,
                "clientAttestation": attestation,
                "notify": {"endpoint": s.public_url, "token": token},
            })),
        })
        .await?;
    let j: Value = if r.status == 200 {
        serde_json::from_slice(&r.body).map_err(|_| SyncError::Malformed("response is not JSON"))?
    } else {
        let name = serde_json::from_slice::<Value>(&r.body)
            .ok()
            .and_then(|v| v["error"].as_str().map(str::to_owned))
            .unwrap_or_default();
        return Err(SyncError::Xrpc {
            status: r.status,
            error: XrpcName::new(&name),
        });
    };
    let credential = j["credential"]
        .as_str()
        .ok_or(SyncError::Malformed("no credential"))?;
    let expect = Expect {
        aud: None,
        sub: Some(&space_str),
    };
    let verify = |k: Option<String>| {
        tokens::verify(
            TokenKind::Credential,
            credential,
            now_ms() / 1000,
            &expect,
            |_, _| k.clone(),
        )
    };
    let mut claims = verify(authority.signing_key.clone());
    if matches!(claims, Err(TokenError::BadJwtSignature)) {
        claims = verify(dir.resolve(space.authority(), true).await?.signing_key);
    }
    let claims = claims.map_err(SyncError::Token)?;
    if claims.iss != space.authority() || claims.cnf_kid.as_deref() != Some(kid.as_str()) {
        return Err(SyncError::CredentialMismatch);
    }
    key.into_sync_credential(space, credential, claims.exp, j["spaceRev"].as_str())
        .ok_or(SyncError::Malformed("credential"))
}

pub(crate) async fn held_credential(s: &AppState, space: &str) -> Option<Credential> {
    let bytes = s
        .store
        .get_secret(&credential_secret(space), &s.master_key)
        .await
        .ok()??;
    serde_json::from_slice(&bytes).ok()
}

async fn keep_credential(s: &AppState, space: &str, c: &Credential) -> XrpcResult<()> {
    let bytes = serde_json::to_vec(c).map_err(|e| XrpcError::hidden(&e))?;
    let mut tx = s.store.begin().await?;
    tx.put_secret(&credential_secret(space), &bytes, &s.master_key)
        .await?;
    tx.commit().await?;
    s.store
        .set_synced_space_expiry(space, c.expires_at())
        .await?;
    Ok(())
}

// ---------------------------------------------------------------- syncing

/// Starts syncing a space, and syncs it now. The first registration's
/// token is kept for the space's life, across renewals.
pub async fn start(s: &Arc<AppState>, space: &SpaceRef) -> Result<(), SyncError> {
    let uri = space.to_string();
    let empty = serde_json::to_string(&SpaceCursor::default()).unwrap_or_default();
    let _ = s
        .store
        .put_synced_space(
            &uri,
            space.authority(),
            false,
            &empty,
            &us::notify::new_token(),
        )
        .await;
    sync(s, space, true).await
}

/// A handoff: a credential for `space` on a member's delegation `token`
/// (with the app's attestation, for a space limited by `allowedApps`),
/// registering for its notifications, then a sync. The newest credential
/// wins. A space the app never held isn't kept if this fails.
pub async fn hand_over(s: &Arc<AppState>, space: &SpaceRef, token: &str) -> Result<(), SyncError> {
    let uri = space.to_string();
    let empty = serde_json::to_string(&SpaceCursor::default()).unwrap_or_default();
    let new = s
        .store
        .put_synced_space(
            &uri,
            space.authority(),
            true,
            &empty,
            &us::notify::new_token(),
        )
        .await
        .unwrap_or(false);
    let result = async {
        let row = s
            .store
            .synced_space(&uri)
            .await
            .ok()
            .flatten()
            .ok_or(SyncError::Malformed("not a synced space"))?;
        let net = Net::new(s);
        let attestation = app::attestation(s, space.authority())
            .await
            .map_err(|_| SyncError::MissingKey("app client key"))?;
        let notify = us::Notify {
            endpoint: s.public_url.clone(),
            token: row.notify_token.clone(),
        };
        let cred = us::authorize_with_clock(
            &net,
            &Dir(s),
            space,
            us::Authorize {
                delegation: token,
                attestation: Some(&attestation),
                notify: Some(&notify),
            },
            || now_ms() / 1000,
        )
        .await;
        let cred = match cred {
            Ok(c) => c,
            Err(e) => {
                if !new {
                    missing(s, &row, &e).await;
                }
                return Err(e);
            }
        };
        keep_credential(s, &uri, &cred)
            .await
            .map_err(|_| SyncError::Malformed("couldn't keep the credential"))?;
        sync(s, space, false).await
    }
    .await;
    if result.is_err() && new {
        stop(s, &uri).await;
    }
    result
}

/// Syncs one space: renews its credential if it needs it (`renew`: a new
/// one whatever the old one's expiry), then brings its copy up to date.
pub async fn sync(s: &Arc<AppState>, space: &SpaceRef, renew: bool) -> Result<(), SyncError> {
    let uri = space.to_string();
    let Ok(Some(row)) = s.store.synced_space(&uri).await else {
        return Err(SyncError::Malformed("not a synced space"));
    };
    let net = Net::new(s);
    let now_s = now_ms() / 1000;
    let held = if renew {
        None
    } else {
        held_credential(s, &uri)
            .await
            .filter(|c| !c.needs_renewal(now_s, RENEW_MARGIN_S))
    };
    let cred = match held {
        Some(c) => c,
        // Only the next handoff renews a delegated space's credential.
        None if row.delegated => return Err(SyncError::CredentialExpired),
        None => match authorize(s, &net, space, &row.notify_token).await {
            Ok(c) => {
                keep_credential(s, &uri, &c)
                    .await
                    .map_err(|_| SyncError::Malformed("couldn't keep the credential"))?;
                if row.missing_since.is_some() || row.unserved {
                    let _ = s
                        .store
                        .set_synced_space_presence(&uri, row.host_moved_at, None, false)
                        .await;
                }
                c
            }
            Err(e) => {
                missing(s, &row, &e).await;
                return Err(e);
            }
        },
    };
    let mut cursor: SpaceCursor = serde_json::from_str(&row.cursor).unwrap_or_default();
    let full = row.full_at.is_none_or(|t| now_ms() - t >= FULL_EVERY_MS);
    if full {
        cursor.repos.clear();
    }
    let held: HashMap<(String, String, String), Cid> = s
        .store
        .synced_cids(&uri)
        .await
        .map_err(|_| SyncError::Malformed("couldn't read the copy"))?
        .into_iter()
        .filter_map(|(r, c, k, cid)| Some(((r, c, k), Cid::parse(&cid).ok()?)))
        .collect();
    let lookup = |repo: &str, collection: &str, rkey: &str| {
        held.get(&(repo.to_owned(), collection.to_owned(), rkey.to_owned()))
            .cloned()
    };
    let dir = Dir(s);
    let (next, changes) = match us::sync_space(&net, &dir, &cred, &cursor, &lookup, now_s).await {
        Ok(r) => r,
        Err(e) => {
            missing(s, &row, &e).await;
            return Err(e);
        }
    };
    apply(s, &uri, &next, &changes, full)
        .await
        .map_err(|_| SyncError::Malformed("couldn't keep the copy"))
}

/// The host refused the space: keep, stop serving, or drop the copy
/// (umbrae-sync's `missing_space`).
async fn missing(s: &AppState, row: &locus_store::spaces::SyncedSpace, e: &SyncError) {
    let now = now_ms();
    let moved = row.host_moved_at.is_some();
    let since = row.missing_since.unwrap_or(now);
    match us::missing_space(e, moved, since / 1000, now / 1000) {
        us::MissingSpace::Drop => stop(s, &row.space).await,
        us::MissingSpace::Unserved => {
            let _ = s
                .store
                .set_synced_space_presence(&row.space, row.host_moved_at, Some(since), true)
                .await;
        }
        _ => {}
    }
}

/// Keeps what a sync found, and where it got to, together.
async fn apply(
    s: &AppState,
    space: &str,
    next: &SpaceCursor,
    changes: &[RepoChange],
    full: bool,
) -> XrpcResult<()> {
    let cursor = serde_json::to_string(next).map_err(|e| XrpcError::hidden(&e))?;
    let held = s.store.synced_cids(space).await?;
    let mut tx = s.store.begin().await?;
    for change in changes {
        match change {
            RepoChange::Replaced { repo, records } => {
                tx.delete_synced_records(space, Some(repo)).await?;
                for r in records {
                    put(&mut tx, space, repo, r).await?;
                }
            }
            RepoChange::Ops { repo, ops } => {
                for op in ops {
                    match (&op.cid, &op.record) {
                        (Some(_), Some(r)) => put(&mut tx, space, repo, r).await?,
                        // Deleted, or changed without its value: drop what's
                        // held rather than keep a stale copy.
                        _ => {
                            tx.delete_synced_record(space, repo, &op.collection, &op.rkey)
                                .await?;
                        }
                    }
                }
            }
            RepoChange::Removed { repo } => tx.delete_synced_records(space, Some(repo)).await?,
            RepoChange::TakenDown { repo, listed } => {
                for (r, c, k, cid) in &held {
                    let keep = Cid::parse(cid)
                        .is_ok_and(|cid| listed.contains(&(c.clone(), k.clone(), cid)));
                    if r == repo && !keep {
                        tx.delete_synced_record(space, r, c, k).await?;
                    }
                }
            }
            _ => {}
        }
    }
    tx.set_synced_cursor(space, &cursor, full).await?;
    tx.commit().await?;
    Ok(())
}

async fn put(
    tx: &mut locus_store::Tx,
    space: &str,
    repo: &str,
    r: &us::SyncedRecord,
) -> XrpcResult<()> {
    let value = drisl::encode(&D::Map(r.value.clone())).map_err(|e| XrpcError::hidden(&e))?;
    tx.put_synced_record(
        space,
        locus_store::spaces::PutSyncedRecord {
            repo,
            collection: r.uri.collection(),
            rkey: r.uri.rkey(),
            cid: &r.cid.to_string(),
            value: &value,
            valid: !matches!(r.checked, Checked::Invalid(_)),
        },
    )
    .await?;
    Ok(())
}

/// The policy the space's authority publishes, from the synced copy.
pub(crate) async fn published_policy(
    s: &AppState,
    space: &SpaceRef,
) -> Option<locus_umbrae::umbrae_core::Policy> {
    let records = s
        .store
        .synced_records(&space.to_string(), Some(space.authority()))
        .await
        .ok()?;
    let r = records
        .iter()
        .find(|r| r.collection == "com.atproto.space.policy")?;
    let D::Map(m) = drisl::decode(&r.value).ok()? else {
        return None;
    };
    let D::Map(p) = m.get("policy")? else {
        return None;
    };
    locus_umbrae::umbrae_core::Policy::from_map(p).ok()
}

/// Stops syncing a space and drops its copy and credential.
pub(crate) async fn stop(s: &AppState, space: &str) {
    let _ = s.store.delete_synced_space(space).await;
    let _ = s.store.clear_handoff_retry(space, None).await;
    let _ = s.store.delete_secret(&credential_secret(space)).await;
}

/// One pass of the sync job: due spaces, credentials close to lapsing, and
/// daily full fetches. Returns how many spaces it handled.
pub async fn pass(s: &Arc<AppState>) -> usize {
    if !app::enabled(s) {
        return 0;
    }
    super::community_read::refresh_public_postgates(s).await;
    let now = now_ms();
    let Ok(rows) = s
        .store
        .synced_spaces_needing(
            now / 1000,
            now / 1000 + RENEW_MARGIN_S,
            now - FULL_EVERY_MS,
            PASS_LIMIT,
        )
        .await
    else {
        return 0;
    };
    let n = rows.len();
    for row in rows {
        if let Ok(space) = SpaceRef::parse(&row.space)
            && let Err(e) = sync(s, &space, false).await
        {
            tracing::debug!(error = %e, "an Umbrae space didn't sync");
        }
    }
    n
}

// ---------------------------------------------------------------- notifications

fn not_here() -> XrpcError {
    XrpcError::new(
        StatusCode::NOT_IMPLEMENTED,
        "MethodNotImplemented",
        "Method Not Implemented",
    )
}

fn unknown_registration() -> XrpcError {
    XrpcError::named("UnknownRegistration", "No such registration")
}

/// Whether `token` is the registration this app made for `space`.
async fn registered(s: &AppState, space: &str, token: &str) -> bool {
    s.store
        .synced_space(space)
        .await
        .ok()
        .flatten()
        .is_some_and(|row| us::notify::token_matches(&row.notify_token, token))
}

/// Whether `endpoint` is this app's notification endpoint.
pub(crate) fn is_own_endpoint(s: &AppState, endpoint: &str) -> bool {
    app::enabled(s) && is_here(s, endpoint)
}

/// The confirmation a host here asks of this app, in process.
pub(crate) async fn confirm_in_process(s: &AppState, space: &str, token: &str) -> bool {
    registered(s, space, token).await
}

/// A `notifySpaceUpdate` from a host here, in process: the space is due.
pub(crate) async fn notified_in_process(s: &AppState, body: &Value) -> bool {
    let Ok(n) = us::notify::parse_notification(body.to_string().as_bytes()) else {
        return false;
    };
    let space = n.space.to_string();
    registered(s, &space, &n.token).await && s.store.mark_synced_space_due(&space).await.is_ok()
}

/// `com.atproto.space.confirmRegistration`: a host checks the endpoint
/// it's asked to notify.
pub async fn confirm_registration(
    State(s): State<Arc<AppState>>,
    body: Bytes,
) -> XrpcResult<Json<Value>> {
    if !app::enabled(&s) {
        return Err(not_here());
    }
    let c = us::notify::parse_confirmation(&body)
        .map_err(|e| XrpcError::invalid_request(e.to_string()))?;
    if !registered(&s, &c.space.to_string(), &c.token).await {
        return Err(unknown_registration());
    }
    Ok(Json(c.reply()))
}

/// `com.atproto.space.notifySpaceUpdate`: a host says a space changed. It's
/// only a prompt: the space is marked due and synced in the background,
/// from the hosts, with every check.
pub async fn notify_space_update(
    State(s): State<Arc<AppState>>,
    body: Bytes,
) -> XrpcResult<Json<Value>> {
    if !app::enabled(&s) {
        return Err(not_here());
    }
    let n = us::notify::parse_notification(&body)
        .map_err(|e| XrpcError::invalid_request(e.to_string()))?;
    let space = n.space.to_string();
    if !registered(&s, &space, &n.token).await {
        return Err(unknown_registration());
    }
    s.store.mark_synced_space_due(&space).await?;
    let st = Arc::clone(&s);
    tokio::spawn(async move {
        let _ = sync(&st, &n.space, false).await;
    });
    Ok(Json(json!({})))
}

pub fn routes() -> axum::Router<Arc<AppState>> {
    use axum::routing::post;
    axum::Router::new()
        .route(
            "/xrpc/com.atproto.space.confirmRegistration",
            post(confirm_registration),
        )
        .route(
            "/xrpc/com.atproto.space.notifySpaceUpdate",
            post(notify_space_update),
        )
}
