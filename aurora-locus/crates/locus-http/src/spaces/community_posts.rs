//! Posts at the Umbrae app: the community post view and the methods that
//! serve it (`getRecords`, `getTimeline`, `getFeedPosts`), by the `umbrae`
//! crate's rules over a [`View`]: placeholders and block notices for
//! referenced posts, roots derived along the chain of held parents,
//! threadgates enforced at display time, and counts of what's visible.
//!
//! What the app doesn't hold, it doesn't serve: a reply under a parent it
//! never saw falls back to the root the reply names; a `following` reply
//! rule admits nobody (the app holds no follows), as `follower` and `list`
//! never do in a community; a public post's postgate isn't known, so a
//! quote of a public post is served detached.

use std::collections::{HashMap, HashSet};

use locus_umbrae::umbrae::access::{self, Tri, ViewContext};
use locus_umbrae::umbrae::app::{self as uapp, ReplyKind};
use locus_umbrae::umbrae::community::{self as ucom, ReferencedPost};
use locus_umbrae::umbrae::labeler;
use locus_umbrae::umbrae_core::{SpaceRecordUri, Value as D};
use locus_umbrae::umbrae_lexicons::{
    FEED, Feed, LIKE, POST, POSTGATE, Post, Postgate, REPOST, Record, ReplyRule, THREADGATE,
    Target, Threadgate, validate_record,
};
use serde::Deserialize;
use serde_json::{Value, json};

use super::community_read::{Rec, View, cursor_secret, readable};
use crate::error::{XrpcError, XrpcResult};
use crate::state::AppState;

const DEFS: &str = "tools.umbrae.community.defs";
const RECORD: &str = "tools.umbrae.private.getRecords#record";
const NOT_FOUND: &str = "tools.umbrae.private.getRecords#notFound";

/// A community's held records, indexed for its posts.
pub(crate) struct Index<'v> {
    pub view: &'v View,
    by_uri: HashMap<&'v str, &'v Rec>,
    posts: HashMap<&'v str, Post>,
    likes: HashMap<String, Vec<&'v Rec>>,
    reposts: HashMap<String, Vec<(&'v Rec, SpaceRecordUri)>>,
    replies: HashMap<String, Vec<&'v str>>,
    quotes: HashMap<String, Vec<&'v str>>,
    gates: HashMap<String, Threadgate>,
    postgates: HashMap<String, Postgate>,
    feeds: HashMap<&'v str, Feed>,
    roots: HashMap<&'v str, String>,
}

fn hidden(t: &Target) -> Option<&SpaceRecordUri> {
    match t {
        Target::Hidden(u) => Some(u),
        Target::Public(_) => None,
    }
}

impl<'v> Index<'v> {
    pub fn new(view: &'v View) -> Self {
        let mut ix = Index {
            view,
            by_uri: HashMap::new(),
            posts: HashMap::new(),
            likes: HashMap::new(),
            reposts: HashMap::new(),
            replies: HashMap::new(),
            quotes: HashMap::new(),
            gates: HashMap::new(),
            postgates: HashMap::new(),
            feeds: HashMap::new(),
            roots: HashMap::new(),
        };
        for rec in &view.records {
            ix.by_uri.insert(rec.uri_str.as_str(), rec);
            let Ok(Some(record)) = validate_record(&rec.uri, &rec.value) else {
                continue;
            };
            match record {
                Record::Post(p) => {
                    if let Some(r) = &p.reply
                        && let Some(parent) = hidden(&r.parent.target)
                    {
                        ix.replies
                            .entry(parent.to_string())
                            .or_default()
                            .push(rec.uri_str.as_str());
                    }
                    if let Some(q) = p.quote.as_ref().and_then(|q| hidden(&q.target)) {
                        ix.quotes
                            .entry(q.to_string())
                            .or_default()
                            .push(rec.uri_str.as_str());
                    }
                    ix.posts.insert(rec.uri_str.as_str(), *p);
                }
                Record::Like(l) => {
                    if let Some(u) = hidden(&l.subject.target) {
                        ix.likes.entry(u.to_string()).or_default().push(rec);
                    }
                }
                Record::Repost(r) => {
                    if let Some(u) = hidden(&r.subject.target) {
                        ix.reposts
                            .entry(u.to_string())
                            .or_default()
                            .push((rec, u.clone()));
                    }
                }
                // A gate counts only from its post's author.
                Record::Threadgate(g) if g.post.author() == rec.uri.author() => {
                    ix.gates.insert(g.post.to_string(), *g);
                }
                Record::Postgate(g) if g.post.author() == rec.uri.author() => {
                    ix.postgates.insert(g.post.to_string(), *g);
                }
                Record::Feed(f) => {
                    ix.feeds.insert(rec.uri_str.as_str(), *f);
                }
                _ => {}
            }
        }
        let uris: Vec<&'v str> = ix.posts.keys().copied().collect();
        for u in uris {
            let root = ix.derive(u);
            ix.roots.insert(u, root);
        }
        ix
    }

