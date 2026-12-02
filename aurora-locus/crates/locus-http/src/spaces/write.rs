//! Writes to an account's own space repo: `com.atproto.space.createRecord`,
//! `putRecord`, `deleteRecord`, `applyWrites` and `clearRecords`, and
//! [`apply_space_writes`], the one path every write takes (in-process
//! callers too, which have already decided the write is allowed).
//!
//! A write commits its records, the repo's set hash and rev, and its op
//! log entries in one transaction under the repo's lock. As the reference:
//! - only the authority's own writes need the space to exist here; a
//!   member's PDS writes to a space hosted anywhere, and the space's host
//!   decides whether it counts;
//! - one fresh rev per write, after the repo's last;
//! - no swapRecord, and no commit in the response;
//! - referenced blobs must be uploaded first; the write makes them
//!   permanent.

use std::collections::BTreeSet;
use std::sync::Arc;

use axum::Json;
use axum::extract::State;
use axum::http::HeaderMap;
use locus_auth::scopes::{Operation, SpaceAction};
use locus_repo::records::{self, PreparedRecord};
use locus_store::spaces::{PutSpaceRecord, SpaceOp, SpaceRepo};
use locus_umbrae::umbrae_core::{LtHash, SpaceRef};
use serde::Deserialize;
use serde_json::{Value, json};

use super::{
    MAX_RECORD_BYTES, PUBLISHED_COLLECTIONS, own_repo, parse_space, record_uri, space_not_found,
    target,
};
use crate::auth;
use crate::error::{XrpcError, XrpcResult};
use crate::state::AppState;

type St = State<Arc<AppState>>;

/// One write to a space repo.
#[derive(Debug, Clone)]
pub enum SpaceWrite {
    Create {
        collection: String,
        /// A fresh TID when absent.
        rkey: Option<String>,
        value: Value,
    },
    Update {
        collection: String,
        rkey: String,
        value: Value,
    },
    Delete {
        collection: String,
        rkey: String,
    },
}

impl SpaceWrite {
    fn collection(&self) -> &str {
        match self {
            Self::Create { collection, .. }
            | Self::Update { collection, .. }
            | Self::Delete { collection, .. } => collection,
        }
    }

    fn action(&self) -> SpaceAction {
        match self {
            Self::Create { .. } => SpaceAction::Create,
            Self::Update { .. } => SpaceAction::Update,
            Self::Delete { .. } => SpaceAction::Delete,
        }
    }

    /// Rate-limit points, as the reference.
    fn points(&self) -> i64 {
        match self {
            Self::Create { .. } => 3,
            Self::Update { .. } => 2,
            Self::Delete { .. } => 1,
        }
    }
}

/// What one write came to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpaceWriteResult {
    pub action: SpaceAction,
    pub uri: String,
    /// None for a delete.
    pub cid: Option<String>,
    pub validation_status: Option<&'static str>,
}

/// A committed write.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpaceWriteOutcome {
    pub rev: String,
    /// SHA-256 of the repo's set hash: the commit's `data`.
    pub data: [u8; 32],
    pub results: Vec<SpaceWriteResult>,
}

struct Prepared {
    action: SpaceAction,
    collection: String,
    rkey: String,
    record: Option<PreparedRecord>,
}

fn invalid_record(e: records::InvalidRecord) -> XrpcError {
    XrpcError::invalid_request(e.0)
}

fn check_collection(collection: &str) -> XrpcResult<()> {
    if PUBLISHED_COLLECTIONS.contains(&collection) {
        return Err(XrpcError::invalid_request(format!(
            "{collection} records are published by the PDS from a space's configuration \
             and cannot be written directly"
        )));
    }
    Ok(())
}

