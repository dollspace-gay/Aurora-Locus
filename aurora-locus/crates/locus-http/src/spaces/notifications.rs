//! `tools.umbrae.notification.*` at the Umbrae app, for the communities it
//! manages: record notifications decided live from the synced copies
//! (`community_posts::Index::notices`), and the membership rows (join
//! requests to moderators, invitations, approvals). Checked again on every
//! call; read or unread by the caller's `seenAt` at this app.

use locus_umbrae::umbrae::app as uapp;
use locus_umbrae::umbrae::notify::NewPosts;
use locus_umbrae::umbrae_core::Value as D;
use serde::Deserialize;
use serde_json::{Value, json};

use super::app;
use super::community_posts::index_of;
use super::community_read::{View, cursor_secret};
use crate::error::{XrpcError, XrpcResult};
use crate::state::AppState;

const LIST: &str = "tools.umbrae.notification.listNotifications";
/// A record is unread when first seen after seenAt and created no more
/// than this before it.
const CREATED_SLACK_MS: i64 = 3600 * 1000;
/// A new-post level is asked for again within this.
const LEVEL_DAYS: i64 = 7;
/// And read as off this long after that, if not sent again.
const LEVEL_GRACE_MS: i64 = 24 * 3600 * 1000;
/// Communities read per caller.
const COMMUNITIES_MAX: i64 = 1000;

struct Item {
    pos: uapp::Position,
    reason: &'static str,
    unread: bool,
    value: Value,
}

fn iso(ms: i64) -> String {
    locus_core::time::iso8601(ms)
}

/// Every notification the caller has at this app now, newest first.
async fn items(s: &AppState, caller: &str) -> XrpcResult<Vec<Item>> {
    let now = locus_core::time::now_ms();
    let seen = s.store.umbrae_seen(caller).await?;
    let (level, level_at) = match s.store.post_level(caller, now).await? {
        Some((l, at)) => (NewPosts::parse(Some(&l)), at),
        None => (NewPosts::Off, i64::MAX),
    };
    let me = app::service_ref(s);
    let communities = s
        .store
        .member_communities(caller, None, COMMUNITIES_MAX)
        .await?;
    let mut out = Vec::new();
    let row_unread = |at: i64| seen.is_none_or(|s| at > s);
    for (c, (_, moderator)) in &communities {
        let community = json!({"app": me, "key": c.key});
        let view = View::load(s, c, caller).await?;
        let ix = index_of(s, &view).await?;
        for n in ix.notices(level, level_at) {
            let pos = View::position(n.rec);
            let created = match n.rec.value.get("createdAt") {
                Some(D::Text(t)) => locus_core::time::parse_rfc3339_ms(t),
                _ => None,
            };
            let unread = seen.is_none_or(|s| {
                n.rec.first_seen > s && created.is_none_or(|c| c >= s - CREATED_SLACK_MS)
            });
            let mut v = json!({
                "uri": n.rec.uri_str, "cid": n.rec.cid, "author": {"did": n.rec.uri.author()},
                "reason": n.reason, "record": n.value, "community": community,
                "isRead": !unread, "indexedAt": pos.sort_at(),
            });
            if let Some(subj) = n.subject {
                v["reasonSubject"] = json!(subj);
            }
            out.push(Item {
                pos,
                reason: n.reason,
                unread,
                value: v,
            });
        }
        // Join requests, to each current moderator, while they're pending.
        if *moderator {
            let requests = s
                .store
                .community_standings(&c.key, "requested", None, COMMUNITIES_MAX)
                .await?;
            for (did, st) in requests {
                out.push(row(
                    "join-request",
                    &c.key,
                    &did,
                    st.since,
                    row_unread(st.since),
                    json!({"author": {"did": did}, "community": community, "communityName": c.name}),
                ));
            }
        }
    }
    // Approvals, while the account is still a member.
    for (key, at) in s.store.approval_notices(caller).await? {
        if let Some((c, _)) = communities.iter().find(|(c, _)| c.key == key) {
            out.push(row(
                "join-approved",
                &key,
                caller,
                at,
                row_unread(at),
                json!({"community": {"app": me, "key": key}, "communityName": c.name}),
            ));
        }
    }
    // Invitations, with where they stand.
    for (key, role, by, state, at, updated) in s.store.invite_notices(caller).await? {
        let Some(c) = s.store.community(&key).await? else {
            continue;
        };
        let mut extra =
            json!({"community": {"app": me, "key": key}, "communityName": c.name, "role": role});
        if let Some(by) = by {
            extra["author"] = json!({"did": by});
        }
        if state != "pending" {
            extra["inviteState"] = json!(state);
        }
        if let Some(u) = updated {
            extra["updatedAt"] = json!(iso(u));
        }
        out.push(row("invite", &key, caller, at, row_unread(at), extra));
    }
    // Private spaces.
    for n in super::private::notes(s, caller).await? {
        let unread = match n.record_times {
            Some((first_seen, created)) => {
                !locus_umbrae::umbrae::private::is_read(created, first_seen, seen)
            }
            None => row_unread(n.at),
        };
        let mut v = n.value;
        v["isRead"] = json!(!unread);
        v["indexedAt"] = json!(iso(n.at));
        out.push(Item {
            pos: uapp::Position {
                sort_at_ms: n.at,
                uri: n.key,
            },
            reason: n.reason,
            unread,
            value: v,
        });
    }
    out.sort_by(|a, b| b.pos.cmp(&a.pos));
    Ok(out)
}

