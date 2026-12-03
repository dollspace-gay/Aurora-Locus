//! `tools.umbrae.space.putDelegations` at the Umbrae app: members hand it
//! their profile and block spaces with delegation tokens (the `umbrae`
//! crate's handoff rules). As a community app it takes only those two
//! kinds, and only from members of one of its communities; it syncs each
//! before answering `ok`, and keeps a copy only while its owner is a
//! member.

use std::sync::Arc;

use locus_umbrae::umbrae::handoff::{
    self, DelegationKind, DelegationStatus, Entry, Handoff, Held, MAX_ENTRIES, check_entry,
    community_app_takes, fold_entries,
};
use locus_umbrae::umbrae_core::SpaceRef;
use serde::Deserialize;
use serde_json::{Value, json};

use super::{app, appsync};
use crate::error::{XrpcError, XrpcResult};
use crate::state::AppState;

/// Ask for a fresh token this long before a credential lapses (seconds).
const MARGIN_S: i64 = 120;
/// With nothing wanted, call again within this (seconds).
const IDLE_S: i64 = 24 * 3600;
/// With something wanted, call again within this (seconds).
const SOON_S: i64 = 60;

#[derive(Deserialize)]
pub(crate) struct Input {
    delegations: Vec<EntryInput>,
}

#[derive(Deserialize)]
struct EntryInput {
    space: String,
    token: Option<String>,
    withdraw: Option<bool>,
}

fn now_s() -> i64 {
    locus_core::time::now_ms() / 1000
}

/// Whether `did` is a member, reader or writer, of any of this app's
/// communities.
async fn member_of_any(s: &AppState, did: &str) -> XrpcResult<bool> {
    Ok(!s.store.member_communities(did, None, 1).await?.is_empty())
}

pub(crate) async fn put_delegations(
    s: &Arc<AppState>,
    caller: &str,
    input: Input,
) -> XrpcResult<Value> {
    if input.delegations.len() > MAX_ENTRIES {
        return Err(XrpcError::invalid_request(format!(
            "at most {MAX_ENTRIES} delegations"
        )));
    }
    let entries: Vec<Entry> = input
        .delegations
        .into_iter()
        .map(|e| Entry {
            space: e.space,
            token: e.token,
            withdraw: e.withdraw,
        })
        .collect();
    let member = member_of_any(s, caller).await?;
    // As a private account's serving app, it takes the owner's profile
    // and block spaces too.
    let private = s.store.umbrae_private_registered(caller).await?;
    let mut results = Vec::new();
    for e in fold_entries(&entries) {
        let takes = |k: DelegationKind| {
            community_app_takes(k, member)
                || (private && matches!(k, DelegationKind::Profile | DelegationKind::Blocks))
        };
        let status = match check_entry(caller, e, takes, |_| false) {
            Err(st) => st,
            Ok(Handoff::Withdraw { space }) => {
                appsync::stop(s, &space.to_string()).await;
                DelegationStatus::Withdrawn
            }
            Ok(Handoff::Authorize { space, token }) => authorize(s, caller, &space, &token).await,
        };
        results.push(json!({"space": e.space, "status": status.as_str()}));
    }
    let wanted = if member || private {
        wanted(s, caller).await?
    } else {
        Vec::new()
    };
    let now = now_s();
    let held_due = s
        .store
        .synced_spaces_of(caller)
        .await?
        .into_iter()
        .filter(|r| r.delegated)
        .filter_map(|r| r.expires_at)
        .map(|e| e - MARGIN_S)
        .min();
    let call_again = if wanted.is_empty() {
        held_due.map_or(now + IDLE_S, |d| d.clamp(now + SOON_S, now + IDLE_S))
    } else {
        now + SOON_S
    };
    Ok(json!({
        "results": results,
        "wanted": wanted,
        "callAgainBy": locus_core::time::iso8601(call_again * 1000),
        "appClientId": app::client_id(s),
    }))
}

async fn authorize(
    s: &Arc<AppState>,
    caller: &str,
    space: &SpaceRef,
    token: &str,
) -> DelegationStatus {
    if !handoff::token_matches(token, caller, space, now_s()) {
        return DelegationStatus::Invalid;
    }
    let uri = space.to_string();
    match appsync::hand_over(s, space, token).await {
        Ok(()) => {
            let _ = s.store.clear_handoff_retry(&uri, Some(caller)).await;
            DelegationStatus::Ok
        }
        Err(e) => {
            let st = locus_umbrae::umbrae_sync::handoff_status(&e);
            if st == DelegationStatus::Unavailable {
                let _ = s.store.put_handoff_retry(&uri, caller).await;
            }
            st
        }
    }
}

/// The caller's `wanted`: its own profile and block spaces the app holds
/// whose credential is due, and its handoffs answered `unavailable` that
/// haven't landed.
async fn wanted(s: &AppState, caller: &str) -> XrpcResult<Vec<String>> {
    let retries = s.store.handoff_retries(caller).await?;
    let held = s.store.synced_spaces_of(caller).await?;
    let mut refs: Vec<(SpaceRef, Option<i64>, bool)> = Vec::new();
    for row in held.iter().filter(|r| r.delegated) {
        if let Ok(space) = SpaceRef::parse(&row.space) {
            refs.push((space, row.expires_at, retries.contains(&row.space)));
        }
    }
    for r in &retries {
        if !held.iter().any(|h| &h.space == r)
            && let Ok(space) = SpaceRef::parse(r)
        {
            refs.push((space, None, true));
        }
    }
    Ok(handoff::wanted(
        refs.iter().map(|(space, expires, in_flight)| Held {
            space,
            caller_may_delegate: true,
            caller_may_read: true,
            credential_expires_at: *expires,
            in_flight: *in_flight,
        }),
        now_s(),
        MARGIN_S,
    ))
}

/// After `did` left or was removed somewhere: once it's a member of none
/// of this app's communities, the app drops its profile and block spaces.
pub(crate) async fn after_departure(s: &AppState, did: &str) -> XrpcResult<()> {
    if member_of_any(s, did).await? || s.store.umbrae_private_registered(did).await? {
        return Ok(());
    }
    for row in s.store.synced_spaces_of(did).await? {
        if row.delegated {
            appsync::stop(s, &row.space).await;
        }
    }
    Ok(())
}