/// The value with each at:space URI replaced by the at:// URI of the same
/// shape (the authority, or the author, collection and record key), for
/// validating against lexicons whose fields say `at-uri`; and whether it had
/// any.
fn space_uri_stand_ins(v: &Value) -> (Value, bool) {
    use locus_umbrae::umbrae_core::{SpaceRecordUri, SpaceRef};
    match v {
        Value::String(s) if s.starts_with("at:space/") => {
            if let Ok(u) = SpaceRecordUri::parse(s) {
                (
                    Value::String(format!(
                        "at://{}/{}/{}",
                        u.author(),
                        u.collection(),
                        u.rkey()
                    )),
                    true,
                )
            } else if let Ok(r) = SpaceRef::parse(s) {
                (Value::String(format!("at://{}", r.authority())), true)
            } else {
                (v.clone(), false)
            }
        }
        Value::Array(a) => {
            let mut any = false;
            let out = a
                .iter()
                .map(|x| {
                    let (y, has) = space_uri_stand_ins(x);
                    any |= has;
                    y
                })
                .collect();
            (Value::Array(out), any)
        }
        Value::Object(m) => {
            let mut any = false;
            let out = m
                .iter()
                .map(|(k, x)| {
                    let (y, has) = space_uri_stand_ins(x);
                    any |= has;
                    (k.clone(), y)
                })
                .collect();
            (Value::Object(out), any)
        }
        _ => (v.clone(), false),
    }
}

fn prepare(
    s: &AppState,
    w: &SpaceWrite,
    validate: Option<bool>,
    publishing: bool,
) -> XrpcResult<Prepared> {
    if !publishing {
        check_collection(w.collection())?;
    }
    let limit = crate::repo::record_limit(s).min(MAX_RECORD_BYTES);
    let (rkey, value) = match w {
        SpaceWrite::Create { rkey, value, .. } => (
            rkey.clone().unwrap_or_else(|| s.repo.tids().next()),
            Some(value),
        ),
        SpaceWrite::Update { rkey, value, .. } => (rkey.clone(), Some(value)),
        SpaceWrite::Delete { rkey, .. } => (rkey.clone(), None),
    };
    records::check_rkey(&rkey).map_err(invalid_record)?;
    let record = match value {
        Some(v) => {
            let (stand_in, has_space_uris) = space_uri_stand_ins(v);
            if has_space_uris && validate != Some(false) {
                // Validated with each at:space URI in an at-uri's place
                // (as the reference accepts them inside a space); stored as given.
                let checked = records::prepare_record(
                    w.collection(),
                    &rkey,
                    records::parse_json(&stand_in).map_err(invalid_record)?,
                    validate,
                    limit,
                )
                .map_err(invalid_record)?;
                let mut stored = records::prepare_record(
                    w.collection(),
                    &rkey,
                    records::parse_json(v).map_err(invalid_record)?,
                    Some(false),
                    limit,
                )
                .map_err(invalid_record)?;
                stored.status = checked.status;
                Some(stored)
            } else {
                let lex = records::parse_json(v).map_err(invalid_record)?;
                Some(
                    records::prepare_record(w.collection(), &rkey, lex, validate, limit)
                        .map_err(invalid_record)?,
                )
            }
        }
        None => None,
    };
    Ok(Prepared {
        action: w.action(),
        collection: w.collection().to_owned(),
        rkey,
        record,
    })
}

/// Applies writes to `repo`'s repo in `space` as one commit. The caller
/// has decided the writes are allowed (an XRPC handler checks the caller
/// and its grant first). Returns None for an empty batch, which commits
/// nothing.
pub async fn apply_space_writes(
    s: &AppState,
    repo: &str,
    space: &SpaceRef,
    writes: &[SpaceWrite],
    validate: Option<bool>,
) -> XrpcResult<Option<SpaceWriteOutcome>> {
    apply(s, repo, space, writes, validate, false).await
}

/// The PDS's own writes of a space's published configuration (the policy
/// and member records) into the authority's repo: the one path that may
/// write those collections.
pub(crate) async fn apply_published_writes(
    s: &AppState,
    authority: &str,
    space: &SpaceRef,
    writes: &[SpaceWrite],
) -> XrpcResult<Option<SpaceWriteOutcome>> {
    apply(s, authority, space, writes, None, true).await
}

