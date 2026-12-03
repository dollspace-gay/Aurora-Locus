//! Reading an account's space repo: `com.atproto.space.getRecord`,
//! `listRecords`, `getLatestCommit`, `listRepoOps`, `getRepo`, `getBlob`,
//! `listBlobs`, plus `listSpaces`, `getDelegationToken` and
//! `notifyCredentialsRevoked`.
//!
//! Two kinds of reader, as the reference:
//! - the account itself (a full session or an OAuth token with `read` or
//!   `read_self` on the space), its own repo only;
//! - a syncer presenting a space credential its authority issued, with a
//!   request signature by the key the credential is bound to, addressed
//!   (`Atproto-Space-Audience`) to the repo it reads. It must ask for a MAC
//!   on commit and record responses; the account may.

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::Json;
use axum::body::Body;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use locus_auth::scopes::Operation;
use locus_store::accounts::Status;
use locus_umbrae::kem::KemKey;
use locus_umbrae::umbrae_core::mac::{self, MacHeaders, MacProfile, MacRequest};
use locus_umbrae::umbrae_core::tokens::{self, Expect, TokenError, TokenKind};
use locus_umbrae::umbrae_core::{Commit, LtHash, SpaceRecordUri, SpaceRef, didkey, httpsig};
use proto_blue_crypto::Keypair;
use serde::Deserialize;
use serde_json::{Value, json};
use zeroize::Zeroizing;

use super::{parse_space, record_uri, target};
use crate::auth;
use crate::error::{XrpcError, XrpcResult};
use crate::state::AppState;

type St = State<Arc<AppState>>;

fn now_s() -> i64 {
    locus_core::time::now_ms() / 1000
}

fn header_str<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name).and_then(|v| v.to_str().ok())
}

fn unauthorized(name: &str, message: impl Into<String>) -> XrpcError {
    XrpcError::new(StatusCode::UNAUTHORIZED, name, message)
}

fn token_error(e: &TokenError) -> XrpcError {
    let name = match e {
        TokenError::BadJwt(_) => "BadJwt",
        TokenError::BadJwtType => "BadJwtType",
        TokenError::BadJwtIss => "BadJwtIss",
        TokenError::BadJwtSub => "BadJwtSub",
        TokenError::BadJwtAudience => "BadJwtAudience",
        TokenError::BadJwtCnf => "BadJwtCnf",
        TokenError::JwtExpired => "JwtExpired",
        TokenError::BadJwtSignature => "BadJwtSignature",
    };
    unauthorized(name, e.to_string())
}

pub(crate) fn repo_not_found(repo: &str) -> XrpcError {
    XrpcError::named(
        "RepoNotFound",
        format!("Could not find repo for DID: {repo}"),
    )
}

/// The `#atproto` key of a credential's issuer (a space authority): held
/// here for a local account, else from its DID document.
pub(crate) async fn issuer_key(s: &AppState, iss: &str, refresh: bool) -> Option<String> {
    // The key held here only for an account still hosted here: one that
    // moved away (deactivated) signs with whatever its document now names.
    let here = s
        .store
        .account_by_did(iss)
        .await
        .ok()
        .flatten()
        .is_some_and(|a| {
            a.status != locus_store::accounts::Status::Deleted
                && a.status != locus_store::accounts::Status::Deactivated
        });
    if here && let Ok(k) = s.signing_key(iss).await {
        return Some(k.did());
    }
    let doc = s
        .resolvers()
        .ok()?
        .resolve_did(iss, refresh)
        .await
        .ok()
        .flatten()?;
    proto_blue_common::get_signing_did_key(&doc)
}

/// The key still held here for an account that moved away (deactivated
/// here): a credential this host issued before the move verifies by it,
/// so the request is refused as RepoDeactivated rather than as a bad
/// signature.
async fn moved_away_key(s: &AppState, iss: &str) -> Option<String> {
    let account = s.store.account_by_did(iss).await.ok().flatten()?;
    if account.status != locus_store::accounts::Status::Deactivated {
        return None;
    }
    s.signing_key(iss).await.ok().map(|k| k.did())
}

/// A space credential presented with a request, verified.
pub(crate) struct Credential {
    /// The space it's for (its `sub`).
    pub space: String,
    /// The repo it's presented to (`Atproto-Space-Audience`).
    pub audience: String,
}

