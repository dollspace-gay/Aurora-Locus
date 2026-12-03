//! Private accounts at the Umbrae app (`tools.umbrae.private.*`): an
//! account registers its private space here, the app syncs it on its own
//! attestation (the rules and the owner's approvals), keeps follow
//! requests and unfollows, and decides who passes the rules with the
//! `umbrae` crate (`can_view_private`).
//!
//! The rules' inputs: approvals from the synced space (after unfollows);
//! public follows and blocks, both ways, from the AppView's
//! `app.bsky.graph.getRelationships`; hidden blocks from block spaces
//! handed to the app; account status for accounts here. `#list` admits
//! nobody (the app doesn't read list membership), and an input the app
//! can't get grants nothing.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;

use locus_umbrae::umbrae::access::{Tri, ViewContext};
use locus_umbrae::umbrae::private::{
    self as up, PrivateInputs, Unfollowed, approved_followers_since, departed_approvals,
};
use locus_umbrae::umbrae::space::{check_private_policy, private_space};
use locus_umbrae::umbrae_core::{SpaceRecordUri, SpaceRef, Value as D};
use locus_umbrae::umbrae_lexicons::{
    PRIVATE_RULES, PrivateRecord, PublicUri, Rules, SELF_RKEY, validate_private_record,
};
use serde::Deserialize;
use serde_json::{Value, json};

use super::community_read::{Ctx, decode};
use super::{app, appsync};
use crate::error::{XrpcError, XrpcResult};
use crate::state::AppState;

type Map = BTreeMap<String, D>;

/// What the app holds of a private account.
pub(crate) struct Owner {
    pub did: String,
    pub space: SpaceRef,
    /// The rules record; `Some(default)` (the owner alone) when it fails
    /// validation, `None` when there's none.
    pub rules: Option<Rules>,
    /// The records held in the space: (uri, value, first seen ms).
    pub records: Vec<(SpaceRecordUri, Map, i64)>,
    unfollows: BTreeMap<(String, String), Unfollowed>,
    /// Whether the app holds a current copy of the space.
    pub current: bool,
}

impl Owner {
    fn approved(&self) -> BTreeSet<String> {
        approved_followers_since(
            &self.space,
            self.records
                .iter()
                .map(|(u, m, seen)| (u, m, u64::try_from(*seen).ok())),
            &self.unfollows,
        )
    }

    fn departures(&self) -> BTreeMap<String, Vec<String>> {
        departed_approvals(
            &self.space,
            self.records
                .iter()
                .map(|(u, m, seen)| (u, m, u64::try_from(*seen).ok())),
            &self.unfollows,
        )
    }
}

/// The private account `did` as the app holds it, if it's registered here.
pub(crate) async fn owner(s: &AppState, did: &str) -> XrpcResult<Option<Owner>> {
    if !s.store.umbrae_private_registered(did).await? {
        return Ok(None);
    }
    let Ok(space) = private_space(did) else {
        return Ok(None);
    };
    let uri = space.to_string();
    let current = s
        .store
        .synced_space(&uri)
        .await?
        .is_some_and(|r| r.synced_at.is_some() && !r.unserved);
    let mut records = Vec::new();
    if current {
        for r in s.store.synced_records(&uri, None).await? {
            let (Some(m), Ok(u)) = (
                decode(&r.value),
                SpaceRecordUri::new(space.clone(), &r.repo, &r.collection, &r.rkey),
            ) else {
                continue;
            };
            records.push((u, m, r.first_seen));
        }
    }
    let rules = records
        .iter()
        .find(|(u, _, _)| {
            u.collection() == PRIVATE_RULES && u.rkey() == SELF_RKEY && u.author() == did
        })
        .map(|(u, m, _)| match validate_private_record(u, m) {
            Ok(Some(PrivateRecord::Rules(r))) => r,
            _ => Rules::default(),
        });
    let unfollows = s
        .store
        .unfollows(did)
        .await?
        .into_iter()
        .map(|(acct, state, at)| {
            let u = if state == "requested" {
                Unfollowed::Requested(u64::try_from(at).unwrap_or(0))
            } else {
                Unfollowed::Standing
            };
            ((did.to_owned(), acct), u)
        })
        .collect();
    Ok(Some(Owner {
        did: did.to_owned(),
        space,
        rules,
        records,
        unfollows,
        current,
    }))
}

/// Public follows and blocks between an owner and others, from the
/// AppView.
#[derive(Default)]
struct Graph {
    follows: HashMap<(String, String), Tri>,
    blocks: HashMap<(String, String), Tri>,
    list_blocks: HashMap<(String, String), Tri>,
}

