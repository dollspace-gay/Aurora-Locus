//! Hidden profiles at the Umbrae app (`tools.umbrae.actor.getProfile`,
//! `getProfileBlob`): a member's profile, handed over with
//! `putDelegations`, shown by the `umbrae` crate's rules
//! (`can_view_profile`) to viewers in one of the audiences it lists that
//! this app can answer for: its own communities, and everyone it admits.
//! Followers and group audiences grant nothing here, since the app holds
//! neither space. The audience list goes to the owner alone.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;

use axum::response::Response;
use locus_umbrae::umbrae::access::SpaceState;
use locus_umbrae::umbrae::community::Role;
use locus_umbrae::umbrae::profile::{self as uprof, AudienceSource};
use locus_umbrae::umbrae_core::cid::Cid;
use locus_umbrae::umbrae_core::{SpaceRecordUri, SpaceRef, Value as D};
use locus_umbrae::umbrae_lexicons::{
    Audience, BSKY_STATUS, CommunityRef, PROFILE, PROFILE_SKEY, Profile, Record, SELF_RKEY,
    SPACE_TYPE, Status, validate_record,
};
use serde::Deserialize;
use serde_json::{Value, json};

use super::app;
use super::community_read::{Ctx, decode, fetch_blob};
use crate::error::{XrpcError, XrpcResult};
use crate::state::AppState;

/// How long a status without `durationMinutes` shows.
const STATUS_MINUTES: i64 = 4 * 60;

type Map = BTreeMap<String, D>;

/// The audiences this app answers for: its communities' members (owner
/// and viewer, looked up ahead), and everyone it admits.
struct Audiences {
    roles: HashMap<(String, String), Role>,
    /// The viewer passes the owner's private-account rules here.
    private_ok: bool,
}

impl AudienceSource for Audiences {
    fn state(&self, _: &SpaceRef) -> Option<&SpaceState> {
        None
    }

    fn admits(&self, _: &str) -> bool {
        true
    }

    fn private_viewer(&self, _owner: &str, _viewer: &str) -> bool {
        self.private_ok
    }

    fn community_member(&self, community: &CommunityRef, did: &str) -> Option<Role> {
        self.roles
            .get(&(community.key().to_owned(), did.to_owned()))
            .copied()
    }
}

/// A member's profile as the app holds it.
struct Held {
    space: SpaceRef,
    state: SpaceState,
    profile_uri: SpaceRecordUri,
    profile: Profile,
    profile_value: Map,
    status: Option<(SpaceRecordUri, Status, Map)>,
}

async fn held(s: &AppState, owner: &str) -> XrpcResult<Option<Held>> {
    let Ok(space) = SpaceRef::new(owner, SPACE_TYPE, PROFILE_SKEY) else {
        return Ok(None);
    };
    let uri = space.to_string();
    if !s
        .store
        .synced_space(&uri)
        .await?
        .is_some_and(|r| r.delegated && !r.unserved)
    {
        return Ok(None);
    }
    let records: Vec<(locus_store::spaces::SyncedRecord, Map)> = s
        .store
        .synced_records(&uri, Some(owner))
        .await?
        .into_iter()
        .filter(|r| r.valid)
        .filter_map(|r| decode(&r.value).map(|m| (r, m)))
        .collect();
    let state = SpaceState::from_authority_records(
        space.clone(),
        records
            .iter()
            .map(|(r, m)| (r.collection.as_str(), r.rkey.as_str(), m)),
    );
    let at = |collection: &str| {
        records
            .iter()
            .find(|(r, _)| r.collection == collection && r.rkey == SELF_RKEY)
            .and_then(|(_, m)| {
                let u = SpaceRecordUri::new(space.clone(), owner, collection, SELF_RKEY).ok()?;
                Some((u, m.clone()))
            })
    };
    let Some((profile_uri, profile_value)) = at(PROFILE) else {
        return Ok(None);
    };
    let Ok(Some(Record::Profile(profile))) = validate_record(&profile_uri, &profile_value) else {
        return Ok(None);
    };
    let status = at(BSKY_STATUS).and_then(|(u, m)| match validate_record(&u, &m) {
        Ok(Some(Record::Status(st))) => Some((u, *st, m)),
        _ => None,
    });
    Ok(Some(Held {
        space,
        state,
        profile_uri,
        profile: *profile,
        profile_value,
        status,
    }))
}

