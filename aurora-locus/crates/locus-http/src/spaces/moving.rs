//! `tools.umbrae.private.move`: the native move of an account's posts,
//! reposts and likes (with each post's gates) between its public repo and
//! its private space, one batch of up to 200 records per call, by the
//! batched client move's rules:
//! - **order:** posts newest first, each with its threadgate and postgate,
//!   then reposts, then likes;
//! - **each record** is written to the other side at the same collection
//!   and key (skipped where the same CID is already there), and only once
//!   that write succeeded is the copy it came from deleted;
//! - **refused** records stay where they are, are listed in `refused`, and
//!   are passed over by later calls;
//! - **going public** keeps what stays private (`stays_private`: the rules,
//!   approvals, others' records and anything naming them) and rewrites the
//!   owner's references to their public form (`going_public_value`).
//!
//! Served on the account's own PDS, to a full-access session: it moves the
//! whole account.

use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;

use axum::Json;
use axum::extract::State;
use axum::http::HeaderMap;
use locus_repo::Action;
use locus_umbrae::umbrae::private as up;
use locus_umbrae::umbrae::space::private_space;
use locus_umbrae::umbrae_core::{SpaceRecordUri, SpaceRef, Value as D};
use serde::Deserialize;
use serde_json::{Value, json};

use super::write::{SpaceWrite, apply_space_writes};
use crate::error::{XrpcError, XrpcResult};
use crate::state::AppState;

/// Records moved per call.
const BATCH: usize = 200;
const POST: &str = "app.bsky.feed.post";
const GATES: [&str; 2] = ["app.bsky.feed.threadgate", "app.bsky.feed.postgate"];
const LATER: [&str; 2] = ["app.bsky.feed.repost", "app.bsky.feed.like"];

#[derive(Deserialize)]
pub struct MoveInput {
    direction: String,
}

/// One record to move: (collection, rkey, cid, DAG-CBOR bytes).
type Item = (String, String, String, Vec<u8>);

/// The move's order over records keyed by (collection, rkey): posts
/// newest first, each followed by its gates; then reposts, then likes,
/// newest first.
fn ordered(mut items: HashMap<(String, String), (String, Vec<u8>)>) -> Vec<Item> {
    type Held = HashMap<(String, String), (String, Vec<u8>)>;
    fn take(items: &mut Held, c: &str, r: &str, out: &mut Vec<Item>) {
        if let Some((cid, bytes)) = items.remove(&(c.to_owned(), r.to_owned())) {
            out.push((c.to_owned(), r.to_owned(), cid, bytes));
        }
    }
    fn keys(c: &str, items: &Held) -> Vec<String> {
        let mut k: Vec<String> = items
            .keys()
            .filter(|(col, _)| col == c)
            .map(|(_, r)| r.clone())
            .collect();
        k.sort_by(|a, b| b.cmp(a));
        k
    }
    let mut out = Vec::new();
    for r in keys(POST, &items) {
        take(&mut items, POST, &r, &mut out);
        for g in GATES {
            take(&mut items, g, &r, &mut out);
        }
    }
    for c in GATES.into_iter().chain(LATER) {
        for r in keys(c, &items) {
            take(&mut items, c, &r, &mut out);
        }
    }
    out
}

fn to_json(bytes: &[u8]) -> Option<Value> {
    locus_umbrae::record_value(bytes)
        .ok()
        .map(|v| locus_umbrae::drisl_to_json(&v))
}