    /// A post's root, derived along the chain of parents the app holds.
    fn derive(&self, uri: &str) -> String {
        let mut seen = HashSet::new();
        let mut at = uri.to_owned();
        loop {
            let Some(post) = self.posts.get(at.as_str()) else {
                return at;
            };
            let Some(reply) = &post.reply else {
                return at;
            };
            let claimed = match &reply.root.target {
                Target::Hidden(u) => u.to_string(),
                Target::Public(u) => u.to_string(),
            };
            match hidden(&reply.parent.target) {
                Some(parent) if self.posts.contains_key(parent.to_string().as_str()) => {
                    let parent = parent.to_string();
                    if !seen.insert(parent.clone()) {
                        return claimed;
                    }
                    at = parent;
                }
                // A parent the app no longer holds: its kept root, else the
                // root the post names.
                Some(parent) => {
                    let kept = self.view.kept_roots.get(&parent.to_string());
                    return uapp::derive_root(&at, Some(&claimed), kept.map(String::as_str));
                }
                None => return uapp::derive_root(&at, Some(&claimed), None),
            }
        }
    }

    /// The derived roots that differ from what's kept, to keep.
    fn new_roots(&self) -> Vec<(String, String)> {
        self.roots
            .iter()
            .filter(|(u, r)| self.view.kept_roots.get(**u) != Some(*r))
            .map(|(u, r)| ((*u).to_owned(), r.clone()))
            .collect()
    }

    /// Whether a public post's postgate detaches quotes of it here.
    fn public_detaches(&self, uri: &str) -> bool {
        self.view
            .public_postgates
            .get(uri)
            .is_none_or(|g| g.detaches())
    }

    fn root_of(&self, uri: &str) -> String {
        self.roots
            .get(uri)
            .cloned()
            .unwrap_or_else(|| uri.to_owned())
    }

    fn state_of(&self, uri: &SpaceRecordUri) -> Option<&access::SpaceState> {
        self.view.states.get(uri.space())
    }

    /// Whether `who` may reply under `root`'s gate.
    fn gate_admits(&self, who: &str, root: &str) -> bool {
        let Ok(root_uri) = SpaceRecordUri::parse(root) else {
            return true;
        };
        let gate = self.gates.get(root);
        let mentions = self
            .by_uri
            .get(root)
            .is_some_and(|r| mentions(&D::Map(r.value.clone()), who));
        uapp::gate_admits(who, &root_uri, gate, |rule| match rule {
            ReplyRule::Mention => mentions,
            _ => false,
        })
    }

    /// Whether the viewer is shown the post: visible to it, and (a reply)
    /// not refused by its root's gate.
    pub fn shown(&self, uri: &SpaceRecordUri) -> bool {
        self.counted(uri) && (uri.author() == self.view.viewer || !self.hidden_reply(uri))
    }

    /// Whether the post counts in the community's totals: visible, and (a
    /// reply) not refused by its root's gate. A reply the root's gate
    /// hides still counts.
    fn counted(&self, uri: &SpaceRecordUri) -> bool {
        let u = uri.to_string();
        self.posts.contains_key(u.as_str())
            && self.view.visible(uri)
            && self.gate_admits(uri.author(), &self.root_of(&u))
    }

    /// Whether the root's threadgate hides this reply (from everyone but
    /// its author).
    fn hidden_reply(&self, uri: &SpaceRecordUri) -> bool {
        let root = self.root_of(&uri.to_string());
        self.gates
            .get(&root)
            .is_some_and(|g| g.hidden_replies.contains(uri))
    }

    /// What the viewer sees for a referenced post.
    fn referenced(&self, uri: &SpaceRecordUri) -> ReferencedPost {
        let held = self.posts.contains_key(uri.to_string().as_str());
        let space = held.then(|| self.state_of(uri)).flatten();
        ucom::referenced_post(Some(&self.view.viewer), uri, space, &self.view.ctx)
    }

    fn record(&self, rec: &Rec) -> Option<Value> {
        let root = self.root_of(&rec.uri_str);
        let value = self.view.served(rec, Some(&root))?;
        Some(
            json!({"uri": rec.uri_str, "cid": rec.cid, "author": rec.uri.author(), "value": value}),
        )
    }

    fn blocked_post(&self, uri: &SpaceRecordUri) -> Value {
        let viewer = self.view.viewer.as_str();
        let author = uri.author();
        let blocks = |a: &str, b: &str| self.view.ctx.blocked(a, b) == Tri::Yes;
        json!({"$type": format!("{DEFS}#blockedPost"), "uri": uri.to_string(), "blocked": true,
            "author": {"did": author, "viewer": {"blockedBy": blocks(author, viewer), "blocking": blocks(viewer, author)}}})
    }

    fn placeholder(&self, uri: &SpaceRecordUri) -> Value {
        match self.referenced(uri) {
            ReferencedPost::Visible => self.embedded(uri).unwrap_or_else(unavailable),
            ReferencedPost::Blocked => self.blocked_post(uri),
            _ => unavailable(),
        }
    }

    fn embedded(&self, uri: &SpaceRecordUri) -> Option<Value> {
        let rec = self.by_uri.get(uri.to_string().as_str())?;
        Some(
            json!({"$type": format!("{DEFS}#embeddedPost"), "record": self.record(rec)?,
            "sortAt": View::position(rec).sort_at(), "community": self.community()}),
        )
    }

    fn community(&self) -> Value {
        json!({"app": self.view.cref.app(), "key": self.view.cref.key()})
    }