async fn graph(s: &AppState, owner: &str, others: &[String]) -> Graph {
    let mut g = Graph::default();
    let others: Vec<&String> = others.iter().filter(|o| o.as_str() != owner).collect();
    let Some((base, _)) = crate::pipethrough::appview(s) else {
        return g;
    };
    let Ok(client) = crate::pipethrough::client(s, false) else {
        return g;
    };
    // getRelationships takes at most 30 others.
    for chunk in others.chunks(30) {
        let mut query = vec![("actor", owner.to_owned())];
        query.extend(chunk.iter().map(|o| ("others", (*o).clone())));
        let res = client
            .get(format!(
                "{}/xrpc/app.bsky.graph.getRelationships",
                base.trim_end_matches('/')
            ))
            .query(&query)
            .timeout(std::time::Duration::from_secs(10))
            .send()
            .await;
        let Ok(res) = res else { continue };
        if !res.status().is_success() {
            continue;
        }
        let Ok(v) = res.json::<Value>().await else {
            continue;
        };
        for r in v["relationships"].as_array().into_iter().flatten() {
            let Some(did) = r["did"].as_str() else {
                continue;
            };
            if r.get("notFound").is_some_and(|n| n == true) {
                continue;
            }
            let has = |k: &str| {
                if r.get(k).is_some_and(Value::is_string) {
                    Tri::Yes
                } else {
                    Tri::No
                }
            };
            let either = |a: Tri, b: Tri| {
                if a == Tri::Yes || b == Tri::Yes {
                    Tri::Yes
                } else {
                    Tri::No
                }
            };
            let (o, d) = (owner.to_owned(), did.to_owned());
            g.follows.insert((o.clone(), d.clone()), has("following"));
            g.follows.insert((d.clone(), o.clone()), has("followedBy"));
            // Who blocks whom: (blocker, blocked).
            g.blocks.insert((o.clone(), d.clone()), has("blocking"));
            g.blocks.insert((d.clone(), o.clone()), has("blockedBy"));
            let listed = either(has("blockingByList"), has("blockedByList"));
            g.list_blocks.insert((o.clone(), d.clone()), listed);
            g.list_blocks.insert((d, o), listed);
        }
    }
    g
}

/// Everything the rules need for one owner and the accounts asked about.
pub(crate) struct Inputs {
    owner: String,
    approved: BTreeSet<String>,
    current: bool,
    graph: Graph,
    ctx: Ctx,
}

impl Inputs {
    pub async fn load(s: &AppState, o: &Owner, others: &[String]) -> XrpcResult<Self> {
        let mut accounts: BTreeSet<String> = others.iter().cloned().collect();
        accounts.insert(o.did.clone());
        let ctx = Ctx::load(s, &accounts).await?;
        Ok(Self {
            owner: o.did.clone(),
            approved: o.approved(),
            current: o.current,
            graph: graph(s, &o.did, others).await,
            ctx,
        })
    }

    /// Whether the owner hidden-blocks `did`.
    fn hidden_blocks(&self, did: &str) -> bool {
        self.ctx.hides(&self.owner, did)
    }
}

impl PrivateInputs for Inputs {
    fn approved_follower(&self, owner: &str, viewer: &str) -> Tri {
        if owner != self.owner || !self.current {
            Tri::Unknown
        } else if self.approved.contains(viewer) {
            Tri::Yes
        } else {
            Tri::No
        }
    }

    fn follows(&self, a: &str, b: &str) -> Tri {
        self.graph
            .follows
            .get(&(a.to_owned(), b.to_owned()))
            .copied()
            .unwrap_or(Tri::Unknown)
    }

    fn on_list(&self, _: &PublicUri, _: &str) -> Tri {
        Tri::Unknown
    }

    fn list_blocked(&self, a: &str, b: &str) -> Tri {
        if a == b {
            return Tri::No;
        }
        self.graph
            .list_blocks
            .get(&(a.to_owned(), b.to_owned()))
            .copied()
            .unwrap_or(Tri::Unknown)
    }
}

impl ViewContext for Inputs {
    fn is_active(&self, did: &str) -> Tri {
        self.ctx.is_active(did)
    }

    /// Either way: hidden blocks the app holds, and public blocks from the
    /// AppView.
    fn blocked(&self, a: &str, b: &str) -> Tri {
        if a == b {
            return Tri::No;
        }
        if self.ctx.blocked(a, b) == Tri::Yes {
            return Tri::Yes;
        }
        let way = |x: &str, y: &str| {
            self.graph
                .blocks
                .get(&(x.to_owned(), y.to_owned()))
                .copied()
                .unwrap_or(Tri::Unknown)
        };
        match (way(a, b), way(b, a)) {
            (Tri::Yes, _) | (_, Tri::Yes) => Tri::Yes,
            (Tri::No, Tri::No) => Tri::No,
            _ => Tri::Unknown,
        }
    }
}

/// Whether `viewer` passes `o`'s rules now.
pub(crate) fn allowed(o: &Owner, viewer: &str, i: &Inputs) -> bool {
    up::can_view_private(Some(viewer), &o.did, o.rules.as_ref(), i, i)
}

fn following(o: &Owner, viewer: &str, i: &Inputs) -> bool {
    up::private_following(Some(viewer), &o.did, o.rules.as_ref(), i, i)
}

fn account_not_found() -> XrpcError {
    XrpcError::named("AccountNotFound", "Account not found")
}

fn valid_did(did: &str) -> XrpcResult<()> {
    if locus_umbrae::umbrae_core::uri::is_valid_did(did) {
        Ok(())
    } else {
        Err(XrpcError::invalid_request("invalid did"))
    }
}

/// A requester whose approval now counts: its request goes, and it's
/// told.
async fn settle_requests(s: &AppState, o: &Owner) -> XrpcResult<()> {
    if !o.current {
        return Ok(());
    }
    let approved = o.approved();
    let now = locus_core::time::now_ms();
    for (did, _) in s.store.follow_requests(&o.did).await? {
        if approved.contains(&did) {
            s.store.approve_follow_request(&o.did, &did, now).await?;
        }
    }
    Ok(())
}

/// `getAccess`' answer for `caller` on `o`.
async fn access(s: &AppState, o: &Owner, caller: &str) -> XrpcResult<Value> {
    if caller == o.did {
        return Ok(json!({"state": "owner", "following": false}));
    }
    settle_requests(s, o).await?;
    let i = Inputs::load(s, o, &[caller.to_owned()]).await?;
    let state = if i.hidden_blocks(caller) {
        "blocked"
    } else if allowed(o, caller, &i) {
        "allowed"
    } else if s.store.follow_request(&o.did, caller).await?.is_some() {
        "requested"
    } else {
        "none"
    };
    let following = state == "allowed" && following(o, caller, &i);
    Ok(json!({"state": state, "following": following}))
}

