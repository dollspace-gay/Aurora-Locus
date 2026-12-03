//! Reading a community at the Umbrae app: its writers' spaces as the app
//! synced them, decided per viewer by the `umbrae` crate's rules
//! (`can_view_record`, `redact_value`), checked live on every call.
//!
//! A [`View`] holds one community for one viewer: each current writer's
//! community space (its published policy, the community's ref, and every
//! member's role), the records the app holds there, and what the app knows
//! of accounts: whether each is active (an account here by its status;
//! another PDS's account is taken as active) and the hidden blocks it holds
//! (from members' handed-over block spaces).

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;

use axum::body::Body;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::Response;
use locus_store::spaces::Community;
use locus_umbrae::umbrae::access::{self, SpaceState, Tri, ViewContext};
use locus_umbrae::umbrae::app as uapp;
use locus_umbrae::umbrae::labeler;
use locus_umbrae::umbrae_core::drisl;
use locus_umbrae::umbrae_core::policy::MemberAccess;
use locus_umbrae::umbrae_core::{SpaceRecordUri, SpaceRef, Value as D};
use locus_umbrae::umbrae_lexicons::{
    BLOCKS_SKEY, CommunityRef, SPACE_LABEL, SPACE_TYPE, SpaceLabel, validate_space_label,
};
use serde::Deserialize;
use serde_json::{Value, json};

use super::{app, appsync};
use crate::error::{XrpcError, XrpcResult};
use crate::state::AppState;

type Map = BTreeMap<String, D>;

/// The collections `listRecords` serves.
pub(crate) const LISTED: &[&str] = &[
    "tools.umbrae.feed",
    "tools.umbrae.feedGenerator",
    "tools.umbrae.list",
    "tools.umbrae.listitem",
    "tools.umbrae.starterpack",
    "app.bsky.graph.verification",
    "tools.umbrae.listOptOut",
];

/// The secret sealing cursors.
const CURSOR_SECRET: &str = "umbrae/cursor_secret";

/// Every member, at most (one page of the member table).
const MEMBERS_MAX: i64 = 1_000_000;

/// A record the app holds in a community space.
pub(crate) struct Rec {
    pub uri: SpaceRecordUri,
    pub uri_str: String,
    pub cid: String,
    pub value: Map,
    pub first_seen: i64,
}

/// What the app knows of accounts.
pub(crate) struct Ctx {
    active: HashMap<String, bool>,
    hidden: BTreeMap<String, BTreeSet<String>>,
}

impl Ctx {
    /// What the app knows of `accounts`: each one's status if it's here,
    /// and the hidden blocks of each whose block space it holds.
    pub async fn load(s: &AppState, accounts: &BTreeSet<String>) -> XrpcResult<Self> {
        let mut active = HashMap::new();
        let mut hidden = BTreeMap::new();
        for did in accounts {
            if let Some(a) = s.store.account_by_did(did).await? {
                active.insert(
                    did.clone(),
                    a.status == locus_store::accounts::Status::Active,
                );
            }
            let Ok(blocks) = SpaceRef::new(did, SPACE_TYPE, BLOCKS_SKEY) else {
                continue;
            };
            let held = s
                .store
                .synced_records(&blocks.to_string(), Some(did))
                .await?;
            if held.is_empty() {
                continue;
            }
            let entries: Vec<(SpaceRecordUri, Map)> = held
                .iter()
                .filter_map(|r| {
                    let uri = SpaceRecordUri::new(blocks.clone(), &r.repo, &r.collection, &r.rkey)
                        .ok()?;
                    Some((uri, decode(&r.value)?))
                })
                .collect();
            hidden.insert(
                did.clone(),
                access::hidden_blocks(&blocks, entries.iter().map(|(u, m)| (u, m))),
            );
        }
        Ok(Self { active, hidden })
    }
}