    fn count_visible<'a>(&self, uris: impl Iterator<Item = &'a SpaceRecordUri>) -> usize {
        uris.filter(|u| self.view.visible(u)).count()
    }

    /// The post view of a post the viewer is shown.
    pub fn post_view(&self, uri: &SpaceRecordUri) -> Option<Value> {
        let u = uri.to_string();
        let rec = *self.by_uri.get(u.as_str())?;
        let post = self.posts.get(u.as_str())?;
        let viewer = self.view.viewer.as_str();
        let root = self.root_of(&u);
        let mut out = json!({
            "$type": format!("{DEFS}#postView"),
            "record": self.record(rec)?,
            "sortAt": View::position(rec).sort_at(),
            "community": self.community(),
        });
        let mut blocked_above = false;
        if let Some(reply) = &post.reply {
            let parent = hidden(&reply.parent.target).cloned();
            let root_uri = SpaceRecordUri::parse(&root).ok();
            let mut side = |t: Option<SpaceRecordUri>| match t {
                Some(t) => {
                    let v = self.placeholder(&t);
                    blocked_above |= v["$type"] == format!("{DEFS}#blockedPost");
                    v
                }
                None => unavailable(),
            };
            out["reply"] = json!({"root": side(root_uri), "parent": side(parent)});
        }
        if let Some(q) = &post.quote {
            out["quote"] = match &q.target {
                Target::Hidden(t) => {
                    let detached = self.postgates.get(&t.to_string()).is_some_and(|g| {
                        g.disable_quotes || g.detached_embedding_uris.contains(uri)
                    });
                    if detached {
                        unavailable()
                    } else {
                        self.placeholder(t)
                    }
                }
                // A public post: detached when its postgate says so, or
                // isn't known; otherwise the client hydrates it.
                Target::Public(p) => {
                    if self.public_detaches(&p.to_string()) {
                        json!({"$type": format!("{DEFS}#detachedPost"), "uri": p.to_string(), "detached": true})
                    } else {
                        Value::Null
                    }
                }
            };
            if out["quote"].is_null()
                && let Value::Object(o) = &mut out
            {
                o.remove("quote");
            }
        }
        let replies = self.replies.get(&u).map_or(0, |r| {
            r.iter()
                .filter_map(|r| SpaceRecordUri::parse(r).ok())
                .filter(|r| self.counted(r))
                .count()
        });
        let likes = self.likes.get(&u).map_or(&[][..], Vec::as_slice);
        let reposts = self.reposts.get(&u).map_or(&[][..], Vec::as_slice);
        let quotes = self.quotes.get(&u).map_or(0, |q| {
            q.iter()
                .filter_map(|q| SpaceRecordUri::parse(q).ok())
                .filter(|q| self.counted(q))
                .count()
        });
        out["replyCount"] = json!(replies);
        out["likeCount"] = json!(self.count_visible(likes.iter().map(|r| &r.uri)));
        out["repostCount"] = json!(self.count_visible(reposts.iter().map(|(r, _)| &r.uri)));
        out["quoteCount"] = json!(quotes);
        let mut v = json!({});
        if let Some(l) = likes.iter().find(|r| r.uri.author() == viewer) {
            v["like"] = json!(l.uri_str);
        }
        if let Some((r, _)) = reposts.iter().find(|(r, _)| r.uri.author() == viewer) {
            v["repost"] = json!(r.uri_str);
        }
        let gate_refuses = !self.gate_admits(viewer, &root);
        v["replyDisabled"] = json!(uapp::reply_disabled(
            self.view.role,
            gate_refuses,
            blocked_above
        ));
        v["embeddingDisabled"] = json!(self.postgates.get(&u).is_some_and(|g| g.disable_quotes));
        out["viewer"] = v;
        let labels: Vec<Value> = self
            .view
            .labels
            .iter()
            .filter(|(_, l)| l.record() == Some(uri))
            .filter(|(w, l)| {
                self.state_of(uri).is_some_and(|st| {
                    labeler::can_view_space_label(
                        Some(&self.view.viewer),
                        l,
                        w.author(),
                        st,
                        &self.view.trusted,
                        &self.view.ctx,
                    )
                })
            })
            .map(|(w, l)| label_json(w.author(), l))
            .collect();
        if !labels.is_empty() {
            out["labels"] = json!(labels);
        }
        let feeds: Vec<String> = post
            .feeds
            .iter()
            .filter_map(|f| hidden(&f.target))
            .filter(|f| self.feed_shows(uri, post, f))
            .map(ToString::to_string)
            .collect();
        if !feeds.is_empty() {
            out["feeds"] = json!(feeds);
        }
        if post.reply.is_none()
            && let Some(gate) = self.gates.get(&u)
            && let Some(kinds) = uapp::effective_reply_kinds(uri.space(), gate)
        {
            let allow: Vec<&str> = kinds.into_iter().map(ReplyKind::as_str).collect();
            out["replyGate"] = json!({ "allow": allow });
        }
        Some(out)
    }

    /// Whether the post shows in the feed at `feed`.
    fn feed_shows(&self, uri: &SpaceRecordUri, post: &Post, feed: &SpaceRecordUri) -> bool {
        let f = feed.to_string();
        let (Some(feed_rec), Some(post_space), Some(feed_space)) = (
            self.feeds.get(f.as_str()),
            self.state_of(uri),
            self.state_of(feed),
        ) else {
            return false;
        };
        ucom::can_view_feed_post(
            Some(&self.view.viewer),
            uri,
            post,
            post_space,
            feed,
            feed_rec,
            feed_space,
            &self.view.ctx,
        )
    }

    /// The timeline's candidates: shown posts, and reposts the viewer may
    /// see of posts it's shown, each with its position.
    fn timeline(&self, actor: Option<&str>) -> Vec<(uapp::Position, Value)> {
        let mut out = Vec::new();
        for u in self.posts.keys() {
            let Some(rec) = self.by_uri.get(u) else {
                continue;
            };
            if actor.is_some_and(|a| rec.uri.author() != a) || !self.shown(&rec.uri) {
                continue;
            }
            if let Some(pv) = self.post_view(&rec.uri) {
                let pos = View::position(rec);
                let sort_at = pos.sort_at();
                out.push((pos, json!({"post": pv, "sortAt": sort_at})));
            }
        }
        for list in self.reposts.values() {
            for (rec, subject) in list {
                if actor.is_some_and(|a| rec.uri.author() != a) || !self.shown(subject) {
                    continue;
                }
                let (Some(rs), Some(ss)) = (self.state_of(&rec.uri), self.state_of(subject)) else {
                    continue;
                };
                if !access::can_view_repost(
                    Some(&self.view.viewer),
                    &rec.uri,
                    rs,
                    subject,
                    ss,
                    &self.view.ctx,
                ) {
                    continue;
                }
                if let (Some(pv), Some(r)) = (self.post_view(subject), self.record(rec)) {
                    let pos = View::position(rec);
                    let sort_at = pos.sort_at();
                    out.push((
                        pos,
                        json!({"post": pv, "reason": {"record": r}, "sortAt": sort_at}),
                    ));
                }
            }
        }
        out
    }

    /// One `getRecords` item for a URI in this community.
    fn get_record(&self, uri: &SpaceRecordUri) -> Option<Value> {
        let u = uri.to_string();
        if uri.collection() == POST {
            if self.shown(uri) {
                return self.post_view(uri);
            }
            return (self.posts.contains_key(u.as_str())
                && self.referenced(uri) == ReferencedPost::Blocked)
                .then(|| self.blocked_post(uri));
        }
        let rec = *self.by_uri.get(u.as_str())?;
        let served = [LIKE, REPOST, FEED].contains(&uri.collection())
            || super::community_read::LISTED.contains(&uri.collection());
        if !served || [THREADGATE, POSTGATE].contains(&uri.collection()) || !self.view.visible(uri)
        {
            return None;
        }
        let mut r = self.record(rec)?;
        r["$type"] = json!(RECORD);
        Some(r)
    }
}