pub async fn move_records(
    State(s): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(p): Json<MoveInput>,
) -> XrpcResult<Json<Value>> {
    let authed = crate::auth::authorization(
        &s,
        &headers,
        crate::auth::FULL,
        &[],
        crate::auth::forbid(crate::auth::OAUTH_UNSUPPORTED),
    )
    .await?;
    let account = crate::auth::account_checked(&s, &authed.did, true).await?;
    let did = account.did.clone();
    let space =
        private_space(&did).map_err(|_| XrpcError::named("SpaceNotFound", "No private space"))?;
    let uri = space.to_string();
    if s.store
        .space(&uri)
        .await?
        .is_none_or(|sp| sp.deleted_at.is_some())
    {
        return Err(XrpcError::named(
            "SpaceNotFound",
            "The account has no private space",
        ));
    }
    let direction = match p.direction.as_str() {
        "private" | "public" => p.direction.as_str(),
        _ => {
            return Err(XrpcError::invalid_request(
                "direction must be private or public",
            ));
        }
    };
    let refused_before: BTreeSet<(String, String)> = s
        .store
        .move_refused(&did, direction)
        .await?
        .into_iter()
        .collect();
    let mut items = HashMap::new();
    let collections = [POST, GATES[0], GATES[1], LATER[0], LATER[1]];
    if direction == "private" {
        for c in collections {
            let mut cursor: Option<String> = None;
            loop {
                let page = s
                    .store
                    .list_records(&did, c, 1000, cursor.as_deref(), false)
                    .await?;
                let n = page.len();
                cursor = page.last().map(|(r, _)| r.clone());
                for (rkey, cid) in page {
                    if let Some(bytes) = s.store.block(&did, &cid).await? {
                        items.insert((c.to_owned(), rkey), (cid, bytes));
                    }
                }
                if n < 1000 {
                    break;
                }
            }
        }
    } else {
        let held = s
            .store
            .list_space_records(&did, &uri, None, None, i64::MAX)
            .await?;
        let decoded: Vec<(SpaceRecordUri, locus_umbrae::umbrae_core::drisl::Value)> = held
            .iter()
            .filter_map(|r| {
                let u = SpaceRecordUri::new(space.clone(), &did, &r.collection, &r.rkey).ok()?;
                Some((u, locus_umbrae::record_value(&r.value).ok()?))
            })
            .collect();
        let maps: Vec<(&SpaceRecordUri, &std::collections::BTreeMap<String, D>)> = decoded
            .iter()
            .filter_map(|(u, v)| match v {
                D::Map(m) => Some((u, m)),
                _ => None,
            })
            .collect();
        let stays = up::stays_private(&space, maps.iter().copied());
        for r in &held {
            let Ok(u) = SpaceRecordUri::new(space.clone(), &did, &r.collection, &r.rkey) else {
                continue;
            };
            if collections.contains(&r.collection.as_str()) && !stays.contains(&u) {
                items.insert(
                    (r.collection.clone(), r.rkey.clone()),
                    (r.cid.clone(), r.value.clone()),
                );
            }
        }
    }
    let order: Vec<Item> = ordered(items)
        .into_iter()
        .filter(|(c, r, _, _)| !refused_before.contains(&(c.clone(), r.clone())))
        .collect();
    let left = order.len().saturating_sub(BATCH);
    let batch: Vec<Item> = order.into_iter().take(BATCH).collect();
    let (moved, refused) = if direction == "private" {
        go_private(&s, &account, &space, batch).await?
    } else {
        go_public(&s, &account, &space, batch).await?
    };
    for (c, r) in &refused {
        s.store.put_move_refused(&did, direction, c, r).await?;
    }
    let refused_uris: Vec<String> = refused
        .iter()
        .map(|(c, r)| {
            if direction == "private" {
                format!("at://{did}/{c}/{r}")
            } else {
                format!("{uri}/{did}/{c}/{r}")
            }
        })
        .collect();
    Ok(Json(json!({
        "moved": moved,
        "done": left == 0,
        "refused": refused_uris,
    })))
}