// ---------------------------------------------------------------- methods

/// `register`: the owner's private space, with a published policy naming
/// this app, is synced now on the app's attestation.
pub(crate) async fn register(s: &Arc<AppState>, caller: &str) -> XrpcResult<Value> {
    let space_not_found = || XrpcError::named("SpaceNotFound", "Space not found");
    let space = private_space(caller).map_err(|_| space_not_found())?;
    let was = s.store.umbrae_private_registered(caller).await?;
    // Registered first: the host asks this app while it syncs.
    s.store.register_umbrae_private(caller).await?;
    let synced = appsync::start(s, &space).await.is_ok();
    let sound = synced
        && appsync::published_policy(s, &space)
            .await
            .is_some_and(|p| check_private_policy(&space, &app::service_ref(s), &p).is_ok());
    if !sound {
        if !was {
            s.store.unregister_umbrae_private(caller).await?;
        }
        appsync::stop(s, &space.to_string()).await;
        return Err(space_not_found());
    }
    Ok(json!({}))
}

pub(crate) async fn unregister(s: &AppState, caller: &str) -> XrpcResult<Value> {
    s.store.unregister_umbrae_private(caller).await?;
    if let Ok(space) = private_space(caller) {
        appsync::stop(s, &space.to_string()).await;
    }
    super::handoff::after_departure(s, caller).await?;
    Ok(json!({}))
}

#[derive(Deserialize)]
pub(crate) struct ActorParam {
    actor: String,
}

pub(crate) async fn get_access(s: &AppState, caller: &str, p: ActorParam) -> XrpcResult<Value> {
    valid_did(&p.actor)?;
    let o = owner(s, &p.actor).await?.ok_or_else(account_not_found)?;
    access(s, &o, caller).await
}

pub(crate) async fn request_follow(s: &AppState, caller: &str, p: ActorParam) -> XrpcResult<Value> {
    valid_did(&p.actor)?;
    let o = owner(s, &p.actor).await?.ok_or_else(account_not_found)?;
    if caller == o.did {
        return Err(XrpcError::invalid_request(
            "an account doesn't follow itself",
        ));
    }
    let i = Inputs::load(s, &o, &[caller.to_owned()]).await?;
    if i.hidden_blocks(caller) {
        return Err(XrpcError::named("BlockedByActor", "The account blocks you"));
    }
    if ViewContext::blocked(&i, &o.did, caller) == Tri::Yes && !i.hidden_blocks(caller) {
        return Err(XrpcError::named(
            "NotAllowed",
            "A block stands between you and this account",
        ));
    }
    if following(&o, caller, &i) {
        return Ok(json!({"state": "allowed", "following": true}));
    }
    s.store
        .put_follow_request(&o.did, caller, locus_core::time::now_ms())
        .await?;
    let state = if allowed(&o, caller, &i) {
        "allowed"
    } else {
        "requested"
    };
    Ok(json!({"state": state, "following": false}))
}

pub(crate) async fn withdraw_request(
    s: &AppState,
    caller: &str,
    p: ActorParam,
) -> XrpcResult<Value> {
    valid_did(&p.actor)?;
    let o = owner(s, &p.actor).await?.ok_or_else(account_not_found)?;
    s.store.drop_follow_request(&o.did, caller, true).await?;
    Ok(json!({}))
}

pub(crate) async fn unfollow(s: &AppState, caller: &str, p: ActorParam) -> XrpcResult<Value> {
    valid_did(&p.actor)?;
    s.store
        .umbrae_private_registered(&p.actor)
        .await?
        .then_some(())
        .ok_or_else(account_not_found)?;
    if caller != p.actor {
        s.store
            .put_unfollow(&p.actor, caller, locus_core::time::now_ms())
            .await?;
    }
    let o = owner(s, &p.actor).await?.ok_or_else(account_not_found)?;
    let mut out = access(s, &o, caller).await?;
    out["following"] = json!(false);
    Ok(out)
}

#[derive(Deserialize)]
pub(crate) struct ListRequestsParams {
    limit: Option<i64>,
    cursor: Option<String>,
}

pub(crate) async fn list_requests(
    s: &AppState,
    caller: &str,
    p: ListRequestsParams,
) -> XrpcResult<Value> {
    let limit = locus_umbrae::umbrae::app::page_limit(p.limit)
        .ok_or_else(|| XrpcError::invalid_request("limit must be 1 to 100"))?;
    let after: Option<(i64, String)> = match &p.cursor {
        Some(c) => {
            let (at, did) = c
                .split_once('|')
                .and_then(|(a, d)| Some((a.parse().ok()?, d.to_owned())))
                .ok_or_else(|| XrpcError::invalid_request("malformed cursor"))?;
            Some((at, did))
        }
        None => None,
    };
    let o = owner(s, caller).await?.ok_or_else(account_not_found)?;
    settle_requests(s, &o).await?;
    let pending = s.store.follow_requests(caller).await?;
    let others: Vec<String> = pending.iter().map(|(d, _)| d.clone()).collect();
    let i = Inputs::load(s, &o, &others).await?;
    let mut requests = Vec::new();
    let mut last = None;
    for (did, at) in pending {
        if after.as_ref().is_some_and(|(a, d)| (at, &did) <= (*a, d)) || i.hidden_blocks(&did) {
            continue;
        }
        if requests.len() == limit {
            break;
        }
        let mut r = json!({"did": did, "createdAt": locus_core::time::iso8601(at)});
        if let Some(a) = s.store.account_by_did(&did).await? {
            r["handle"] = json!(a.handle);
        }
        requests.push(r);
        last = Some(format!("{at}|{did}"));
    }
    let mut out = json!({ "requests": requests });
    if requests_full(&out, limit)
        && let Some(c) = last
    {
        out["cursor"] = json!(c);
    }
    if p.cursor.is_none() {
        let departures: Vec<Value> = o
            .departures()
            .into_iter()
            .take(limit)
            .map(|(did, approvals)| json!({"did": did, "approvals": approvals}))
            .collect();
        out["departures"] = json!(departures);
    }
    Ok(out)
}