/// An in-space label as `com.atproto.label.defs#label`, its writer the
/// source.
fn label_json(src: &str, l: &locus_umbrae::umbrae_lexicons::SpaceLabel) -> Value {
    let mut out = json!({"src": src, "uri": l.uri, "val": l.val, "cts": l.cts});
    if let Some(c) = &l.cid {
        out["cid"] = json!(c.to_string());
    }
    if let Some(e) = &l.exp {
        out["exp"] = json!(e);
    }
    out
}

fn unavailable() -> Value {
    json!({"$type": format!("{DEFS}#unavailablePost")})
}

/// Whether a post's facets mention `did`.
fn mentions(v: &D, did: &str) -> bool {
    let D::Map(m) = v else {
        return false;
    };
    let Some(D::Array(facets)) = m.get("facets") else {
        return false;
    };
    facets.iter().any(|f| {
        let D::Map(f) = f else { return false };
        let Some(D::Array(features)) = f.get("features") else {
            return false;
        };
        features.iter().any(|x| {
            let D::Map(x) = x else { return false };
            matches!(x.get("$type"), Some(D::Text(t)) if t == "app.bsky.richtext.facet#mention")
                && matches!(x.get("did"), Some(D::Text(d)) if d == did)
        })
    })
}

// ---------------------------------------------------------------- methods

pub(crate) async fn get_records(
    s: &AppState,
    caller: &str,
    uri: &axum::http::Uri,
) -> XrpcResult<Value> {
    // Arrays come as repeated parameters.
    let uris: Vec<String> = url::form_urlencoded::parse(uri.query().unwrap_or("").as_bytes())
        .filter(|(k, _)| k == "uris")
        .map(|(_, v)| v.into_owned())
        .collect();
    if uris.len() > uapp::MAX_RECORDS {
        return Err(XrpcError::invalid_request("at most 25 uris"));
    }
    let mut views: HashMap<String, Option<View>> = HashMap::new();
    let mut out = Vec::new();
    for u in &uris {
        let not_found = json!({"$type": NOT_FOUND, "uri": u});
        let Ok(uri) = SpaceRecordUri::parse(u) else {
            out.push(not_found);
            continue;
        };
        let skey = uri.space().skey().to_owned();
        if !views.contains_key(&skey) {
            let view = match s.store.community_by_skey(&skey).await? {
                Some(c) if s.store.community_member(&c.key, caller).await?.is_some() => {
                    Some(View::load(s, &c, caller).await?)
                }
                _ => None,
            };
            views.insert(skey.clone(), view);
        }
        let item = views
            .get(&skey)
            .and_then(Option::as_ref)
            .and_then(|v| Index::new(v).get_record(&uri));
        out.push(item.unwrap_or(not_found));
    }
    for view in views.values().flatten() {
        indexed(s, view).await?;
    }
    Ok(json!({ "records": out }))
}

#[derive(Deserialize)]
pub(crate) struct TimelineParams {
    key: Option<String>,
    actor: Option<String>,
    limit: Option<i64>,
    cursor: Option<String>,
}

