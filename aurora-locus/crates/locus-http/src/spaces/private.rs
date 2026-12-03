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
    if others.is_empty() {
        return g;
    }
    let Some((base, _)) = crate::pipethrough::appview(s) else {
        return g;
    };
    let Ok(client) = crate::pipethrough::client(s, false) else {
        return g;
    };
    let mut query = vec![("actor", owner.to_owned())];
    query.extend(others.iter().map(|o| ("others", (*o).clone())));
    let res = client
        .get(format!(
            "{}/xrpc/app.bsky.graph.getRelationships",
            base.trim_end_matches('/')
        ))
        .query(&query)
        .timeout(std::time::Duration::from_secs(10))
        .send()
        .await;
    let Ok(res) = res else { return g };
    if !res.status().is_success() {
        return g;
    }
    let Ok(v) = res.json::<Value>().await else {
        return g;
    };
    for r in v["relationships"].as_array().into_iter().flatten() {
        let Some(did) = r["did"].as_str() else {
            continue;
        };
        if r.get("notFound").is_some_and(|n| n == true) {
            continue;
        }
        let has = |k: &str| {
            if r.get(k).is_some_and(|v| v.is_string()) {
                Tri::Yes
            } else {
                Tri::No
            }
        };
        let (o, d) = (owner.to_owned(), did.to_owned());
        g.follows.insert((o.clone(), d.clone()), has("following"));
        g.follows.insert((d.clone(), o.clone()), has("followedBy"));
        let blocked = if has("blocking") == Tri::Yes || has("blockedBy") == Tri::Yes {
            Tri::Yes
        } else {
            Tri::No
        };
        let listed = if has("blockingByList") == Tri::Yes || has("blockedByList") == Tri::Yes {
            Tri::Yes
        } else {
            Tri::No
        };
        g.blocks.insert((o.clone(), d.clone()), blocked);
        g.blocks.insert((d.clone(), o.clone()), blocked);
        g.list_blocks.insert((o.clone(), d.clone()), listed);
        g.list_blocks.insert((d, o), listed);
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

    /// Hidden blocks the app holds, and public blocks from the AppView.
    fn blocked(&self, a: &str, b: &str) -> Tri {
        if a == b || self.ctx.blocked(a, b) == Tri::Yes {
            return if a == b { Tri::No } else { Tri::Yes };
        }
        self.graph
            .blocks
            .get(&(a.to_owned(), b.to_owned()))
            .copied()
            .unwrap_or(Tri::Unknown)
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
    if i.graph.blocks.get(&(o.did.clone(), caller.to_owned())) == Some(&Tri::Yes) {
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