impl Ctx {
    /// Whether `owner` hidden-blocks `did`, by the block space it handed
    /// over.
    pub fn hides(&self, owner: &str, did: &str) -> bool {
        self.hidden.get(owner).is_some_and(|s| s.contains(did))
    }
}

impl ViewContext for Ctx {
    fn is_active(&self, did: &str) -> Tri {
        match self.active.get(did) {
            Some(true) | None => Tri::Yes,
            Some(false) => Tri::No,
        }
    }

    fn blocked(&self, a: &str, b: &str) -> Tri {
        let blocks = |owner: &str, subject: &str| {
            self.hidden.get(owner).is_some_and(|s| s.contains(subject))
        };
        if blocks(a, b) || blocks(b, a) {
            Tri::Yes
        } else {
            Tri::No
        }
    }
}

/// One community, for one viewer.
pub(crate) struct View {
    pub cref: CommunityRef,
    /// The viewer's role, if a member.
    pub role: Option<locus_umbrae::umbrae::community::Role>,
    pub viewer: String,
    pub states: HashMap<SpaceRef, SpaceState>,
    pub records: Vec<Rec>,
    /// Posts' derived roots as last kept, held or not.
    pub kept_roots: HashMap<String, String>,
    /// The community spaces' key.
    pub skey: String,
    pub ctx: Ctx,
    /// The in-space labels in effect.
    pub labels: Vec<(SpaceRecordUri, SpaceLabel)>,
    /// The labelers whose labels the app applies for everyone: the
    /// community's named labeler.
    pub trusted: BTreeSet<String>,
    /// What the app knows of the postgates of public posts quoted here,
    /// by their URI: read from the author's repo where it's an account
    /// here; unknown (taken as detached) otherwise.
    pub public_postgates: HashMap<String, uapp::PublicPostgate>,
}

pub(crate) fn decode(bytes: &[u8]) -> Option<Map> {
    match drisl::decode(bytes).ok()? {
        D::Map(m) => Some(m),
        _ => None,
    }
}