const TIMELINE: &str = "tools.umbrae.community.getTimeline";

pub(crate) async fn get_timeline(
    s: &AppState,
    caller: &str,
    p: TimelineParams,
) -> XrpcResult<Value> {
    let limit = uapp::page_limit(p.limit)
        .ok_or_else(|| XrpcError::invalid_request("limit must be 1 to 100"))?;
    let secret = cursor_secret(s).await?;
    let after = open(&secret, caller, TIMELINE, p.cursor.as_deref())?;
    let communities = match &p.key {
        Some(k) => vec![readable(s, k, caller).await?],
        None => {
            let mut all = Vec::new();
            let mut after_key: Option<String> = None;
            loop {
                let page = s
                    .store
                    .member_communities(caller, after_key.as_deref(), 100)
                    .await?;
                let n = page.len();
                after_key = page.last().map(|(c, _)| c.key.clone());
                all.extend(page.into_iter().map(|(c, _)| c));
                if n < 100 {
                    break;
                }
            }
            all
        }
    };
    let mut views = Vec::new();
    for c in &communities {
        views.push(View::load(s, c, caller).await?);
    }
    let mut candidates = Vec::new();
    for v in &views {
        candidates.extend(indexed(s, v).await?.timeline(p.actor.as_deref()));
    }
    page(candidates, after, limit, &secret, caller, TIMELINE, "items")
}

#[derive(Deserialize)]
pub(crate) struct FeedPostsParams {
    feed: String,
    limit: Option<i64>,
    cursor: Option<String>,
}

const FEED_POSTS: &str = "tools.umbrae.community.getFeedPosts";

pub(crate) async fn get_feed_posts(
    s: &AppState,
    caller: &str,
    p: FeedPostsParams,
) -> XrpcResult<Value> {
    let limit = uapp::page_limit(p.limit)
        .ok_or_else(|| XrpcError::invalid_request("limit must be 1 to 100"))?;
    let feed = SpaceRecordUri::parse(&p.feed)
        .ok()
        .filter(|f| f.collection() == FEED)
        .ok_or_else(|| {
            XrpcError::invalid_request("feed must be a tools.umbrae.feed at:space URI")
        })?;
    let secret = cursor_secret(s).await?;
    let after = open(&secret, caller, FEED_POSTS, p.cursor.as_deref())?;
    let unknown = || XrpcError::named("UnknownFeed", "Feed not found");
    let c = match s.store.community_by_skey(feed.space().skey()).await? {
        Some(c) if s.store.community_member(&c.key, caller).await?.is_some() => c,
        _ => return Err(unknown()),
    };
    let view = View::load(s, &c, caller).await?;
    let ix = indexed(s, &view).await?;
    if !ix.feeds.contains_key(feed.to_string().as_str()) || !view.visible(&feed) {
        return Err(unknown());
    }
    let mut candidates = Vec::new();
    for (u, post) in &ix.posts {
        let Some(rec) = ix.by_uri.get(u) else {
            continue;
        };
        if !ix.shown(&rec.uri) || !ix.feed_shows(&rec.uri, post, &feed) {
            continue;
        }
        if let Some(pv) = ix.post_view(&rec.uri) {
            let pos = View::position(rec);
            let sort_at = pos.sort_at();
            candidates.push((pos, json!({"post": pv, "sortAt": sort_at})));
        }
    }
    page(
        candidates, after, limit, &secret, caller, FEED_POSTS, "items",
    )
}

fn open(
    secret: &[u8],
    caller: &str,
    method: &str,
    cursor: Option<&str>,
) -> XrpcResult<Option<uapp::Position>> {
    cursor
        .map(|c| {
            uapp::open_cursor(secret, caller, method, c)
                .ok_or_else(|| XrpcError::invalid_request("malformed cursor"))
        })
        .transpose()
}

/// One page of a list, newest first, after the cursor.
fn page(
    mut candidates: Vec<(uapp::Position, Value)>,
    after: Option<uapp::Position>,
    limit: usize,
    secret: &[u8],
    caller: &str,
    method: &str,
    field: &str,
) -> XrpcResult<Value> {
    candidates.sort_by(|a, b| b.0.cmp(&a.0));
    let page = uapp::fill_page(
        candidates
            .into_iter()
            .filter(|(pos, _)| after.as_ref().is_none_or(|c| pos.is_after(c)))
            .map(|(pos, v)| (pos, Some(v))),
        limit,
        usize::MAX,
    );
    let mut out = json!({ field: page.items });
    if let Some(next) = page.cursor
        && let Some(c) = uapp::cursor_string(secret, caller, method, &next)
    {
        out["cursor"] = json!(c);
    }
    Ok(out)
}

// ---------------------------------------------------------------- threads and interactions