/// The request's space credential, if it presents one: the token (issued
/// by the space's authority, unexpired, signed), the request's signature
/// by the bound key, and the authority not having revoked it.
pub(crate) async fn verify_credential(
    s: &AppState,
    headers: &HeaderMap,
) -> XrpcResult<Option<Credential>> {
    let Some(authorization) = header_str(headers, "authorization") else {
        return Ok(None);
    };
    let Some(jwt) = tokens::credential_from_authorization(authorization) else {
        return Ok(None);
    };
    let parsed = tokens::parse(TokenKind::Credential, jwt).map_err(|e| token_error(&e))?;
    tokens::check_claims(&parsed, now_s(), &Expect::default()).map_err(|e| token_error(&e))?;
    let verifies = |k: &Option<String>| {
        k.as_deref()
            .and_then(|k| didkey::parse_any(k).ok())
            .is_some_and(|key| tokens::verify_signature(&parsed, &key).is_ok())
    };
    let iss = parsed.claims.iss.clone();
    let first = issuer_key(s, &iss, false).await;
    if !verifies(&first) && !verifies(&moved_away_key(s, &iss).await) {
        let fresh = issuer_key(s, &iss, true).await;
        if fresh == first || !verifies(&fresh) {
            return Err(token_error(&TokenError::BadJwtSignature));
        }
    }
    let audience = header_str(headers, httpsig::AUDIENCE_HEADER)
        .filter(|a| locus_umbrae::umbrae_core::uri::is_valid_did(a))
        .ok_or_else(|| {
            unauthorized("BadSpaceSignature", "missing or invalid space audience DID")
        })?;
    let key_id = parsed.claims.cnf_kid.as_deref().unwrap_or_default();
    httpsig::verify_credential_use(
        &httpsig::CredentialFields {
            authorization: Some(authorization),
            audience: Some(audience),
            signature_input: header_str(headers, "signature-input"),
            signature: header_str(headers, "signature"),
        },
        key_id,
    )
    .map_err(|e| unauthorized("BadSpaceSignature", e.to_string()))?;
    if s.store
        .space_credential_revoked(&parsed.claims.sub, &parsed.claims.jti)
        .await?
    {
        return Err(unauthorized(
            "CredentialRevoked",
            "Space credential has been revoked",
        ));
    }
    Ok(Some(Credential {
        space: parsed.claims.sub,
        audience: audience.to_owned(),
    }))
}

/// Who is reading.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Reader {
    /// The account, its own repo.
    Own,
    /// A syncer with a space credential.
    Syncer,
}

/// Checks a read of `repo`'s repo in `space`. `export` lets a taken-down
/// account's own session read (the export methods, as the reference).
pub(crate) async fn read_access(
    s: &AppState,
    headers: &HeaderMap,
    repo: &str,
    space: &SpaceRef,
    export: bool,
) -> XrpcResult<Reader> {
    if let Some(c) = verify_credential(s, headers).await? {
        if c.audience != repo {
            return Err(unauthorized(
                "BadSpaceAudience",
                "Space credential audience does not match the repo",
            ));
        }
        if c.space != space.to_string() {
            return Err(XrpcError::named(
                "InvalidCredential",
                "Space credential is for another space",
            ));
        }
        let account = s
            .store
            .account_by_did(repo)
            .await?
            .filter(|a| a.status != Status::Deleted)
            .ok_or_else(|| repo_not_found(repo))?;
        match account.status {
            Status::Takendown | Status::Suspended => {
                return Err(XrpcError::named(
                    "RepoTakendown",
                    format!("Repo has been takendown: {repo}"),
                ));
            }
            Status::Deactivated => {
                return Err(XrpcError::named(
                    "RepoDeactivated",
                    format!("Repo has been deactivated: {repo}"),
                ));
            }
            _ => {}
        }
        return Ok(Reader::Syncer);
    }
    let extra: &[&str] = if export {
        &[locus_auth::session::SCOPE_TAKENDOWN]
    } else {
        &[]
    };
    let authed = auth::authorization(s, headers, auth::FULL, extra, auth::any_scope).await?;
    if authed.did != repo {
        return Err(repo_not_found(repo));
    }
    auth::require(&authed, |p| {
        p.assert_space(&target(space), &Operation::ReadSelf)
    })?;
    Ok(Reader::Own)
}