/// A membership row: keyed by its reason, community and account.
fn row(reason: &'static str, key: &str, did: &str, at: i64, unread: bool, extra: Value) -> Item {
    let mut v = json!({"reason": reason, "isRead": !unread, "indexedAt": iso(at)});
    if let (Value::Object(o), Value::Object(e)) = (&mut v, extra) {
        o.extend(e);
    }
    Item {
        pos: uapp::Position {
            sort_at_ms: at,
            uri: format!("{reason}|{key}|{did}"),
        },
        reason,
        unread,
        value: v,
    }
}

#[derive(Deserialize)]
pub(crate) struct ListParams {
    limit: Option<i64>,
    cursor: Option<String>,
}

pub(crate) async fn list_notifications(
    s: &AppState,
    caller: &str,
    uri: &axum::http::Uri,
    p: ListParams,
) -> XrpcResult<Value> {
    let limit = uapp::page_limit(p.limit)
        .ok_or_else(|| XrpcError::invalid_request("limit must be 1 to 100"))?;
    let reasons: Vec<String> = url::form_urlencoded::parse(uri.query().unwrap_or("").as_bytes())
        .filter(|(k, _)| k == "reasons")
        .map(|(_, v)| v.into_owned())
        .collect();
    let secret = cursor_secret(s).await?;
    let after = match &p.cursor {
        Some(c) => Some(
            uapp::open_cursor(&secret, caller, LIST, c)
                .ok_or_else(|| XrpcError::invalid_request("malformed cursor"))?,
        ),
        None => None,
    };
    let all = items(s, caller).await?;
    let page = uapp::fill_page(
        all.into_iter()
            .filter(|i| reasons.is_empty() || reasons.iter().any(|r| r == i.reason))
            .filter(|i| after.as_ref().is_none_or(|c| i.pos.is_after(c)))
            .map(|i| (i.pos, Some(i.value))),
        limit,
        usize::MAX,
    );
    let mut out = json!({ "notifications": page.items });
    if let Some(next) = page.cursor
        && let Some(c) = uapp::cursor_string(&secret, caller, LIST, &next)
    {
        out["cursor"] = json!(c);
    }
    if let Some(seen) = s.store.umbrae_seen(caller).await? {
        out["seenAt"] = json!(iso(seen));
    }
    Ok(out)
}

pub(crate) async fn get_unread_count(s: &AppState, caller: &str) -> XrpcResult<Value> {
    let all = items(s, caller).await?;
    let n = uapp::count_unread(all.into_iter().map(|i| Some(i.unread)), usize::MAX);
    let mut out = json!({ "count": n.count });
    if n.lower_bound {
        out["lowerBound"] = json!(true);
    }
    Ok(out)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SeenInput {
    seen_at: String,
}

pub(crate) async fn update_seen(s: &AppState, caller: &str, p: SeenInput) -> XrpcResult<Value> {
    let at = locus_core::time::parse_rfc3339_ms(&p.seen_at)
        .ok_or_else(|| XrpcError::invalid_request("seenAt must be a datetime"))?;
    let at = at.min(locus_core::time::now_ms());
    s.store.set_umbrae_seen(caller, at).await?;
    Ok(json!({}))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PrefsInput {
    new_posts: Option<String>,
}

pub(crate) async fn put_preferences(
    s: &AppState,
    caller: &str,
    p: PrefsInput,
) -> XrpcResult<Value> {
    let level = NewPosts::parse(p.new_posts.as_deref());
    let now = locus_core::time::now_ms();
    let again = now + LEVEL_DAYS * 24 * 3600 * 1000;
    // Nothing a level could cover: no community here.
    if !s
        .store
        .member_communities(caller, None, 1)
        .await?
        .is_empty()
    {
        s.store
            .put_post_level(caller, level.as_str(), again + LEVEL_GRACE_MS)
            .await?;
    }
    Ok(json!({ "callAgainBy": iso(again) }))
}