fn requests_full(out: &Value, limit: usize) -> bool {
    out["requests"].as_array().is_some_and(|r| r.len() == limit)
}

pub(crate) async fn get_admitting(
    s: &AppState,
    caller: &str,
    uri: &axum::http::Uri,
) -> XrpcResult<Value> {
    let actors: Vec<String> = url::form_urlencoded::parse(uri.query().unwrap_or("").as_bytes())
        .filter(|(k, _)| k == "actors")
        .map(|(_, v)| v.into_owned())
        .collect();
    if actors.is_empty() || actors.len() > 100 {
        return Err(XrpcError::invalid_request("1 to 100 actors"));
    }
    let mut seen = BTreeSet::new();
    let mut admitting = Vec::new();
    for a in actors {
        if !seen.insert(a.clone()) {
            continue;
        }
        let Some(o) = owner(s, &a).await? else {
            continue;
        };
        if a == caller {
            admitting.push(a);
            continue;
        }
        let i = Inputs::load(s, &o, &[caller.to_owned()]).await?;
        if allowed(&o, caller, &i) {
            admitting.push(a);
        }
    }
    Ok(json!({ "admitting": admitting }))
}

/// checkAccess for a private space: nothing unless its owner registered
/// here; with no account, read for this app's own client; for an account,
/// write only while it passes the owner's rules.
pub(crate) async fn check_access(
    s: &AppState,
    owner_did: &str,
    repo: Option<&str>,
    own_client: bool,
) -> XrpcResult<locus_umbrae::umbrae_core::policy::MemberAccess> {
    use locus_umbrae::umbrae_core::policy::MemberAccess;
    let nothing = MemberAccess {
        read: false,
        write: false,
    };
    if !s.store.umbrae_private_registered(owner_did).await? {
        return Ok(nothing);
    }
    let Some(r) = repo else {
        return Ok(MemberAccess {
            read: own_client,
            write: false,
        });
    };
    let Some(o) = owner(s, owner_did).await? else {
        return Ok(nothing);
    };
    let i = Inputs::load(s, &o, &[r.to_owned()]).await?;
    Ok(MemberAccess {
        read: false,
        write: allowed(&o, r, &i),
    })
}

// ---------------------------------------------------------------- reading

use locus_umbrae::umbrae::app as uapp;
use locus_umbrae::umbrae::private::PrivateRead;
use locus_umbrae::umbrae::space::private_uri;
use locus_umbrae::umbrae_lexicons::{PrivatePost, Target};

const RECORD: &str = "tools.umbrae.private.getRecords#record";
const NOT_FOUND: &str = "tools.umbrae.private.getRecords#notFound";
const DEFS: &str = "tools.umbrae.community.defs";

/// One private account's space, read for one viewer.
pub(crate) struct PView {
    pub o: Owner,
    i: Inputs,
    viewer: String,
}

impl PView {
    /// `owner_did`'s space for `viewer`, with the rules' inputs for the
    /// viewer and every author in it.
    pub async fn load(s: &AppState, owner_did: &str, viewer: &str) -> XrpcResult<Option<Self>> {
        let Some(o) = owner(s, owner_did).await? else {
            return Ok(None);
        };
        let mut others: BTreeSet<String> = o
            .records
            .iter()
            .map(|(u, _, _)| u.author().to_owned())
            .collect();
        others.insert(viewer.to_owned());
        let others: Vec<String> = others.into_iter().collect();
        let i = Inputs::load(s, &o, &others).await?;
        Ok(Some(Self {
            o,
            i,
            viewer: viewer.to_owned(),
        }))
    }

    fn rec(&self, uri: &SpaceRecordUri) -> Option<&(SpaceRecordUri, Map, i64)> {
        self.o.records.iter().find(|(u, _, _)| u == uri)
    }

    fn held(&self, uri: &SpaceRecordUri) -> bool {
        self.rec(uri).is_some()
    }

    pub fn read(&self, uri: &SpaceRecordUri) -> PrivateRead {
        if !self.held(uri) {
            return PrivateRead::NotFound;
        }
        up::private_read(
            Some(&self.viewer),
            uri,
            self.o.rules.as_ref(),
            &self.i,
            &self.i,
        )
    }

    /// A held record as `#record`, its value redacted for the viewer.
    fn record(&self, uri: &SpaceRecordUri) -> Option<Value> {
        let (u, m, _) = self.rec(uri)?;
        let value = uapp::redact_private_value(
            m,
            &self.o.space,
            |x| self.held(x),
            |x| self.read(x) == PrivateRead::Shown,
        )?;
        Some(
            json!({"$type": RECORD, "uri": u.to_string(), "cid": cid_of(m),
                    "author": u.author(), "value": locus_umbrae::drisl_to_json(&D::Map(value))}),
        )
    }