impl Index<'_> {
    /// What stands for a post the viewer isn't shown: a block notice where
    /// only a block hides it, else the placeholder.
    fn stand_in(&self, uri: &SpaceRecordUri) -> Value {
        if self.referenced(uri) == ReferencedPost::Blocked {
            self.blocked_post(uri)
        } else {
            unavailable()
        }
    }

    fn parent_of(&self, uri: &str) -> Option<SpaceRecordUri> {
        let reply = self.posts.get(uri)?.reply.as_ref()?;
        hidden(&reply.parent.target).cloned()
    }

    /// The chain above `uri`, at most `height` ancestors: each shown, or a
    /// stand-in; it stops at a parent the app doesn't hold, itself a
    /// placeholder.
    fn parents(&self, uri: &str, height: i64) -> Option<Value> {
        if height == 0 {
            return None;
        }
        let parent = self.parent_of(uri)?;
        let p = parent.to_string();
        if !self.posts.contains_key(p.as_str()) {
            return Some(json!({ "post": unavailable() }));
        }
        let post = if self.shown(&parent) {
            self.post_view(&parent).unwrap_or_else(unavailable)
        } else {
            self.stand_in(&parent)
        };
        let mut node = json!({ "post": post });
        if let Some(above) = self.parents(&p, height - 1) {
            node["parent"] = above;
        }
        Some(node)
    }

    /// The replies under `uri`, `depth` levels, oldest first, at most
    /// [`uapp::MAX_REPLIES_PER_NODE`] per node. A reply the viewer isn't
    /// shown stays only as a stand-in holding visible replies of its own.
    fn replies_under(&self, uri: &str, depth: i64) -> (Vec<Value>, bool) {
        if depth == 0 {
            return (Vec::new(), false);
        }
        let mut children: Vec<&Rec> = self
            .replies
            .get(uri)
            .into_iter()
            .flatten()
            .filter_map(|u| self.by_uri.get(u).copied())
            .collect();
        children.sort_by_key(|r| View::position(r));
        let mut out = Vec::new();
        let mut more = false;
        for child in children {
            let (sub, sub_more) = self.replies_under(&child.uri_str, depth - 1);
            let post = if self.shown(&child.uri) {
                self.post_view(&child.uri)
            } else if !sub.is_empty() {
                Some(self.stand_in(&child.uri))
            } else {
                None
            };
            let Some(post) = post else { continue };
            if out.len() == uapp::MAX_REPLIES_PER_NODE {
                more = true;
                break;
            }
            let mut node = json!({ "post": post });
            if !sub.is_empty() {
                node["replies"] = json!(sub);
            }
            if sub_more {
                node["moreReplies"] = json!(true);
            }
            out.push(node);
        }
        (out, more)
    }

    fn thread(&self, uri: &SpaceRecordUri, depth: i64, height: i64) -> Option<Value> {
        let u = uri.to_string();
        if !self.posts.contains_key(u.as_str()) {
            return None;
        }
        if !self.shown(uri) {
            return (self.referenced(uri) == ReferencedPost::Blocked)
                .then(|| json!({ "post": self.blocked_post(uri) }));
        }
        let mut node = json!({ "post": self.post_view(uri)? });
        if let Some(p) = self.parents(&u, height) {
            node["parent"] = p;
        }
        let (replies, more) = self.replies_under(&u, depth);
        if !replies.is_empty() {
            node["replies"] = json!(replies);
        }
        if more {
            node["moreReplies"] = json!(true);
        }
        Some(node)
    }

    /// `listInteractions`' candidates on a shown subject: each position,
    /// with the item, or the block notice for a reply or quote only a block
    /// hides.
    fn interactions(
        &self,
        subject: &SpaceRecordUri,
        collection: Option<&str>,
    ) -> Vec<(uapp::Position, Result<Value, Value>)> {
        let s = subject.to_string();
        let wants = |c: &str| collection.is_none_or(|w| w == c);
        let mut out = Vec::new();
        if wants(POST) {
            let detached = |q: &SpaceRecordUri| {
                self.postgates
                    .get(&s)
                    .is_some_and(|g| g.disable_quotes || g.detached_embedding_uris.contains(q))
            };
            let replies = self
                .replies
                .get(&s)
                .into_iter()
                .flatten()
                .map(|u| (u, false));
            let quotes = self.quotes.get(&s).into_iter().flatten().map(|u| (u, true));
            let mut seen = HashSet::new();
            for (u, quote) in replies.chain(quotes) {
                let Some(rec) = self.by_uri.get(u) else {
                    continue;
                };
                if !seen.insert(*u) || (quote && detached(&rec.uri)) {
                    continue;
                }
                let pos = View::position(rec);
                if self.shown(&rec.uri) {
                    if let Some(pv) = self.post_view(&rec.uri) {
                        out.push((pos, Ok(pv)));
                    }
                } else if self.referenced(&rec.uri) == ReferencedPost::Blocked {
                    out.push((pos, Err(self.blocked_post(&rec.uri))));
                }
            }
        }
        let viewer = Some(self.view.viewer.as_str());
        if wants(LIKE) {
            for rec in self.likes.get(&s).into_iter().flatten() {
                if self.view.visible(&rec.uri)
                    && let Some(mut r) = self.record(rec)
                {
                    r["$type"] = json!(RECORD);
                    out.push((View::position(rec), Ok(r)));
                }
            }
        }
        if wants(REPOST) {
            for (rec, subj) in self.reposts.get(&s).into_iter().flatten() {
                let (Some(rs), Some(ss)) = (self.state_of(&rec.uri), self.state_of(subj)) else {
                    continue;
                };
                if access::can_view_repost(viewer, &rec.uri, rs, subj, ss, &self.view.ctx)
                    && let Some(mut r) = self.record(rec)
                {
                    r["$type"] = json!(RECORD);
                    out.push((View::position(rec), Ok(r)));
                }
            }
        }
        out
    }
}