/// The MAC a response must (syncer) or may (account) carry.
fn mac_request(
    headers: &HeaderMap,
    profile: MacProfile,
    reader: Reader,
) -> XrpcResult<Option<MacRequest>> {
    let req = mac::parse_mac_request(header_str(headers, "accept-signature"), profile)
        .map_err(|e| XrpcError::named("InvalidSpaceMac", e.to_string()))?;
    if req.is_none() && reader == Reader::Syncer {
        return Err(XrpcError::named(
            "InvalidSpaceMac",
            format!("A MAC must be requested with tag \"{}\"", profile.tag()),
        ));
    }
    Ok(req)
}

/// The secret a MAC for `repo` is keyed with: its KEM key and the
/// requester's key share.
async fn mac_secret(s: &AppState, repo: &str, req: &MacRequest) -> XrpcResult<Zeroizing<[u8; 32]>> {
    let private = s
        .store
        .kem_private_key(repo, &s.master_key)
        .await?
        .ok_or_else(|| XrpcError::named("InvalidSpaceMac", "The account has no KEM key"))?;
    let key = KemKey::from_bytes(&private).map_err(|e| XrpcError::hidden(&e))?;
    key.shared_secret(&req.key_share)
        .map_err(|e| XrpcError::named("InvalidSpaceMac", e.to_string()))
}

/// A response with its MAC headers, if any, and `Vary: Accept-Signature`.
fn with_mac(res: impl IntoResponse, mac: Option<MacHeaders>) -> Response {
    let mut res = res.into_response();
    let h = res.headers_mut();
    h.append(header::VARY, HeaderValue::from_static("Accept-Signature"));
    if let Some(m) = mac {
        let hv = |v: &str| HeaderValue::from_str(v).ok();
        if let (Some(c), Some(i), Some(sig)) = (
            hv(&m.covered_value),
            hv(&m.signature_input),
            hv(&m.signature),
        ) {
            h.insert(m.covered_name, c);
            h.insert("signature-input", i);
            h.insert("signature", sig);
            if let Some(v) = hv(&format!("{}, signature-input, signature", m.covered_name)) {
                h.append(header::ACCESS_CONTROL_EXPOSE_HEADERS, v);
            }
        }
    }
    res
}

/// The repo's current commit.
async fn current_commit(s: &AppState, repo: &str, space: &SpaceRef) -> XrpcResult<Commit> {
    let state = s
        .store
        .space_repo_state(repo, &space.to_string())
        .await?
        .ok_or_else(|| {
            XrpcError::named(
                "RepoNotFound",
                format!("Could not find repo for space: {space}"),
            )
        })?;
    let set =
        LtHash::from_state(&state.set_hash).map_err(|e| XrpcError::hidden(&format!("{e:?}")))?;
    Commit::new(repo, space.clone(), &state.rev, &set)
        .map_err(|e| XrpcError::hidden(&format!("{e:?}")))
}

/// A commit's commit-profile MAC, when one was asked for.
async fn commit_mac(
    s: &AppState,
    repo: &str,
    commit: &Commit,
    req: Option<&MacRequest>,
) -> XrpcResult<Option<MacHeaders>> {
    match req {
        Some(r) => {
            let secret = mac_secret(s, repo, r).await?;
            Ok(Some(mac::commit_mac_headers(commit, r, &secret)))
        }
        None => Ok(None),
    }
}

fn bytes_json(b: &[u8]) -> Value {
    use base64::Engine;
    json!({"$bytes": base64::engine::general_purpose::STANDARD_NO_PAD.encode(b)})
}

fn commit_json(c: &Commit) -> Value {
    json!({
        "ver": c.ver(),
        "repo": c.repo(),
        "space": c.space().to_string(),
        "rev": c.rev(),
        "data": bytes_json(c.data()),
    })
}

fn record_json(bytes: &[u8]) -> XrpcResult<Value> {
    let v = proto_blue_lex_cbor::decode(bytes).map_err(|e| XrpcError::hidden(&e))?;
    Ok(proto_blue_lex_json::lex_to_json(&v))
}

fn page_limit(limit: Option<i64>, default: i64, max: i64) -> XrpcResult<i64> {
    let l = limit.unwrap_or(default);
    if (1..=max).contains(&l) {
        Ok(l)
    } else {
        Err(XrpcError::invalid_request(format!(
            "limit must be between 1 and {max}"
        )))
    }
}