impl View {
    pub async fn load(s: &AppState, community: &Community, viewer: &str) -> XrpcResult<Self> {
        let cref = CommunityRef::new(&app::service_ref(s), &community.key)
            .map_err(|_| XrpcError::hidden(&"a bad community key"))?;
        let members = s
            .store
            .community_standings(&community.key, "member", None, MEMBERS_MAX)
            .await?;
        let access_of = |role: &str| MemberAccess {
            read: true,
            write: role == "writer",
        };
        let mut states = HashMap::new();
        let mut records = Vec::new();
        let mut accounts: BTreeSet<String> = BTreeSet::from([viewer.to_owned()]);
        for (did, _) in members.iter().filter(|(_, st)| st.role == "writer") {
            let Ok(space) = SpaceRef::new(did, SPACE_TYPE, &community.skey) else {
                continue;
            };
            let uri = space.to_string();
            match s.store.synced_space(&uri).await? {
                Some(row) if !row.unserved => {}
                _ => continue,
            }
            let held = s.store.synced_records(&uri, None).await?;
            let decoded: Vec<(locus_store::spaces::SyncedRecord, Map)> = held
                .into_iter()
                .filter(|r| r.valid)
                .filter_map(|r| decode(&r.value).map(|m| (r, m)))
                .collect();
            let mut state = SpaceState::from_authority_records(
                space.clone(),
                decoded
                    .iter()
                    .filter(|(r, _)| r.repo == *did)
                    .map(|(r, m)| (r.collection.as_str(), r.rkey.as_str(), m)),
            );
            state.community = Some(cref.clone());
            for (m, mst) in &members {
                state.members.insert(m, access_of(&mst.role));
            }
            if let Some(l) = &community.labeler {
                state.label_writers.insert(l.clone());
            }
            for (r, m) in decoded {
                let Ok(rec_uri) =
                    SpaceRecordUri::new(space.clone(), &r.repo, &r.collection, &r.rkey)
                else {
                    continue;
                };
                accounts.insert(r.repo.clone());
                records.push(Rec {
                    uri_str: rec_uri.to_string(),
                    uri: rec_uri,
                    cid: r.cid,
                    value: m,
                    first_seen: r.first_seen,
                });
            }
            accounts.insert(did.clone());
            states.insert(space, state);
        }
        // In-space labels: the authority's and the community labeler's
        // `!takedown` hide records; the labeler's others are served.
        let mut labels = Vec::new();
        for r in records.iter().filter(|r| r.uri.collection() == SPACE_LABEL) {
            if let Ok(l) = validate_space_label(&r.uri, &r.value) {
                labels.push((r.uri.clone(), l));
            }
        }
        let now = locus_core::time::now_ms();
        let current: Vec<(SpaceRecordUri, SpaceLabel)> =
            labeler::current_space_labels(labels.iter().map(|(u, l)| (u, l)), now)
                .into_iter()
                .map(|(u, l)| (u.clone(), l.clone()))
                .collect();
        for (space, state) in &mut states {
            labeler::apply_takedowns(
                state,
                current
                    .iter()
                    .filter(|(u, _)| u.space() == space)
                    .map(|(u, l)| (u, l)),
            );
        }
        let ctx = Ctx::load(s, &accounts).await?;
        let mut public_postgates = HashMap::new();
        for r in &records {
            let Ok(Some(locus_umbrae::umbrae_lexicons::Record::Post(p))) =
                locus_umbrae::umbrae_lexicons::validate_record(&r.uri, &r.value)
            else {
                continue;
            };
            let Some(locus_umbrae::umbrae_lexicons::Target::Public(q)) =
                p.quote.as_ref().map(|q| &q.target)
            else {
                continue;
            };
            if q.collection != "app.bsky.feed.post" {
                continue;
            }
            if let std::collections::hash_map::Entry::Vacant(e) =
                public_postgates.entry(q.to_string())
            {
                e.insert(public_postgate(s, &q.did, &q.rkey).await?);
            }
        }
        let role = members.iter().find(|(d, _)| d == viewer).map(|(_, st)| {
            if st.role == "writer" {
                locus_umbrae::umbrae::community::Role::Writer
            } else {
                locus_umbrae::umbrae::community::Role::Reader
            }
        });
        let kept_roots = s
            .store
            .kept_roots(&community.skey)
            .await?
            .into_iter()
            .collect();
        Ok(Self {
            public_postgates,
            labels: current,
            trusted: community.labeler.iter().cloned().collect(),
            skey: community.skey.clone(),
            kept_roots,
            cref,
            role,
            viewer: viewer.to_owned(),
            states,
            records,
            ctx,
        })
    }

    /// Whether the viewer may see the record at `uri` now. One the app
    /// doesn't hold can't be followed.
    pub fn visible(&self, uri: &SpaceRecordUri) -> bool {
        self.states
            .get(uri.space())
            .is_some_and(|st| access::can_view_record(Some(&self.viewer), uri, st, &self.ctx))
    }

    /// A record's value as this viewer is served it: every reference it
    /// can't follow removed. `None` when a required reference goes.
    pub fn served(&self, rec: &Rec, derived_root: Option<&str>) -> Option<Value> {
        let m = uapp::redact_value(&rec.value, derived_root, |u| self.visible(u))?;
        Some(locus_umbrae::drisl_to_json(&D::Map(m)))
    }

    pub fn position(rec: &Rec) -> uapp::Position {
        let created = match rec.value.get("createdAt") {
            Some(D::Text(t)) => t.as_str(),
            _ => "",
        };
        uapp::Position::of(created, rec.first_seen, &rec.uri_str)
    }
}