    fn sort_at(&self, uri: &SpaceRecordUri) -> i64 {
        self.rec(uri).map_or(0, |(_, m, seen)| {
            let created = match m.get("createdAt") {
                Some(D::Text(t)) => t.as_str(),
                _ => "",
            };
            up::sort_at(created, *seen)
        })
    }

    fn blocked_post(&self, uri: &SpaceRecordUri) -> Value {
        let (v, a) = (self.viewer.as_str(), uri.author());
        let way = |x: &str, y: &str| {
            self.i
                .graph
                .blocks
                .get(&(x.to_owned(), y.to_owned()))
                .is_some_and(|t| *t == Tri::Yes)
                || self.i.ctx.hides(x, y)
        };
        json!({"$type": format!("{DEFS}#blockedPost"), "uri": uri.to_string(), "blocked": true,
               "author": {"did": a, "viewer": {"blockedBy": way(a, v), "blocking": way(v, a)}}})
    }

    /// What `getRecords` gives for one held URI.
    fn item(&self, uri: &SpaceRecordUri) -> Option<Value> {
        match self.read(uri) {
            PrivateRead::Shown => self.record(uri),
            PrivateRead::Blocked => Some(self.blocked_post(uri)),
            _ => None,
        }
    }
}

/// The record's CID, as the synced copy holds it.
fn cid_of(m: &Map) -> String {
    let bytes = locus_umbrae::umbrae_core::drisl::encode(&D::Map(m.clone())).unwrap_or_default();
    locus_umbrae::umbrae_core::drisl::record_cid(&bytes)
        .map(|c| c.to_string())
        .unwrap_or_default()
}

/// A URI in either form, as the private record it names.
fn resolve(u: &str) -> Option<SpaceRecordUri> {
    if let Ok(x) = SpaceRecordUri::parse(u) {
        return Some(x);
    }
    let p = PublicUri::parse(u)?;
    private_uri(&p).ok()
}

pub(crate) async fn get_records(
    s: &AppState,
    caller: &str,
    uri: &axum::http::Uri,
) -> XrpcResult<Value> {
    let uris: Vec<String> = url::form_urlencoded::parse(uri.query().unwrap_or("").as_bytes())
        .filter(|(k, _)| k == "uris")
        .map(|(_, v)| v.into_owned())
        .collect();
    if uris.len() > uapp::MAX_RECORDS {
        return Err(XrpcError::invalid_request("at most 25 uris"));
    }
    let mut views: HashMap<String, Option<PView>> = HashMap::new();
    let mut out = Vec::new();
    for u in &uris {
        let not_found = json!({"$type": NOT_FOUND, "uri": u});
        let Some(x) = resolve(u) else {
            out.push(not_found);
            continue;
        };
        let owner_did = x.space().authority().to_owned();
        if !views.contains_key(&owner_did) {
            let v = PView::load(s, &owner_did, caller).await?;
            views.insert(owner_did.clone(), v);
        }
        let item = views
            .get(&owner_did)
            .and_then(Option::as_ref)
            .filter(|v| v.o.space == *x.space())
            .and_then(|v| v.item(&x));
        out.push(item.unwrap_or(not_found));
    }
    Ok(json!({ "records": out }))
}

#[derive(Deserialize)]
pub(crate) struct ListRecordsParams {
    actor: String,
    collection: String,
    limit: Option<i64>,
    cursor: Option<String>,
}

pub(crate) async fn list_records(
    s: &AppState,
    caller: &str,
    p: ListRecordsParams,
) -> XrpcResult<Value> {
    let limit = uapp::page_limit(p.limit)
        .ok_or_else(|| XrpcError::invalid_request("limit must be 1 to 100"))?;
    valid_did(&p.actor)?;
    let v = PView::load(s, &p.actor, caller)
        .await?
        .ok_or_else(account_not_found)?;
    if caller != p.actor {
        let way = |x: &str, y: &str| {
            v.i.graph
                .blocks
                .get(&(x.to_owned(), y.to_owned()))
                .is_some_and(|t| *t == Tri::Yes)
                || v.i.ctx.hides(x, y)
        };
        if way(&p.actor, caller) {
            return Err(XrpcError::named("BlockedByActor", "The account blocks you"));
        }
        if way(caller, &p.actor) {
            return Err(XrpcError::named("BlockedActor", "You block the account"));
        }
    }
    let mut keys: Vec<&SpaceRecordUri> =
        v.o.records
            .iter()
            .map(|(u, _, _)| u)
            .filter(|u| u.author() == p.actor && u.collection() == p.collection)
            .filter(|u| p.cursor.as_deref().is_none_or(|c| u.rkey() < c))
            .collect();
    keys.sort_by(|a, b| b.rkey().cmp(a.rkey()));
    let mut records = Vec::new();
    let mut last = None;
    for u in keys {
        if records.len() == limit {
            break;
        }
        if v.read(u) == PrivateRead::Shown
            && let Some(r) = v.record(u)
        {
            records.push(r);
            last = Some(u.rkey().to_owned());
        }
    }
    let mut out = json!({ "records": records });
    if out["records"].as_array().is_some_and(|r| r.len() == limit)
        && let Some(c) = last
    {
        out["cursor"] = json!(c);
    }
    Ok(out)
}