fn invalid_cursor() -> XrpcError {
    XrpcError::named("InvalidCursor", "Invalid cursor")
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RecordParams {
    space: String,
    repo: String,
    collection: String,
    rkey: String,
}

pub async fn get_record(
    State(s): St,
    headers: HeaderMap,
    Query(p): Query<RecordParams>,
) -> XrpcResult<Response> {
    let space = parse_space(&p.space)?;
    let reader = read_access(&s, &headers, &p.repo, &space, false).await?;
    let req = mac_request(&headers, MacProfile::Record, reader)?;
    let uri = record_uri(&space, &p.repo, &p.collection, &p.rkey);
    let rec = s
        .store
        .space_record(&p.repo, &space.to_string(), &p.collection, &p.rkey)
        .await?
        .filter(|r| r.takedown_ref.is_none())
        .ok_or_else(|| {
            XrpcError::named("RecordNotFound", format!("Could not locate record: {uri}"))
        })?;
    let mac = match &req {
        Some(r) => {
            let secret = mac_secret(&s, &p.repo, r).await?;
            let parsed_uri = SpaceRecordUri::parse(&uri).map_err(|e| XrpcError::hidden(&e))?;
            let cid = locus_umbrae::umbrae_core::Cid::parse(&rec.cid)
                .map_err(|e| XrpcError::hidden(&format!("{e:?}")))?;
            Some(mac::record_mac_headers(&parsed_uri, &cid, r, &secret))
        }
        None => None,
    };
    let body = json!({"uri": uri, "cid": rec.cid, "value": record_json(&rec.value)?});
    Ok(with_mac(Json(body), mac))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ListRecordsParams {
    space: String,
    repo: String,
    collection: Option<String>,
    limit: Option<i64>,
    cursor: Option<String>,
    #[serde(default)]
    exclude_values: bool,
}

pub async fn list_records(
    State(s): St,
    headers: HeaderMap,
    Query(p): Query<ListRecordsParams>,
) -> XrpcResult<Json<Value>> {
    let space = parse_space(&p.space)?;
    read_access(&s, &headers, &p.repo, &space, false).await?;
    let limit = page_limit(p.limit, 50, 1000)?;
    let before = match &p.cursor {
        Some(c) => {
            let u = SpaceRecordUri::parse(c).map_err(|_| invalid_cursor())?;
            Some((u.collection().to_owned(), u.rkey().to_owned()))
        }
        None => None,
    };
    let rows = s
        .store
        .list_space_records_desc(
            &p.repo,
            &space.to_string(),
            p.collection.as_deref(),
            before.as_ref().map(|(c, r)| (c.as_str(), r.as_str())),
            limit,
        )
        .await?;
    let mut records = Vec::with_capacity(rows.len());
    for r in rows.iter().filter(|r| r.takedown_ref.is_none()) {
        let mut v = json!({"collection": r.collection, "rkey": r.rkey, "cid": r.cid});
        if !p.exclude_values {
            v["value"] = record_json(&r.value)?;
        }
        records.push(v);
    }
    let mut out = json!({"records": records});
    if rows.len() as i64 == limit
        && let Some(last) = rows.last()
    {
        out["cursor"] = json!(record_uri(&space, &p.repo, &last.collection, &last.rkey));
    }
    Ok(Json(out))
}

#[derive(Deserialize)]
pub struct RepoParams {
    space: String,
    repo: String,
}

pub async fn get_latest_commit(
    State(s): St,
    headers: HeaderMap,
    Query(p): Query<RepoParams>,
) -> XrpcResult<Response> {
    let space = parse_space(&p.space)?;
    let reader = read_access(&s, &headers, &p.repo, &space, false).await?;
    let req = mac_request(&headers, MacProfile::Commit, reader)?;
    let commit = current_commit(&s, &p.repo, &space).await?;
    let mac = commit_mac(&s, &p.repo, &commit, req.as_ref()).await?;
    Ok(with_mac(Json(json!({"commit": commit_json(&commit)})), mac))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ListRepoOpsParams {
    space: String,
    repo: String,
    since: Option<String>,
    limit: Option<i64>,
    cursor: Option<String>,
    #[serde(default)]
    exclude_values: bool,
}

pub async fn list_repo_ops(
    State(s): St,
    headers: HeaderMap,
    Query(p): Query<ListRepoOpsParams>,
) -> XrpcResult<Response> {
    let space = parse_space(&p.space)?;
    let reader = read_access(&s, &headers, &p.repo, &space, false).await?;
    let req = mac_request(&headers, MacProfile::Commit, reader)?;
    let limit = page_limit(p.limit, 100, 1000)?;
    let after = match &p.cursor {
        Some(c) => {
            let (rev, idx) = c.split_once('/').ok_or_else(invalid_cursor)?;
            Some((
                rev.to_owned(),
                idx.parse::<i64>().map_err(|_| invalid_cursor())?,
            ))
        }
        None => None,
    };
    let commit = current_commit(&s, &p.repo, &space).await?;
    let space_uri = space.to_string();
    let ops = s
        .store
        .list_space_ops(
            &p.repo,
            &space_uri,
            p.since.as_deref(),
            after.as_ref().map(|(r, i)| (r.as_str(), *i)),
            limit,
        )
        .await?;
    let mut out_ops = Vec::with_capacity(ops.len());
    for o in &ops {
        let mut v = json!({
            "rev": o.rev, "collection": o.op.collection, "rkey": o.op.rkey,
            "cid": o.op.cid, "prev": o.op.prev,
        });
        // The value only while it's still the record's current one.
        if !p.exclude_values
            && let Some(cid) = &o.op.cid
            && let Some(rec) = s
                .store
                .space_record(&p.repo, &space_uri, &o.op.collection, &o.op.rkey)
                .await?
            && &rec.cid == cid
            && rec.takedown_ref.is_none()
        {
            v["value"] = record_json(&rec.value)?;
        }
        out_ops.push(v);
    }
    let mut out = json!({"ops": out_ops, "commit": commit_json(&commit)});
    if ops.len() as i64 == limit
        && let Some(last) = ops.last()
    {
        out["cursor"] = json!(format!("{}/{}", last.rev, last.idx));
    }
    let mac = commit_mac(&s, &p.repo, &commit, req.as_ref()).await?;
    Ok(with_mac(Json(out), mac))
}

pub async fn get_repo(
    State(s): St,
    headers: HeaderMap,
    Query(p): Query<RepoParams>,
) -> XrpcResult<Response> {
    let space = parse_space(&p.space)?;
    let reader = read_access(&s, &headers, &p.repo, &space, true).await?;
    let req = mac_request(&headers, MacProfile::Commit, reader)?;
    let commit = current_commit(&s, &p.repo, &space).await?;
    let space_uri = space.to_string();
    // The whole repo can't be handed out while part of it is taken down.
    if s.store
        .space_repo_has_takedowns(&p.repo, &space_uri)
        .await?
    {
        return Err(XrpcError::named(
            "RecordsTakendown",
            "Records in this repo have been taken down",
        ));
    }
    // Every record, in the archive's order (bytewise by "collection/rkey").
    let mut records: BTreeMap<Vec<u8>, (String, String, Vec<u8>)> = BTreeMap::new();
    let mut after: Option<(String, String)> = None;
    loop {
        let page = s
            .store
            .list_space_records(
                &p.repo,
                &space_uri,
                None,
                after.as_ref().map(|(c, r)| (c.as_str(), r.as_str())),
                1000,
            )
            .await?;
        let Some(last) = page.last() else { break };
        after = Some((last.collection.clone(), last.rkey.clone()));
        for r in page {
            records.insert(
                format!("{}/{}", r.collection, r.rkey).into_bytes(),
                (r.collection, r.rkey, r.value),
            );
        }
    }
    let star = locus_umbrae::umbrae_core::repo_archive::write_repo_archive(
        &commit,
        records
            .values()
            .map(|(c, r, v)| (c.as_str(), r.as_str(), v.as_slice())),
    )
    .map_err(|e| XrpcError::hidden(&format!("{e:?}")))?;
    let mac = commit_mac(&s, &p.repo, &commit, req.as_ref()).await?;
    let res = (
        [(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/vnd.dasl.star"),
        )],
        star,
    );
    Ok(with_mac(res, mac))
}

#[derive(Deserialize)]
pub struct BlobParams {
    space: String,
    repo: String,
    cid: String,
}

pub async fn get_blob(
    State(s): St,
    headers: HeaderMap,
    Query(p): Query<BlobParams>,
) -> XrpcResult<Response> {
    let space = parse_space(&p.space)?;
    read_access(&s, &headers, &p.repo, &space, true).await?;
    let not_found = || XrpcError::named("BlobNotFound", "Blob not found");
    // Only a blob a record in this space links.
    if !s
        .store
        .space_blob_referenced(&p.repo, &space.to_string(), &p.cid)
        .await?
    {
        return Err(not_found());
    }
    let row = s
        .store
        .blob(&p.repo, &p.cid)
        .await?
        .filter(|r| r.takedown_ref.is_none() && r.state != "quarantined")
        .ok_or_else(not_found)?;
    let reader = crate::blob_migration::read_tracked(&s, &row.storage_key, None)
        .await
        .map_err(|e| XrpcError::hidden(&e))?
        .ok_or_else(not_found)?;
    let mut res = Response::new(Body::from_stream(reader.body));
    let h = res.headers_mut();
    let hv = |v: &str| HeaderValue::from_str(v).unwrap_or_else(|_| HeaderValue::from_static(""));
    h.insert(header::CONTENT_TYPE, hv(&row.mime_type));
    h.insert(header::CONTENT_LENGTH, hv(&reader.len.to_string()));
    h.insert(
        "x-content-type-options",
        HeaderValue::from_static("nosniff"),
    );
    h.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static("default-src 'none'; sandbox"),
    );
    h.insert(
        header::CONTENT_DISPOSITION,
        hv(&format!("attachment; filename=\"{}\"", p.cid)),
    );
    Ok(res)
}

#[derive(Deserialize)]
pub struct ListBlobsParams {
    space: String,
    repo: String,
    limit: Option<i64>,
    cursor: Option<String>,
}

pub async fn list_blobs(
    State(s): St,
    headers: HeaderMap,
    Query(p): Query<ListBlobsParams>,
) -> XrpcResult<Json<Value>> {
    let space = parse_space(&p.space)?;
    read_access(&s, &headers, &p.repo, &space, true).await?;
    let limit = page_limit(p.limit, 500, 1000)?;
    let cids = s
        .store
        .list_space_blobs(&p.repo, &space.to_string(), p.cursor.as_deref(), limit)
        .await?;
    let mut out = json!({"cids": cids});
    if cids.len() as i64 == limit
        && let Some(last) = cids.last()
    {
        out["cursor"] = json!(last);
    }
    Ok(Json(out))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ListSpacesParams {
    space_did: Option<String>,
    space_type: Option<String>,
    limit: Option<i64>,
    cursor: Option<String>,
}

/// The spaces the caller has a repo in, or is the authority of.
pub async fn list_spaces(
    State(s): St,
    headers: HeaderMap,
    Query(p): Query<ListSpacesParams>,
) -> XrpcResult<Json<Value>> {
    let authed = auth::authorization(
        &s,
        &headers,
        auth::FULL,
        &[locus_auth::session::SCOPE_TAKENDOWN],
        auth::any_scope,
    )
    .await?;
    let target = locus_auth::scopes::Target {
        space_type: p.space_type.as_deref().unwrap_or("*"),
        authority: p.space_did.as_deref().unwrap_or("*"),
        skey: "*",
    };
    auth::require(&authed, |perm| {
        perm.assert_space(&target, &Operation::ReadSelf)
    })?;
    let limit = page_limit(p.limit, 50, 100)?;
    if let Some(c) = &p.cursor
        && SpaceRef::parse(c).is_err()
    {
        return Err(invalid_cursor());
    }
    let did = &authed.did;
    let mut found: BTreeMap<String, Value> = BTreeMap::new();
    for (space, rev, set_hash) in s.store.space_repos_of(did).await? {
        let data = LtHash::from_state(&set_hash)
            .map(|h| h.digest())
            .map_err(|e| XrpcError::hidden(&format!("{e:?}")))?;
        found.insert(
            space.clone(),
            json!({"space": space, "repoRev": rev, "data": bytes_json(&data)}),
        );
    }
    for sp in s.store.spaces_of_authority(did).await? {
        let entry = found
            .entry(sp.uri.clone())
            .or_insert_with(|| json!({"space": sp.uri}));
        if let Some(rev) = s.store.space_rev(&sp.uri).await? {
            entry["spaceRev"] = json!(rev);
        }
    }
    let mut spaces = Vec::new();
    for (uri, v) in found {
        let Ok(r) = SpaceRef::parse(&uri) else {
            continue;
        };
        if p.space_did.as_deref().is_some_and(|d| d != r.authority())
            || p.space_type.as_deref().is_some_and(|t| t != r.space_type())
            || p.cursor.as_deref().is_some_and(|c| uri.as_str() <= c)
        {
            continue;
        }
        // The caller's own deleted spaces are gone.
        if r.authority() == did
            && s.store
                .space(&uri)
                .await?
                .is_some_and(|sp| sp.deleted_at.is_some())
        {
            continue;
        }
        spaces.push(v);
        if spaces.len() as i64 == limit {
            break;
        }
    }
    let mut out = json!({"spaces": spaces});
    if spaces.len() as i64 == limit
        && let Some(last) = spaces.last()
    {
        out["cursor"] = last["space"].clone();
    }
    Ok(Json(out))
}

#[derive(Deserialize)]
pub struct SpaceParam {
    space: String,
}

/// A 60-second, single-use delegation of the caller's access to a space,
/// signed with its repo key, for an app to present to the space's host.
pub async fn get_delegation_token(
    State(s): St,
    headers: HeaderMap,
    Query(p): Query<SpaceParam>,
) -> XrpcResult<Json<Value>> {
    let space = parse_space(&p.space)?;
    let authed = auth::authorization(&s, &headers, auth::FULL, &[], auth::any_scope).await?;
    let account = auth::account_checked(&s, &authed.did, true).await?;
    auth::require(&authed, |perm| {
        perm.assert_space(&target(&space), &Operation::Read)
    })?;
    let (_, private) = s
        .store
        .get_signing_key(&account.did, &s.master_key)
        .await?
        .ok_or_else(|| XrpcError::hidden(&"an account without a signing key"))?;
    let signer = locus_umbrae::k256_signer(&private)
        .ok_or_else(|| XrpcError::hidden(&"a signing key that isn't secp256k1"))?;
    let token = tokens::create_delegation_token(&account.did, &space, &signer, now_s());
    Ok(Json(json!({"token": token})))
}

#[derive(Deserialize)]
pub struct RevokedInput {
    space: String,
    credentials: Vec<String>,
}

/// How long a revocation is kept: past the longest credential lifetime.
const REVOCATION_KEEP_MS: i64 = (tokens::CREDENTIAL_MAX_AGE_SEC + 60) * 1000;

/// A space's authority revokes credentials it issued, so the repos here
/// refuse them until they'd have expired.
pub async fn notify_credentials_revoked(
    State(s): St,
    headers: HeaderMap,
    Json(input): Json<RevokedInput>,
) -> XrpcResult<Json<Value>> {
    let (iss, aud) = auth::service_auth_with(
        &s,
        &headers,
        "com.atproto.space.notifyCredentialsRevoked",
        &|_| true,
    )
    .await?;
    // Addressed to an account here.
    if s.store.account_by_did(&aud).await?.is_none() {
        return Err(unauthorized(
            "BadJwtAudience",
            "jwt audience is not an account here",
        ));
    }
    let space = parse_space(&input.space)?;
    if iss != space.authority() {
        return Err(unauthorized(
            "BadJwtIss",
            "only the space's authority revokes its credentials",
        ));
    }
    if input.credentials.len() > 100 {
        return Err(XrpcError::invalid_request(
            "At most 100 credentials at a time",
        ));
    }
    s.store
        .revoke_space_credentials(
            &space.to_string(),
            &input.credentials,
            locus_core::time::now_ms() + REVOCATION_KEEP_MS,
        )
        .await?;
    Ok(Json(json!({})))
}

pub fn routes() -> axum::Router<Arc<AppState>> {
    use axum::routing::{get, post};
    axum::Router::new()
        .route("/xrpc/com.atproto.space.getRecord", get(get_record))
        .route("/xrpc/com.atproto.space.listRecords", get(list_records))
        .route(
            "/xrpc/com.atproto.space.getLatestCommit",
            get(get_latest_commit),
        )
        .route("/xrpc/com.atproto.space.listRepoOps", get(list_repo_ops))
        .route("/xrpc/com.atproto.space.getRepo", get(get_repo))
        .route("/xrpc/com.atproto.space.getBlob", get(get_blob))
        .route("/xrpc/com.atproto.space.listBlobs", get(list_blobs))
        .route("/xrpc/com.atproto.space.listSpaces", get(list_spaces))
        .route(
            "/xrpc/com.atproto.space.getDelegationToken",
            get(get_delegation_token),
        )
        .route(
            "/xrpc/com.atproto.space.notifyCredentialsRevoked",
            post(notify_credentials_revoked),
        )
}