/// A public post's postgate, as `PublicPostgate`: read from its author's
/// repo here; unknown for an account elsewhere.
async fn public_postgate(s: &AppState, did: &str, rkey: &str) -> XrpcResult<uapp::PublicPostgate> {
    if s.store.account_by_did(did).await?.is_none() {
        // Elsewhere: only what the app has already read, on its own
        // schedule. A post it hasn't read yet is noted for the refresh job
        // and is unknown (detached) meanwhile, so no fetch lines up with a
        // hidden quote or read.
        let uri = format!("at://{did}/app.bsky.feed.post/{rkey}");
        return Ok(match s.store.public_postgate(&uri).await?.as_deref() {
            Some("none") => uapp::PublicPostgate::None,
            Some("disabled") => uapp::PublicPostgate::Disabled,
            Some(_) => uapp::PublicPostgate::Unknown,
            None => {
                let delay = 300_000 + (rand::random::<u64>() % 3_300_000) as i64;
                s.store
                    .want_public_postgate(&uri, did, rkey, locus_core::time::now_ms() + delay)
                    .await?;
                uapp::PublicPostgate::Unknown
            }
        });
    }
    let Some((cid, _)) = s
        .store
        .record_entry(did, "app.bsky.feed.postgate", rkey)
        .await?
    else {
        return Ok(uapp::PublicPostgate::None);
    };
    let Some(bytes) = s.store.block(did, &cid).await? else {
        return Ok(uapp::PublicPostgate::Unknown);
    };
    let disabled = match locus_umbrae::record_value(&bytes) {
        Ok(D::Map(m)) => {
            matches!(m.get("embeddingRules"), Some(D::Array(rules)) if rules.iter().any(|r| {
                matches!(r, D::Map(r) if matches!(r.get("$type"), Some(D::Text(t)) if t == "app.bsky.feed.postgate#disableRule"))
            }))
        }
        _ => return Ok(uapp::PublicPostgate::Unknown),
    };
    Ok(if disabled {
        uapp::PublicPostgate::Disabled
    } else {
        uapp::PublicPostgate::None
    })
}

/// A postgate's rules: whether they turn quoting off.
fn disables(value: &D) -> bool {
    matches!(value, D::Map(m) if matches!(m.get("embeddingRules"), Some(D::Array(rules)) if rules.iter().any(|r| {
        matches!(r, D::Map(r) if matches!(r.get("$type"), Some(D::Text(t)) if t == "app.bsky.feed.postgate#disableRule"))
    })))
}

/// The postgate of a public post by an account elsewhere, read from its
/// PDS (`com.atproto.repo.getRecord`): none where the PDS says there's no
/// such record, unknown where it can't be read.
async fn remote_postgate(s: &AppState, did: &str, rkey: &str) -> uapp::PublicPostgate {
    remote_postgate_read(s, did, rkey).await
}

/// One pass of the postgate refresh: reads the postgates that are due
/// from their authors' PDSes, and schedules the next read about six hours
/// on, jittered. Returns how many it read.
pub(crate) async fn refresh_public_postgates(s: &AppState) -> usize {
    let now = locus_core::time::now_ms();
    let Ok(due) = s.store.due_public_postgates(now, 20).await else {
        return 0;
    };
    let n = due.len();
    for (uri, did, rkey) in due {
        let state = match remote_postgate(s, &did, &rkey).await {
            uapp::PublicPostgate::None => "none",
            uapp::PublicPostgate::Disabled => "disabled",
            _ => "unknown",
        };
        let next = now + 6 * 3_600_000 + (rand::random::<u64>() % 3_600_000) as i64;
        let _ = s.store.set_public_postgate(&uri, state, next).await;
    }
    n
}