async fn apply(
    s: &AppState,
    repo: &str,
    space: &SpaceRef,
    writes: &[SpaceWrite],
    validate: Option<bool>,
    publishing: bool,
) -> XrpcResult<Option<SpaceWriteOutcome>> {
    if writes.is_empty() {
        return Ok(None);
    }
    let prepared = writes
        .iter()
        .map(|w| prepare(s, w, validate, publishing))
        .collect::<XrpcResult<Vec<_>>>()?;
    let space_uri = space.to_string();

    let mut tx = s.store.begin().await?;
    tx.lock_space_repo(repo, &space_uri).await?;
    // The authority's own writes need the space; anyone else's don't.
    if space.authority() == repo {
        match tx.space_for_update(&space_uri).await? {
            Some(sp) if sp.deleted_at.is_none() => {}
            _ => return Err(space_not_found()),
        }
    }
    let state = tx.space_repo(repo, &space_uri).await?;
    let mut set = match &state {
        Some(st) => LtHash::from_state(&st.set_hash)
            .map_err(|e| XrpcError::hidden(&format!("space set hash: {e:?}")))?,
        None => LtHash::new(),
    };
    let rev = s
        .repo
        .tids()
        .next_after(state.as_ref().map(|st| st.rev.as_str()));

    let mut ops = Vec::with_capacity(prepared.len());
    let mut results = Vec::with_capacity(prepared.len());
    let mut named: BTreeSet<(String, String, i64)> = BTreeSet::new();
    let mut dropped: BTreeSet<String> = BTreeSet::new();
    for p in &prepared {
        let prev = tx
            .space_record_cid(repo, &space_uri, &p.collection, &p.rkey)
            .await?;
        let path = format!("{}/{}", p.collection, p.rkey);
        match (p.action, &prev) {
            (SpaceAction::Delete | SpaceAction::Update, None) => {
                return Err(XrpcError::named(
                    "RecordNotFound",
                    format!("Record not found: {path}"),
                ));
            }
            (SpaceAction::Create, Some(_)) => {
                return Err(XrpcError::named(
                    "RecordAlreadyExists",
                    format!("Record already exists: {path}"),
                ));
            }
            _ => {}
        }
        if prev.is_some() {
            dropped.extend(
                tx.space_record_blob_cids(repo, &space_uri, &p.collection, &p.rkey)
                    .await?,
            );
        }
        if let Some(old) = &prev {
            set.remove_record(&p.collection, &p.rkey, old);
        }
        let cid = match &p.record {
            Some(rec) => {
                let cid = rec.cid.to_string_base32();
                let blobs: Vec<String> =
                    rec.blobs.iter().map(|b| b.cid.to_string_base32()).collect();
                for b in &rec.blobs {
                    named.insert((b.cid.to_string_base32(), b.mime_type.clone(), b.size));
                }
                tx.put_space_record(
                    repo,
                    &space_uri,
                    &PutSpaceRecord {
                        collection: &p.collection,
                        rkey: &p.rkey,
                        cid: &cid,
                        value: &rec.bytes,
                        repo_rev: &rev,
                        blobs: &blobs,
                    },
                )
                .await?;
                set.add_record(&p.collection, &p.rkey, &cid);
                Some(cid)
            }
            None => {
                tx.delete_space_record(repo, &space_uri, &p.collection, &p.rkey)
                    .await?;
                None
            }
        };
        ops.push(SpaceOp {
            collection: p.collection.clone(),
            rkey: p.rkey.clone(),
            cid: cid.clone(),
            prev,
        });
        results.push(SpaceWriteResult {
            action: p.action,
            uri: record_uri(space, repo, &p.collection, &p.rkey),
            cid,
            validation_status: p.record.as_ref().and_then(|r| r.status).map(|v| v.as_str()),
        });
    }

    // Blobs: each one named must be uploaded, with the MIME type and size
    // the record says; it becomes permanent. One no longer linked from any
    // record is marked unreferenced, for GC.
    let mut moves = Vec::new();
    if !named.is_empty() || !dropped.is_empty() {
        let epoch = tx.blob_backend().await?.epoch;
        for (cid, mime, size) in &named {
            let key = locus_store::blob::permanent_key(repo, cid);
            let row = tx
                .reference_blob(repo, cid, &key, epoch)
                .await?
                .ok_or_else(|| {
                    XrpcError::named("BlobNotFound", format!("Could not find blob: {cid}"))
                })?;
            if &row.mime_type != mime {
                return Err(XrpcError::named(
                    "InvalidMimeType",
                    format!(
                        "Referenced Mimetype does not match stored blob. Expected: {}, Got: {mime}",
                        row.mime_type
                    ),
                ));
            }
            if row.size != *size {
                return Err(XrpcError::named(
                    "InvalidSize",
                    format!(
                        "Referenced Size does not match stored blob. Expected: {}, Got: {size}",
                        row.size
                    ),
                ));
            }
            if row.pending_move.as_deref() == Some(key.as_str()) {
                moves.push(locus_store::blob::PendingMove {
                    did: repo.to_owned(),
                    cid: cid.clone(),
                    from: row.storage_key.clone(),
                    to: key,
                });
            }
        }
        for cid in &dropped {
            tx.orphan_blob_if_unreferenced(repo, cid).await?;
        }
    }

    tx.set_space_repo(
        repo,
        &space_uri,
        &SpaceRepo {
            rev: rev.clone(),
            set_hash: set.state().to_vec(),
        },
    )
    .await?;
    tx.append_space_ops(repo, &space_uri, &rev, &ops).await?;
    tx.commit().await?;
    crate::repo::finish_moves(s, &moves).await;
    let outcome = SpaceWriteOutcome {
        rev,
        data: set.digest(),
        results,
    };
    super::notify::after_write(s, repo, space, &outcome).await;
    Ok(Some(outcome))
}