/// What the viewer may see of `owner`'s profile, with the context to
/// decide its blobs.
struct Seen {
    held: Held,
    audiences: Audiences,
    ctx: Ctx,
    status_shown: bool,
}

async fn seen(s: &AppState, viewer: &str, owner: &str) -> XrpcResult<Option<Seen>> {
    let Some(held) = held(s, owner).await? else {
        return Ok(None);
    };
    let me = app::service_ref(s);
    let mut roles = HashMap::new();
    for a in held.profile.audiences.iter().flatten() {
        if let Audience::Community(c) = a
            && c.app() == me
        {
            for did in [viewer, owner] {
                if let Some((role, _)) = s.store.community_member(c.key(), did).await? {
                    let role = if role == "writer" {
                        Role::Writer
                    } else {
                        Role::Reader
                    };
                    roles.insert((c.key().to_owned(), did.to_owned()), role);
                }
            }
        }
    }
    // The private audience: whoever passes the owner's rules, where this
    // app serves the owner's private space.
    let lists_private = held
        .profile
        .audiences
        .iter()
        .flatten()
        .any(|a| matches!(a, Audience::Private));
    let private_ok = lists_private
        && match super::private::owner(s, owner).await? {
            Some(o) => {
                let i = super::private::Inputs::load(s, &o, &[viewer.to_owned()]).await?;
                super::private::allowed(&o, viewer, &i)
            }
            None => false,
        };
    let audiences = Audiences { roles, private_ok };
    let ctx = Ctx::load(s, &BTreeSet::from([viewer.to_owned(), owner.to_owned()])).await?;
    if !uprof::can_view_profile(
        Some(viewer),
        &held.profile_uri,
        &held.profile,
        &held.state,
        &audiences,
        &ctx,
    ) {
        return Ok(None);
    }
    let now = locus_core::time::iso8601(locus_core::time::now_ms());
    let status_shown = held.status.as_ref().is_some_and(|(u, st, _)| {
        uprof::can_view_status(
            Some(viewer),
            u,
            st,
            &held.profile_uri,
            &held.profile,
            &held.state,
            &audiences,
            &ctx,
            &now,
            STATUS_MINUTES,
        )
    });
    Ok(Some(Seen {
        held,
        audiences,
        ctx,
        status_shown,
    }))
}

fn profile_not_found() -> XrpcError {
    XrpcError::named("ProfileNotFound", "Profile not found")
}

#[derive(Deserialize)]
pub(crate) struct ProfileParams {
    actor: String,
}

pub(crate) async fn get_profile(s: &AppState, caller: &str, p: ProfileParams) -> XrpcResult<Value> {
    let seen = seen(s, caller, &p.actor)
        .await?
        .ok_or_else(profile_not_found)?;
    let mut profile = seen.held.profile_value.clone();
    if caller != p.actor {
        profile.remove("audiences");
    }
    let mut out = json!({
        "did": p.actor,
        "profile": locus_umbrae::drisl_to_json(&D::Map(profile)),
    });
    if seen.status_shown
        && let Some((_, _, m)) = &seen.held.status
    {
        out["status"] = locus_umbrae::drisl_to_json(&D::Map(m.clone()));
    }
    Ok(out)
}

#[derive(Deserialize)]
pub(crate) struct ProfileBlobParams {
    actor: String,
    cid: String,
}

pub(crate) async fn get_profile_blob(
    s: &Arc<AppState>,
    caller: &str,
    p: ProfileBlobParams,
) -> XrpcResult<Response> {
    let seen = seen(s, caller, &p.actor)
        .await?
        .ok_or_else(profile_not_found)?;
    let blob_not_found = || XrpcError::named("BlobNotFound", "Blob not found");
    let cid = Cid::parse(&p.cid).map_err(|_| blob_not_found())?;
    let h = &seen.held;
    let of_profile = uprof::can_view_profile_blob(
        Some(caller),
        &cid,
        &h.profile_uri,
        &h.profile,
        &h.state,
        &seen.audiences,
        &seen.ctx,
    );
    let of_status = seen.status_shown
        && h.status
            .as_ref()
            .is_some_and(|(_, st, _)| st.blobs().any(|b| b.cid == cid));
    if !of_profile && !of_status {
        return Err(blob_not_found());
    }
    fetch_blob(s, &h.space, &p.actor, &p.cid)
        .await
        .ok_or_else(blob_not_found)
}