async fn remote_postgate_read(s: &AppState, did: &str, rkey: &str) -> uapp::PublicPostgate {
    let Ok(Some(doc)) = s.resolve_did_doc(did, false).await else {
        return uapp::PublicPostgate::Unknown;
    };
    let Some(pds) = proto_blue_common::get_pds_endpoint(&doc) else {
        return uapp::PublicPostgate::Unknown;
    };
    let Ok(client) = crate::pipethrough::client(s, true) else {
        return uapp::PublicPostgate::Unknown;
    };
    let res = client
        .get(format!(
            "{}/xrpc/com.atproto.repo.getRecord",
            pds.trim_end_matches('/')
        ))
        .query(&[
            ("repo", did),
            ("collection", "app.bsky.feed.postgate"),
            ("rkey", rkey),
        ])
        .timeout(std::time::Duration::from_secs(10))
        .send()
        .await;
    let Ok(res) = res else {
        return uapp::PublicPostgate::Unknown;
    };
    let status = res.status();
    let Ok(v) = res.json::<Value>().await else {
        return uapp::PublicPostgate::Unknown;
    };
    if status.is_success() {
        if disables(&locus_umbrae::drisl_from_json(&v["value"])) {
            uapp::PublicPostgate::Disabled
        } else {
            uapp::PublicPostgate::None
        }
    } else if v["error"] == "RecordNotFound" {
        uapp::PublicPostgate::None
    } else {
        uapp::PublicPostgate::Unknown
    }
}

/// The community `key` names, as `caller` may read it: missing, or
/// unlisted to a non-member, is `CommunityNotFound`; listed to a
/// non-member, `NotAllowed`.
pub(crate) async fn readable(s: &AppState, key: &str, caller: &str) -> XrpcResult<Community> {
    let not_found = || XrpcError::named("CommunityNotFound", "Community not found");
    if CommunityRef::new(&app::service_ref(s), key).is_err() {
        return Err(XrpcError::invalid_request("invalid community key"));
    }
    let c = s.store.community(key).await?.ok_or_else(not_found)?;
    if s.store.community_member(key, caller).await?.is_some() {
        return Ok(c);
    }
    if c.listed {
        Err(XrpcError::new(
            StatusCode::FORBIDDEN,
            "NotAllowed",
            "Only the community's members may read it",
        ))
    } else {
        Err(not_found())
    }
}

/// The app's cursor secret, made on first use.
pub(crate) async fn cursor_secret(s: &AppState) -> XrpcResult<Vec<u8>> {
    if let Some(b) = s.store.get_secret(CURSOR_SECRET, &s.master_key).await? {
        return Ok(b.to_vec());
    }
    let mut tx = s.store.begin().await?;
    tx.put_secret_if_absent(CURSOR_SECRET, &rand::random::<[u8; 32]>(), &s.master_key)
        .await?;
    tx.commit().await?;
    Ok(s.store
        .get_secret(CURSOR_SECRET, &s.master_key)
        .await?
        .ok_or_else(|| XrpcError::hidden(&"the cursor secret vanished"))?
        .to_vec())
}

#[derive(Deserialize)]
pub(crate) struct ListRecordsParams {
    key: String,
    collection: String,
    actor: Option<String>,
    limit: Option<i64>,
    cursor: Option<String>,
}

const LIST_RECORDS: &str = "tools.umbrae.community.listRecords";