/// Deletes every record of `repo`'s repo in `space`, but for the published
/// configuration records in the authority's own repo. The op log is reset
/// and the repo moves to a new rev. Returns None when there was nothing to
/// delete (no commit).
pub async fn clear_space_records(
    s: &AppState,
    repo: &str,
    space: &SpaceRef,
) -> XrpcResult<Option<SpaceWriteOutcome>> {
    let space_uri = space.to_string();
    let keep: &[&str] = if space.authority() == repo {
        &PUBLISHED_COLLECTIONS
    } else {
        &[]
    };
    let mut tx = s.store.begin().await?;
    tx.lock_space_repo(repo, &space_uri).await?;
    let Some(state) = tx.space_repo(repo, &space_uri).await? else {
        return Ok(None);
    };
    let mut set = LtHash::new();
    let mut dropped = BTreeSet::new();
    let mut deleted = 0;
    for (collection, rkey, cid) in tx.space_record_cids(repo, &space_uri).await? {
        if keep.contains(&collection.as_str()) {
            set.add_record(&collection, &rkey, &cid);
            continue;
        }
        dropped.extend(
            tx.space_record_blob_cids(repo, &space_uri, &collection, &rkey)
                .await?,
        );
        tx.delete_space_record(repo, &space_uri, &collection, &rkey)
            .await?;
        deleted += 1;
    }
    if deleted == 0 {
        return Ok(None);
    }
    for cid in &dropped {
        tx.orphan_blob_if_unreferenced(repo, cid).await?;
    }
    let rev = s.repo.tids().next_after(Some(&state.rev));
    tx.clear_space_oplog(repo, &space_uri).await?;
    tx.set_space_repo(
        repo,
        &space_uri,
        &SpaceRepo {
            rev: rev.clone(),
            set_hash: set.state().to_vec(),
        },
    )
    .await?;
    tx.commit().await?;
    let outcome = SpaceWriteOutcome {
        rev,
        data: set.digest(),
        results: Vec::new(),
    };
    super::notify::after_write(s, repo, space, &outcome).await;
    Ok(Some(outcome))
}

// ---------------------------------------------------------------- XRPC

/// The caller, checked as the reference's write handlers do: a full
/// session or OAuth token (never an app password), an active account,
/// writing to its own repo, with a grant for each `(action, collection)`.
async fn writer(
    s: &AppState,
    headers: &HeaderMap,
    repo: &str,
    space: &SpaceRef,
    needs: &[(SpaceAction, &str)],
) -> XrpcResult<String> {
    let authed = auth::authorization(s, headers, auth::FULL, &[], auth::any_scope).await?;
    let account = auth::account_checked(s, &authed.did, true).await?;
    own_repo(repo, &account.did)?;
    for (_, collection) in needs {
        check_collection(collection)?;
    }
    auth::require(&authed, |p| {
        for (action, collection) in needs {
            p.assert_space(&target(space), &Operation::Write(*action, collection))?;
        }
        Ok(())
    })?;
    Ok(account.did)
}