/// Writes `batch` into the space (one by one where the whole batch is
/// refused), then deletes the public copies of what landed.
async fn go_private(
    s: &Arc<AppState>,
    account: &locus_store::accounts::Account,
    space: &SpaceRef,
    batch: Vec<Item>,
) -> XrpcResult<(usize, Vec<(String, String)>)> {
    let did = account.did.as_str();
    let uri = space.to_string();
    let mut writes = Vec::new();
    let mut landed = Vec::new();
    let mut refused = Vec::new();
    for (c, r, cid, bytes) in &batch {
        let existing = s.store.space_record(did, &uri, c, r).await?;
        if existing.as_ref().is_some_and(|e| e.cid == *cid) {
            landed.push((c.clone(), r.clone()));
            continue;
        }
        let Some(value) = to_json(bytes) else {
            refused.push((c.clone(), r.clone()));
            continue;
        };
        let w = if existing.is_some() {
            SpaceWrite::Update {
                collection: c.clone(),
                rkey: r.clone(),
                value,
            }
        } else {
            SpaceWrite::Create {
                collection: c.clone(),
                rkey: Some(r.clone()),
                value,
            }
        };
        writes.push(((c.clone(), r.clone()), w));
    }
    let all: Vec<SpaceWrite> = writes.iter().map(|(_, w)| w.clone()).collect();
    if !all.is_empty() {
        if apply_space_writes(s, did, space, &all, Some(false))
            .await
            .is_ok()
        {
            landed.extend(writes.iter().map(|(k, _)| k.clone()));
        } else {
            for (k, w) in writes {
                match apply_space_writes(s, did, space, std::slice::from_ref(&w), Some(false)).await
                {
                    Ok(_) => landed.push(k),
                    Err(_) => refused.push(k),
                }
            }
        }
    }
    let deletes: Vec<locus_repo::PreparedWrite> = landed
        .iter()
        .map(|(c, r)| crate::repo::prepared(Action::DeleteIfPresent, c, r, None, None))
        .collect();
    if !deletes.is_empty() {
        match crate::repo::commit(s, account, deletes, None, false).await {
            Ok(_) => {}
            Err(e) if e.message == "no changes" => {}
            Err(e) => return Err(e),
        }
    }
    Ok((landed.len(), refused))
}

/// Writes `batch` to the public repo with the owner's references made
/// public (one by one where the whole batch is refused), then deletes the
/// space copies of what landed.
async fn go_public(
    s: &Arc<AppState>,
    account: &locus_store::accounts::Account,
    space: &SpaceRef,
    batch: Vec<Item>,
) -> XrpcResult<(usize, Vec<(String, String)>)> {
    let did = account.did.as_str();
    let mut prepared = Vec::new();
    let mut refused = Vec::new();
    for (c, r, _, bytes) in &batch {
        let value = match locus_umbrae::record_value(bytes) {
            Ok(D::Map(m)) => up::going_public_value(space, &m),
            _ => None,
        };
        let rec = value
            .map(|m| locus_umbrae::drisl_to_json(&D::Map(m)))
            .and_then(|j| locus_repo::records::parse_json(&j).ok())
            .and_then(|v| {
                locus_repo::records::prepare_record(
                    c,
                    r,
                    v,
                    Some(false),
                    crate::repo::record_limit(s),
                )
                .ok()
            });
        match rec {
            Some(rec) => prepared.push(((c.clone(), r.clone()), rec)),
            None => refused.push((c.clone(), r.clone())),
        }
    }
    let mut landed = Vec::new();
    let writes = |items: &[((String, String), locus_repo::records::PreparedRecord)]| {
        items
            .iter()
            .map(|((c, r), rec)| crate::repo::prepared(Action::Put, c, r, Some(rec), None))
            .collect::<Vec<_>>()
    };
    if !prepared.is_empty() {
        match crate::repo::commit(s, account, writes(&prepared), None, false).await {
            Ok(_) => landed.extend(prepared.iter().map(|(k, _)| k.clone())),
            Err(e) if e.message == "no changes" => {
                landed.extend(prepared.iter().map(|(k, _)| k.clone()));
            }
            Err(_) => {
                for item in prepared {
                    match crate::repo::commit(
                        s,
                        account,
                        writes(std::slice::from_ref(&item)),
                        None,
                        false,
                    )
                    .await
                    {
                        Ok(_) => landed.push(item.0),
                        Err(e) if e.message == "no changes" => landed.push(item.0),
                        Err(_) => refused.push(item.0),
                    }
                }
            }
        }
    }
    let deletes: Vec<SpaceWrite> = landed
        .iter()
        .map(|(c, r)| SpaceWrite::Delete {
            collection: c.clone(),
            rkey: r.clone(),
        })
        .collect();
    if !deletes.is_empty() {
        apply_space_writes(s, did, space, &deletes, Some(false)).await?;
    }
    Ok((landed.len(), refused))
}

pub fn routes() -> axum::Router<Arc<AppState>> {
    axum::Router::new().route(
        "/xrpc/tools.umbrae.private.move",
        axum::routing::post(move_records),
    )
}