pub(crate) async fn list_records(
    s: &AppState,
    caller: &str,
    p: ListRecordsParams,
) -> XrpcResult<Value> {
    let limit = uapp::page_limit(p.limit)
        .ok_or_else(|| XrpcError::invalid_request("limit must be 1 to 100"))?;
    let secret = cursor_secret(s).await?;
    let after = match &p.cursor {
        Some(c) => Some(
            uapp::open_cursor(&secret, caller, LIST_RECORDS, c)
                .ok_or_else(|| XrpcError::invalid_request("malformed cursor"))?,
        ),
        None => None,
    };
    let c = readable(s, &p.key, caller).await?;
    if !LISTED.contains(&p.collection.as_str()) {
        return Ok(json!({"records": []}));
    }
    let view = View::load(s, &c, caller).await?;
    let mut candidates: Vec<(uapp::Position, &Rec)> = view
        .records
        .iter()
        .filter(|r| r.uri.collection() == p.collection)
        .filter(|r| p.actor.as_deref().is_none_or(|a| r.uri.author() == a))
        .map(|r| (View::position(r), r))
        .collect();
    candidates.sort_by(|a, b| b.0.cmp(&a.0));
    let page = uapp::fill_page(
        candidates
            .into_iter()
            .filter(|(pos, _)| after.as_ref().is_none_or(|c| pos.is_after(c)))
            .map(|(pos, r)| {
                let item = view.visible(&r.uri).then(|| view.served(r, None)).flatten().map(
                    |value| json!({"uri": r.uri_str, "cid": r.cid, "author": r.uri.author(), "value": value}),
                );
                (pos, item)
            }),
        limit,
        usize::MAX,
    );
    let mut out = json!({ "records": page.items });
    if let Some(next) = page.cursor
        && let Some(c) = uapp::cursor_string(&secret, caller, LIST_RECORDS, &next)
    {
        out["cursor"] = json!(c);
    }
    Ok(out)
}

#[derive(Deserialize)]
pub(crate) struct GetBlobParams {
    actor: String,
    cid: String,
}

/// Whether a value refers to the blob `cid` anywhere in it.
fn refers_to(v: &D, cid: &str) -> bool {
    match v {
        D::Link(c) => c.to_string() == cid,
        D::Map(m) => m.values().any(|v| refers_to(v, cid)),
        D::Array(a) => a.iter().any(|v| refers_to(v, cid)),
        _ => false,
    }
}

/// A blob a community record the viewer may see refers to, fetched from
/// its holder's host with the app's credential for that space.
pub(crate) async fn get_blob(
    s: &Arc<AppState>,
    caller: &str,
    p: GetBlobParams,
) -> XrpcResult<Response> {
    let not_found = || XrpcError::named("BlobNotFound", "Blob not found");
    let mut after = None;
    loop {
        let page = s
            .store
            .member_communities(caller, after.as_deref(), 50)
            .await?;
        for (c, _) in &page {
            let view = View::load(s, c, caller).await?;
            let found = view.records.iter().find(|r| {
                r.uri.author() == p.actor
                    && refers_to(&D::Map(r.value.clone()), &p.cid)
                    && view.visible(&r.uri)
            });
            if let Some(r) = found {
                return fetch_blob(s, r.uri.space(), &p.actor, &p.cid)
                    .await
                    .ok_or_else(not_found);
            }
        }
        if page.len() < 50 {
            return Err(not_found());
        }
        after = page.last().map(|(c, _)| c.key.clone());
    }
}

pub(crate) async fn fetch_blob(
    s: &Arc<AppState>,
    space: &SpaceRef,
    actor: &str,
    cid: &str,
) -> Option<Response> {
    use locus_umbrae::umbrae_sync::{Directory as _, Method, Request, Transport as _};
    let cred = appsync::held_credential(s, &space.to_string()).await?;
    let host = appsync::Dir(s).resolve(actor, false).await.ok()?;
    let r = appsync::Net::new(s)
        .send(Request {
            method: Method::Get,
            base: host.pds,
            nsid: "com.atproto.space.getBlob",
            query: vec![
                ("space", space.to_string()),
                ("repo", actor.to_owned()),
                ("cid", cid.to_owned()),
            ],
            headers: cred.headers(actor),
            body: None,
        })
        .await
        .ok()?;
    if r.status != 200 {
        return None;
    }
    let mime = r
        .header("content-type")
        .unwrap_or("application/octet-stream")
        .to_owned();
    let mut res = Response::new(Body::from(r.body));
    let h = res.headers_mut();
    h.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_str(&mime)
            .unwrap_or_else(|_| HeaderValue::from_static("application/octet-stream")),
    );
    h.insert(
        "x-content-type-options",
        HeaderValue::from_static("nosniff"),
    );
    h.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static("default-src 'none'; sandbox"),
    );
    Some(res)
}