fn result_json(r: &SpaceWriteResult) -> Value {
    let mut v = json!({"uri": r.uri});
    if let Some(cid) = &r.cid {
        v["cid"] = json!(cid);
    }
    if let Some(st) = r.validation_status {
        v["validationStatus"] = json!(st);
    }
    v
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateRecordInput {
    space: String,
    repo: String,
    collection: String,
    rkey: Option<String>,
    validate: Option<bool>,
    record: Value,
}

pub async fn create_record(
    State(s): St,
    headers: HeaderMap,
    Json(input): Json<CreateRecordInput>,
) -> XrpcResult<Json<Value>> {
    let space = parse_space(&input.space)?;
    let did = writer(
        &s,
        &headers,
        &input.repo,
        &space,
        &[(SpaceAction::Create, &input.collection)],
    )
    .await?;
    let write = SpaceWrite::Create {
        collection: input.collection,
        rkey: input.rkey,
        value: input.record,
    };
    crate::ratelimit::limit_space_write(&s, &did, write.points()).await?;
    let outcome = apply_space_writes(&s, &did, &space, &[write], input.validate)
        .await?
        .ok_or_else(|| XrpcError::hidden(&"a space write committed nothing"))?;
    Ok(Json(result_json(&outcome.results[0])))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PutRecordInput {
    space: String,
    repo: String,
    collection: String,
    rkey: String,
    validate: Option<bool>,
    record: Value,
}

pub async fn put_record(
    State(s): St,
    headers: HeaderMap,
    Json(input): Json<PutRecordInput>,
) -> XrpcResult<Json<Value>> {
    let space = parse_space(&input.space)?;
    // An update of a record that's there, else a create.
    let exists = s
        .store
        .space_record(
            &input.repo,
            &space.to_string(),
            &input.collection,
            &input.rkey,
        )
        .await?
        .is_some();
    let action = if exists {
        SpaceAction::Update
    } else {
        SpaceAction::Create
    };
    let did = writer(
        &s,
        &headers,
        &input.repo,
        &space,
        &[(action, &input.collection)],
    )
    .await?;
    let write = if exists {
        SpaceWrite::Update {
            collection: input.collection,
            rkey: input.rkey,
            value: input.record,
        }
    } else {
        SpaceWrite::Create {
            collection: input.collection,
            rkey: Some(input.rkey),
            value: input.record,
        }
    };
    crate::ratelimit::limit_space_write(&s, &did, 2).await?;
    let outcome = apply_space_writes(&s, &did, &space, &[write], input.validate)
        .await?
        .ok_or_else(|| XrpcError::hidden(&"a space write committed nothing"))?;
    Ok(Json(result_json(&outcome.results[0])))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeleteRecordInput {
    space: String,
    repo: String,
    collection: String,
    rkey: String,
}

pub async fn delete_record(
    State(s): St,
    headers: HeaderMap,
    Json(input): Json<DeleteRecordInput>,
) -> XrpcResult<Json<Value>> {
    let space = parse_space(&input.space)?;
    let did = writer(
        &s,
        &headers,
        &input.repo,
        &space,
        &[(SpaceAction::Delete, &input.collection)],
    )
    .await?;
    crate::ratelimit::limit_space_write(&s, &did, 1).await?;
    // Deleting what isn't there is no write (as the reference).
    if s.store
        .space_record(&did, &space.to_string(), &input.collection, &input.rkey)
        .await?
        .is_none()
    {
        return Ok(Json(json!({})));
    }
    let write = SpaceWrite::Delete {
        collection: input.collection,
        rkey: input.rkey,
    };
    match apply_space_writes(&s, &did, &space, &[write], None).await {
        // Gone meanwhile: still nothing to do.
        Err(e) if e.error == "RecordNotFound" => {}
        other => {
            other?;
        }
    }
    Ok(Json(json!({})))
}

/// The most writes one applyWrites takes.
const MAX_BATCH: usize = 200;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ApplyWritesInput {
    space: String,
    repo: String,
    validate: Option<bool>,
    writes: Vec<Value>,
}

fn batch_write(v: &Value) -> XrpcResult<SpaceWrite> {
    let field = |k: &str| v.get(k).and_then(Value::as_str).map(str::to_owned);
    let collection = field("collection")
        .ok_or_else(|| XrpcError::invalid_request("Input/writes must have a collection"))?;
    let need_rkey = || {
        field("rkey").ok_or_else(|| XrpcError::invalid_request("Input/writes must have an rkey"))
    };
    let value = || {
        v.get("value")
            .filter(|x| x.is_object())
            .cloned()
            .ok_or_else(|| XrpcError::invalid_request("Input/writes must have a value"))
    };
    match v.get("$type").and_then(Value::as_str) {
        Some("com.atproto.space.applyWrites#create") => Ok(SpaceWrite::Create {
            collection,
            rkey: field("rkey"),
            value: value()?,
        }),
        Some("com.atproto.space.applyWrites#update") => Ok(SpaceWrite::Update {
            collection,
            rkey: need_rkey()?,
            value: value()?,
        }),
        Some("com.atproto.space.applyWrites#delete") => Ok(SpaceWrite::Delete {
            collection,
            rkey: need_rkey()?,
        }),
        _ => Err(XrpcError::invalid_request(
            "Input/writes must be a create, update or delete",
        )),
    }
}

pub async fn apply_writes(
    State(s): St,
    headers: HeaderMap,
    Json(input): Json<ApplyWritesInput>,
) -> XrpcResult<Json<Value>> {
    let space = parse_space(&input.space)?;
    if input.writes.len() > MAX_BATCH {
        return Err(XrpcError::invalid_request(format!(
            "Too many writes. Max: {MAX_BATCH}"
        )));
    }
    let writes = input
        .writes
        .iter()
        .map(batch_write)
        .collect::<XrpcResult<Vec<_>>>()?;
    let needs: Vec<(SpaceAction, &str)> = writes
        .iter()
        .map(|w| (w.action(), w.collection()))
        .collect();
    let did = writer(&s, &headers, &input.repo, &space, &needs).await?;
    let points = writes.iter().map(SpaceWrite::points).sum();
    crate::ratelimit::limit_space_write(&s, &did, points).await?;
    let results = match apply_space_writes(&s, &did, &space, &writes, input.validate).await? {
        Some(o) => o
            .results
            .iter()
            .map(|r| {
                let kind = match r.action {
                    SpaceAction::Create => "createResult",
                    SpaceAction::Update => "updateResult",
                    _ => "deleteResult",
                };
                let mut v = if r.action == SpaceAction::Delete {
                    json!({})
                } else {
                    result_json(r)
                };
                v["$type"] = json!(format!("com.atproto.space.applyWrites#{kind}"));
                v
            })
            .collect(),
        None => Vec::new(),
    };
    Ok(Json(json!({"results": results})))
}

#[derive(Deserialize)]
pub struct ClearRecordsInput {
    space: String,
    repo: String,
}

pub async fn clear_records(
    State(s): St,
    headers: HeaderMap,
    Json(input): Json<ClearRecordsInput>,
) -> XrpcResult<Json<Value>> {
    let space = parse_space(&input.space)?;
    // A delete grant for every collection the repo has (bar the kept ones).
    let held: Vec<String> = s
        .store
        .list_space_records(&input.repo, &space.to_string(), None, None, i64::MAX)
        .await?
        .into_iter()
        .map(|r| r.collection)
        .filter(|c| {
            !(space.authority() == input.repo && PUBLISHED_COLLECTIONS.contains(&c.as_str()))
        })
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let authed = auth::authorization(&s, &headers, auth::FULL, &[], auth::any_scope).await?;
    let account = auth::account_checked(&s, &authed.did, true).await?;
    own_repo(&input.repo, &account.did)?;
    auth::require(&authed, |p| {
        for c in &held {
            p.assert_space(&target(&space), &Operation::Write(SpaceAction::Delete, c))?;
        }
        Ok(())
    })?;
    crate::ratelimit::limit_space_write(&s, &account.did, 1).await?;
    clear_space_records(&s, &account.did, &space).await?;
    Ok(Json(json!({})))
}

pub fn routes() -> axum::Router<Arc<AppState>> {
    use axum::routing::post;
    axum::Router::new()
        .route("/xrpc/com.atproto.space.createRecord", post(create_record))
        .route("/xrpc/com.atproto.space.putRecord", post(put_record))
        .route("/xrpc/com.atproto.space.deleteRecord", post(delete_record))
        .route("/xrpc/com.atproto.space.applyWrites", post(apply_writes))
        .route("/xrpc/com.atproto.space.clearRecords", post(clear_records))
}