#[derive(Deserialize)]
pub(crate) struct BlobParams {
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

pub(crate) async fn get_blob(
    s: &Arc<AppState>,
    caller: &str,
    p: BlobParams,
) -> XrpcResult<axum::response::Response> {
    let not_found = || XrpcError::named("BlobNotFound", "Blob not found");
    let v = PView::load(s, &p.actor, caller)
        .await?
        .ok_or_else(not_found)?;
    let seen = v.o.records.iter().any(|(u, m, _)| {
        u.author() == p.actor
            && refers_to(&D::Map(m.clone()), &p.cid)
            && v.read(u) == PrivateRead::Shown
    });
    if !seen {
        return Err(not_found());
    }
    super::community_read::fetch_blob(s, &v.o.space, &p.actor, &p.cid)
        .await
        .ok_or_else(not_found)
}

/// A held record's typed form.
fn typed(u: &SpaceRecordUri, m: &Map) -> Option<PrivateRecord> {
    validate_private_record(u, m).ok().flatten()
}

#[derive(Deserialize)]
pub(crate) struct InteractionsParams {
    subject: String,
    collection: Option<String>,
    limit: Option<i64>,
    cursor: Option<String>,
}

const INTERACTIONS: &str = "tools.umbrae.private.listInteractions";

pub(crate) async fn list_interactions(
    s: &AppState,
    caller: &str,
    p: InteractionsParams,
) -> XrpcResult<Value> {
    let limit = uapp::page_limit(p.limit)
        .ok_or_else(|| XrpcError::invalid_request("limit must be 1 to 100"))?;
    let not_found = || XrpcError::named("RecordNotFound", "Record not found");
    let subject = resolve(&p.subject).ok_or_else(not_found)?;
    let secret = super::community_read::cursor_secret(s).await?;
    let after = match &p.cursor {
        Some(c) => Some(
            uapp::open_cursor(&secret, caller, INTERACTIONS, c)
                .ok_or_else(|| XrpcError::invalid_request("malformed cursor"))?,
        ),
        None => None,
    };
    let v = PView::load(s, subject.space().authority(), caller)
        .await?
        .ok_or_else(not_found)?;
    if v.o.space != *subject.space() || v.read(&subject) != PrivateRead::Shown {
        return Err(not_found());
    }
    let node = Target::Hidden(subject.clone());
    let is_held = |x: &SpaceRecordUri| v.held(x);
    let same = |t: &Target| {
        up::current_subject(&v.o.space, t, is_held)
            == up::current_subject(&v.o.space, &node, is_held)
    };
    let mut candidates: Vec<(uapp::Position, Result<Value, Value>)> = Vec::new();
    for (u, m, _) in &v.o.records {
        if p.collection.as_deref().is_some_and(|c| c != u.collection()) {
            continue;
        }
        let hit = match typed(u, m) {
            Some(PrivateRecord::Post(post)) => {
                post.reply.as_ref().is_some_and(|r| same(&r.parent.target))
                    || post.quote.as_ref().is_some_and(|q| same(&q.target))
            }
            Some(PrivateRecord::Like(r) | PrivateRecord::Repost(r)) => same(&r.target),
            _ => false,
        };
        if !hit {
            continue;
        }
        let pos = uapp::Position {
            sort_at_ms: v.sort_at(u),
            uri: u.to_string(),
        };
        match v.read(u) {
            PrivateRead::Shown => {
                if let Some(r) = v.record(u) {
                    candidates.push((pos, Ok(r)));
                }
            }
            PrivateRead::Blocked if u.collection() == "app.bsky.feed.post" => {
                candidates.push((pos, Err(v.blocked_post(u))));
            }
            _ => {}
        }
    }
    candidates.sort_by(|a, b| b.0.cmp(&a.0));
    let mut blocked_seen = Vec::new();
    let page = uapp::fill_page(
        candidates
            .into_iter()
            .filter(|(pos, _)| after.as_ref().is_none_or(|c| pos.is_after(c)))
            .map(|(pos, item)| match item {
                Ok(r) => (pos, Some(r)),
                Err(n) => {
                    blocked_seen.push((pos.clone(), n));
                    (pos, None)
                }
            }),
        limit,
        usize::MAX,
    );
    let floor = match &page.cursor {
        Some(uapp::NextCursor::Plain(p) | uapp::NextCursor::Sealed(p)) => Some(p.clone()),
        None => None,
    };
    let blocked: Vec<Value> = blocked_seen
        .into_iter()
        .filter(|(pos, _)| floor.as_ref().is_none_or(|f| !pos.is_after(f)))
        .map(|(_, n)| n)
        .collect();
    let mut out = json!({ "records": page.items });
    if !blocked.is_empty() {
        out["blocked"] = json!(blocked);
    }
    if let Some(next) = page.cursor
        && let Some(c) = uapp::cursor_string(&secret, caller, INTERACTIONS, &next)
    {
        out["cursor"] = json!(c);
    }
    Ok(out)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ThreadParams {
    uri: String,
    depth: Option<i64>,
    parent_height: Option<i64>,
}

const THREAD: &str = "tools.umbrae.private.getPostThread";

impl PView {
    fn post(&self, u: &SpaceRecordUri) -> Option<PrivatePost> {
        let (_, m, _) = self.rec(u)?;
        match typed(u, m) {
            Some(PrivateRecord::Post(p)) => Some(*p),
            _ => None,
        }
    }

    fn node_post(&self, u: &SpaceRecordUri) -> Value {
        match self.read(u) {
            PrivateRead::Shown => match self.record(u) {
                Some(r) => json!({"$type": format!("{THREAD}#threadPost"), "record": r,
                                  "sortAt": up::datetime_ms(self.sort_at(u))}),
                None => json!({"$type": format!("{DEFS}#unavailablePost")}),
            },
            PrivateRead::Blocked => self.blocked_post(u),
            _ => json!({"$type": format!("{DEFS}#unavailablePost")}),
        }
    }

    fn parents(&self, u: &SpaceRecordUri, height: i64) -> Option<Value> {
        if height == 0 {
            return None;
        }
        let reply = self.post(u)?.reply?;
        let parent = up::current_subject(&self.o.space, &reply.parent.target, |x| self.held(x))?;
        match parent {
            Target::Public(p) => Some(
                json!({"post": {"$type": format!("{THREAD}#publicPost"), "uri": p.to_string()}}),
            ),
            Target::Hidden(h) => {
                if !self.held(&h) {
                    return Some(json!({"post": {"$type": format!("{DEFS}#unavailablePost")}}));
                }
                let mut node = json!({ "post": self.node_post(&h) });
                if let Some(above) = self.parents(&h, height - 1) {
                    node["parent"] = above;
                }
                Some(node)
            }
        }
    }

    fn replies(&self, node: &Target, depth: i64) -> (Vec<Value>, bool) {
        if depth == 0 {
            return (Vec::new(), false);
        }
        let mut children: Vec<&SpaceRecordUri> = self
            .o
            .records
            .iter()
            .map(|(u, _, _)| u)
            .filter(|u| {
                self.post(u)
                    .is_some_and(|p| up::is_reply_to(&self.o.space, node, &p, |x| self.held(x)))
            })
            .collect();
        children.sort_by_key(|u| (self.sort_at(u), u.to_string()));
        let mut out = Vec::new();
        let mut more = false;
        for c in children {
            let (sub, sub_more) = self.replies(&Target::Hidden(c.clone()), depth - 1);
            let shown = self.read(c);
            if shown == PrivateRead::NotFound && sub.is_empty() {
                continue;
            }
            if out.len() == uapp::MAX_REPLIES_PER_NODE {
                more = true;
                break;
            }
            let mut n = json!({ "post": self.node_post(c) });
            if !sub.is_empty() {
                n["replies"] = json!(sub);
            }
            if sub_more {
                n["moreReplies"] = json!(true);
            }
            out.push(n);
        }
        (out, more)
    }
}

pub(crate) async fn get_post_thread(
    s: &AppState,
    caller: &str,
    p: ThreadParams,
) -> XrpcResult<Value> {
    let (lo, hi, d) = uapp::THREAD_DEPTH;
    let depth = uapp::bounded(p.depth, lo, hi, d)
        .ok_or_else(|| XrpcError::invalid_request("depth must be 0 to 10"))?;
    let (lo, hi, d) = uapp::THREAD_PARENT_HEIGHT;
    let height = uapp::bounded(p.parent_height, lo, hi, d)
        .ok_or_else(|| XrpcError::invalid_request("parentHeight must be 0 to 100"))?;
    let not_found = || XrpcError::named("RecordNotFound", "Record not found");
    let uri = resolve(&p.uri).ok_or_else(not_found)?;
    let v = PView::load(s, uri.space().authority(), caller)
        .await?
        .ok_or_else(not_found)?;
    if v.o.space != *uri.space() || v.post(&uri).is_none() {
        return Err(not_found());
    }
    match v.read(&uri) {
        PrivateRead::Shown => {}
        PrivateRead::Blocked => return Ok(json!({"thread": {"post": v.blocked_post(&uri)}})),
        _ => return Err(not_found()),
    }
    let mut node = json!({ "post": v.node_post(&uri) });
    if let Some(parent) = v.parents(&uri, height) {
        node["parent"] = parent;
    }
    let (replies, more) = v.replies(&Target::Hidden(uri.clone()), depth);
    if !replies.is_empty() {
        node["replies"] = json!(replies);
    }
    if more {
        node["moreReplies"] = json!(true);
    }
    Ok(json!({ "thread": node }))
}

// ---------------------------------------------------------------- timeline

#[derive(Deserialize)]
pub(crate) struct TimelineParams {
    limit: Option<i64>,
    cursor: Option<String>,
}

const TIMELINE: &str = "tools.umbrae.private.getTimeline";

/// `getTimeline`: posts and reposts by the private accounts that feed the
/// caller (itself, and those it may see and follows), from every private
/// space here, each shown by its own space's rules; a repost only with a
/// subject the caller may see.
pub(crate) async fn get_timeline(
    s: &AppState,
    caller: &str,
    p: TimelineParams,
) -> XrpcResult<Value> {
    let limit = uapp::page_limit(p.limit)
        .ok_or_else(|| XrpcError::invalid_request("limit must be 1 to 100"))?;
    let secret = super::community_read::cursor_secret(s).await?;
    let after = match &p.cursor {
        Some(c) => Some(
            uapp::open_cursor(&secret, caller, TIMELINE, c)
                .ok_or_else(|| XrpcError::invalid_request("malformed cursor"))?,
        ),
        None => None,
    };
    let mut views = Vec::new();
    for did in s.store.umbrae_private_accounts().await? {
        if let Some(v) = PView::load(s, &did, caller).await? {
            views.push(v);
        }
    }
    let feeders: BTreeSet<String> = views
        .iter()
        .filter(|v| up::feeds(Some(caller), &v.o.did, v.o.rules.as_ref(), &v.i, &v.i))
        .map(|v| v.o.did.clone())
        .collect();
    let by_space: HashMap<&SpaceRef, &PView> = views.iter().map(|v| (&v.o.space, v)).collect();
    let mut candidates = Vec::new();
    for v in &views {
        for (u, m, _) in &v.o.records {
            if !feeders.contains(u.author()) || v.read(u) != PrivateRead::Shown {
                continue;
            }
            let ok = match typed(u, m) {
                Some(PrivateRecord::Post(_)) => true,
                // An owner's alias maps to its space first.
                Some(PrivateRecord::Repost(r)) => {
                    match up::current_subject(&v.o.space, &r.target, |x| v.held(x)) {
                        Some(Target::Hidden(h)) => by_space.get(h.space()).is_some_and(|w| {
                            w.held(&h) && w.post(&h).is_some() && w.read(&h) == PrivateRead::Shown
                        }),
                        Some(Target::Public(p)) => {
                            match private_uri(&p)
                                .ok()
                                .and_then(|h| Some((by_space.get(h.space())?, h)))
                            {
                                Some((w, h)) if w.held(&h) => w.read(&h) == PrivateRead::Shown,
                                _ => ViewContext::blocked(&v.i, caller, &p.did) != Tri::Yes,
                            }
                        }
                        None => false,
                    }
                }
                _ => false,
            };
            if !ok {
                continue;
            }
            if let Some(r) = v.record(u) {
                let pos = uapp::Position {
                    sort_at_ms: v.sort_at(u),
                    uri: u.to_string(),
                };
                let sort_at = up::datetime_ms(pos.sort_at_ms);
                candidates.push((pos, json!({"record": r, "sortAt": sort_at})));
            }
        }
    }
    candidates.sort_by(|a, b| b.0.cmp(&a.0));
    let page = uapp::fill_page(
        candidates
            .into_iter()
            .filter(|(pos, _)| after.as_ref().is_none_or(|c| pos.is_after(c)))
            .map(|(pos, v)| (pos, Some(v))),
        limit,
        usize::MAX,
    );
    let mut out = json!({ "items": page.items });
    if let Some(next) = page.cursor
        && let Some(c) = uapp::cursor_string(&secret, caller, TIMELINE, &next)
    {
        out["cursor"] = json!(c);
    }
    Ok(out)
}

// ---------------------------------------------------------------- notifications

/// A private notification for the caller.
pub(crate) struct PNote {
    /// indexedAt (ms).
    pub at: i64,
    /// The record's URI, or the row's reason and account.
    pub key: String,
    pub reason: &'static str,
    pub value: Value,
    /// For a record: when the app first saw it, and its createdAt (ms).
    pub record_times: Option<(i64, Option<i64>)>,
}

/// The caller's notifications from the private spaces here: records that
/// notify it and show to it now (`notification_shown`), the follow
/// requests waiting on it as an owner, and its approvals while it still
/// follows.
pub(crate) async fn notes(s: &AppState, caller: &str) -> XrpcResult<Vec<PNote>> {
    use locus_umbrae::umbrae::private::NotifyReason;
    let mut out = Vec::new();
    let mut views = HashMap::new();
    for did in s.store.umbrae_private_accounts().await? {
        let Some(v) = PView::load(s, &did, caller).await? else {
            continue;
        };
        for (u, m, seen) in &v.o.records {
            if ![
                "app.bsky.feed.post",
                "app.bsky.feed.like",
                "app.bsky.feed.repost",
            ]
            .contains(&u.collection())
                || u.author() == caller
            {
                continue;
            }
            let Some(t) = up::notify_targets(u, m)
                .into_iter()
                .find(|t| t.recipient == caller)
            else {
                continue;
            };
            if !up::notification_shown(caller, u, v.o.rules.as_ref(), &v.i, &v.i) {
                continue;
            }
            let subject = match &t.reason_subject {
                None => None,
                Some(target) => match up::current_subject(&v.o.space, target, |x| v.held(x)) {
                    Some(Target::Hidden(h)) if v.read(&h) == PrivateRead::Shown => {
                        Some(h.to_string())
                    }
                    Some(Target::Public(p)) => Some(p.to_string()),
                    _ => continue,
                },
            };
            let Some(r) = v.record(u) else { continue };
            let created = match m.get("createdAt") {
                Some(D::Text(c)) => up::parse_datetime_ms(c),
                _ => None,
            };
            let mut value = json!({"uri": r["uri"], "cid": r["cid"], "author": {"did": u.author()},
                                   "reason": t.reason.as_str(), "record": r["value"]});
            if t.reason != NotifyReason::Mention
                && let Some(sub) = subject
            {
                value["reasonSubject"] = json!(sub);
            }
            out.push(PNote {
                at: v.sort_at(u),
                key: u.to_string(),
                reason: t.reason.as_str(),
                value,
                record_times: Some((*seen, created)),
            });
        }
        // Follow requests waiting on the caller, as the owner.
        if did == caller {
            let pending = s.store.follow_requests(caller).await?;
            let others: Vec<String> = pending.iter().map(|(d, _)| d.clone()).collect();
            let i = Inputs::load(s, &v.o, &others).await?;
            for (req, at) in pending {
                if up::follow_request_shown(caller, &req, &i, &i) {
                    out.push(PNote {
                        at,
                        key: format!("follow-request|{req}"),
                        reason: NotifyReason::FollowRequest.as_str(),
                        value: json!({"reason": "follow-request", "author": {"did": req}}),
                        record_times: None,
                    });
                }
            }
        }
        views.insert(did, v);
    }
    // Approvals, while the caller still follows.
    for (owner_did, at) in s.store.follow_approvals_of(caller).await? {
        let Some(v) = views.get(&owner_did) else {
            continue;
        };
        if up::follow_approved_shown(caller, &owner_did, v.o.rules.as_ref(), &v.i, &v.i) {
            out.push(PNote {
                at,
                key: format!("follow-approved|{owner_did}"),
                reason: NotifyReason::FollowApproved.as_str(),
                value: json!({"reason": "follow-approved", "author": {"did": owner_did}}),
                record_times: None,
            });
        }
    }
    Ok(out)
}