/// The community `uri` is in, loaded for a member caller; `None` for one
/// the caller isn't a member of, or the app doesn't keep.
async fn view_for(s: &AppState, caller: &str, uri: &SpaceRecordUri) -> XrpcResult<Option<View>> {
    match s.store.community_by_skey(uri.space().skey()).await? {
        Some(c) if s.store.community_member(&c.key, caller).await?.is_some() => {
            Ok(Some(View::load(s, &c, caller).await?))
        }
        _ => Ok(None),
    }
}

fn record_not_found() -> XrpcError {
    XrpcError::named("RecordNotFound", "Record not found")
}

fn strict_uri(u: &str) -> XrpcResult<SpaceRecordUri> {
    SpaceRecordUri::parse(u).map_err(|_| XrpcError::invalid_request("not a strict at:space URI"))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ThreadParams {
    uri: String,
    depth: Option<i64>,
    parent_height: Option<i64>,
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
    let uri = strict_uri(&p.uri)?;
    let view = view_for(s, caller, &uri)
        .await?
        .ok_or_else(record_not_found)?;
    let thread = indexed(s, &view)
        .await?
        .thread(&uri, depth, height)
        .ok_or_else(record_not_found)?;
    Ok(json!({ "thread": thread }))
}

#[derive(Deserialize)]
pub(crate) struct InteractionsParams {
    subject: String,
    collection: Option<String>,
    limit: Option<i64>,
    cursor: Option<String>,
}

const INTERACTIONS: &str = "tools.umbrae.community.listInteractions";

pub(crate) async fn list_interactions(
    s: &AppState,
    caller: &str,
    p: InteractionsParams,
) -> XrpcResult<Value> {
    let limit = uapp::page_limit(p.limit)
        .ok_or_else(|| XrpcError::invalid_request("limit must be 1 to 100"))?;
    let secret = cursor_secret(s).await?;
    let after = open(&secret, caller, INTERACTIONS, p.cursor.as_deref())?;
    let subject = strict_uri(&p.subject)?;
    let view = view_for(s, caller, &subject)
        .await?
        .ok_or_else(record_not_found)?;
    let ix = indexed(s, &view).await?;
    if !ix.shown(&subject) {
        return Err(record_not_found());
    }
    let mut candidates = ix.interactions(&subject, p.collection.as_deref());
    candidates.sort_by(|a, b| b.0.cmp(&a.0));
    let mut blocked_seen = Vec::new();
    let page = uapp::fill_page(
        candidates
            .into_iter()
            .filter(|(pos, _)| after.as_ref().is_none_or(|c| pos.is_after(c)))
            .map(|(pos, item)| match item {
                Ok(v) => (pos, Some(v)),
                Err(notice) => {
                    blocked_seen.push((pos.clone(), notice));
                    (pos, None)
                }
            }),
        limit,
        usize::MAX,
    );
    // The block notices in the page's range: above the page's last item
    // when it has a cursor, everything left otherwise.
    let floor = match &page.cursor {
        Some(uapp::NextCursor::Plain(p) | uapp::NextCursor::Sealed(p)) => Some(p.clone()),
        None => None,
    };
    let blocked: Vec<Value> = blocked_seen
        .into_iter()
        .filter(|(pos, _)| floor.as_ref().is_none_or(|f| !pos.is_after(f)))
        .map(|(_, v)| v)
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

/// An index of a community, its posts' derived roots kept.
async fn indexed<'v>(s: &AppState, view: &'v View) -> XrpcResult<Index<'v>> {
    let ix = Index::new(view);
    s.store.keep_roots(&view.skey, &ix.new_roots()).await?;
    Ok(ix)
}

// ---------------------------------------------------------------- feed generators

#[derive(Deserialize)]
pub(crate) struct SkeletonParams {
    feed: String,
    limit: Option<i64>,
    cursor: Option<String>,
}

const SKELETON: &str = "tools.umbrae.feed.getFeedSkeleton";

/// Whether a post's value embeds a video (alone, or with a record).
fn has_video(value: &D) -> bool {
    let D::Map(m) = value else { return false };
    let Some(D::Map(embed)) = m.get("embed") else {
        return false;
    };
    let is_video = |e: &std::collections::BTreeMap<String, D>| matches!(e.get("$type"), Some(D::Text(t)) if t == "app.bsky.embed.video");
    is_video(embed) || matches!(embed.get("media"), Some(D::Map(media)) if is_video(media))
}

/// `tools.umbrae.feed.getFeedSkeleton` for a community's feed generator
/// that names this app: the community's posts the viewer is shown, newest
/// first (only video posts for a video generator).
pub(crate) async fn get_feed_skeleton(
    s: &AppState,
    caller: &str,
    p: SkeletonParams,
) -> XrpcResult<Value> {
    use locus_umbrae::umbrae_lexicons::FEED_GENERATOR;
    let limit = uapp::page_limit(p.limit)
        .ok_or_else(|| XrpcError::invalid_request("limit must be 1 to 100"))?;
    let secret = cursor_secret(s).await?;
    let after = open(&secret, caller, SKELETON, p.cursor.as_deref())?;
    let unknown = || XrpcError::named("UnknownFeed", "Feed not found");
    let feed = SpaceRecordUri::parse(&p.feed)
        .ok()
        .filter(|f| f.collection() == FEED_GENERATOR)
        .ok_or_else(unknown)?;
    let view = view_for(s, caller, &feed).await?.ok_or_else(unknown)?;
    let ix = indexed(s, &view).await?;
    let rec = *ix
        .by_uri
        .get(feed.to_string().as_str())
        .ok_or_else(unknown)?;
    let Ok(Some(Record::FeedGenerator(generator))) = validate_record(&rec.uri, &rec.value) else {
        return Err(unknown());
    };
    let state = ix.state_of(&feed).ok_or_else(unknown)?;
    if generator.service != super::app::service_ref(s)
        || !ucom::generator_service_ok(&generator, state)
        || !view.visible(&feed)
    {
        return Err(unknown());
    }
    let video_only =
        generator.content_mode.as_deref() == Some("app.bsky.feed.defs#contentModeVideo");
    let mut candidates = Vec::new();
    for u in ix.posts.keys() {
        let Some(r) = ix.by_uri.get(u) else { continue };
        if !ix.shown(&r.uri) || (video_only && !has_video(&D::Map(r.value.clone()))) {
            continue;
        }
        candidates.push((View::position(r), json!({ "post": r.uri_str })));
    }
    page(candidates, after, limit, &secret, caller, SKELETON, "feed")
}

// ---------------------------------------------------------------- notifications

/// A record-based notification for the viewer.
pub(crate) struct Notice<'v> {
    pub rec: &'v Rec,
    pub reason: &'static str,
    /// The viewer's own record acted on, never a root a record merely
    /// claims.
    pub subject: Option<String>,
    /// The notifying record's value as the viewer is served it.
    pub value: Value,
}

impl<'v> Index<'v> {
    /// The viewer's record-based notifications in this community, by the
    /// `umbrae` crate's rules (`space_notify_targets`,
    /// `record_notification_shown`, `new_post_shown`) and the app's gates:
    /// a reply a gate refuses or hides notifies nobody, and a quote its
    /// subject's postgate disables or detaches gives no `quote`. `level`
    /// is the viewer's new-post level and when it took effect (ms).
    pub fn notices(
        &self,
        level: locus_umbrae::umbrae::notify::NewPosts,
        level_at: i64,
    ) -> Vec<Notice<'v>> {
        use locus_umbrae::umbrae::notification::{record_notification_shown, space_notify_targets};
        use locus_umbrae::umbrae::private::NotifyReason;
        let me = self.view.viewer.as_str();
        let mut out = Vec::new();
        for rec in &self.view.records {
            let c = rec.uri.collection();
            if ![POST, LIKE, REPOST].contains(&c) || rec.uri.author() == me {
                continue;
            }
            let Some(state) = self.state_of(&rec.uri) else {
                continue;
            };
            let is_post = c == POST;
            if is_post && !self.shown(&rec.uri) {
                continue;
            }
            let root = is_post.then(|| self.root_of(&rec.uri_str));
            let target = space_notify_targets(&rec.uri, &rec.value, root.as_deref())
                .into_iter()
                .find(|t| t.recipient == me);
            let served = |root: Option<&str>| self.view.served(rec, root);
            match target {
                Some(t) => {
                    let (subject_shown, subject) = match &t.reason_subject {
                        Some(Target::Hidden(u)) => {
                            let shown = if u.collection() == POST {
                                self.shown(u)
                            } else {
                                self.view.visible(u)
                            };
                            (shown, Some(u.to_string()))
                        }
                        // A quote of a public post its postgate detaches (or
                        // whose postgate isn't known) gives no notification.
                        Some(Target::Public(p)) => (
                            t.reason != NotifyReason::Quote
                                || !self.public_detaches(&p.to_string()),
                            Some(p.to_string()),
                        ),
                        None => (true, None),
                    };
                    if t.reason == NotifyReason::Quote
                        && let Some(Target::Hidden(q)) = &t.reason_subject
                        && self.postgates.get(&q.to_string()).is_some_and(|g| {
                            g.disable_quotes || g.detached_embedding_uris.contains(&rec.uri)
                        })
                    {
                        continue;
                    }
                    if !record_notification_shown(
                        me,
                        &rec.uri,
                        state,
                        &self.view.ctx,
                        subject_shown,
                    ) {
                        continue;
                    }
                    let subject = if t.reason == NotifyReason::Mention {
                        None
                    } else {
                        subject
                    };
                    if let Some(value) = served(root.as_deref()) {
                        out.push(Notice {
                            rec,
                            reason: t.reason.as_str(),
                            subject,
                            value,
                        });
                    }
                }
                None if is_post => {
                    let Some(post) = self.posts.get(rec.uri_str.as_str()) else {
                        continue;
                    };
                    if View::position(rec).sort_at_ms < level_at
                        || !locus_umbrae::umbrae::notify::new_post_shown(
                            me,
                            &rec.uri,
                            post,
                            state,
                            &self.view.ctx,
                            level,
                            false,
                        )
                    {
                        continue;
                    }
                    if let Some(value) = served(root.as_deref()) {
                        out.push(Notice {
                            rec,
                            reason: NotifyReason::SubscribedPost.as_str(),
                            subject: None,
                            value,
                        });
                    }
                }
                None => {}
            }
        }
        out
    }
}

/// An index of a community, its posts' derived roots kept (for the
/// notification surface).
pub(crate) async fn index_of<'v>(s: &AppState, view: &'v View) -> XrpcResult<Index<'v>> {
    indexed(s, view).await
}
