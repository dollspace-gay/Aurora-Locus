-- The Umbrae app's synced copies of the spaces it reads (communities'
-- writer spaces), kept with umbrae-sync. The credential for each space is
-- a secret (`umbrae/credential/<space>`), not a column.

-- A space the app syncs: where it got to (umbrae-sync's SpaceCursor, as
-- JSON), the notification registration's token, and its sync history (ms).
-- host_moved_at: when the authority's host last changed; missing_since:
-- when the host first answered SpaceNotFound after that; unserved: the copy
-- is kept but not shown; due: a host said it changed, sync it soon.
-- delegated: read on a member's delegation (a profile or block space), so
-- its credential is renewed only by the next handoff, never by the app
-- alone.
CREATE TABLE umbrae_synced_space (
    space            TEXT PRIMARY KEY,
    authority        TEXT NOT NULL,
    delegated        BOOLEAN NOT NULL DEFAULT FALSE,
    cursor           TEXT NOT NULL,
    notify_token     TEXT NOT NULL,
    expires_at       BIGINT,
    synced_at        BIGINT,
    full_at          BIGINT,
    host_moved_at    BIGINT,
    missing_since    BIGINT,
    unserved         BOOLEAN NOT NULL DEFAULT FALSE,
    due              BOOLEAN NOT NULL DEFAULT FALSE,
    created_at       BIGINT NOT NULL
);
CREATE INDEX umbrae_synced_space_authority ON umbrae_synced_space (authority);

-- Handoffs the app answered `unavailable` that haven't landed: listed in
-- the caller's `wanted` until a handoff for the space succeeds.
CREATE TABLE umbrae_handoff_retry (
    space   TEXT NOT NULL,
    caller  TEXT NOT NULL,
    at      BIGINT NOT NULL,
    PRIMARY KEY (space, caller)
);

-- The records synced from each repo in the space: the value as DRISL
-- bytes, whether it passed Umbrae's checks (an invalid one is never shown),
-- and when the app first saw it.
CREATE TABLE umbrae_synced_record (
    space       TEXT NOT NULL,
    repo        TEXT NOT NULL,
    collection  TEXT NOT NULL,
    rkey        TEXT NOT NULL,
    cid         TEXT NOT NULL,
    value       BYTEA NOT NULL,
    valid       BOOLEAN NOT NULL,
    first_seen  BIGINT NOT NULL,
    PRIMARY KEY (space, repo, collection, rkey)
);
CREATE INDEX umbrae_synced_record_collection ON umbrae_synced_record (space, collection);

-- Each community post's derived root (its parent's, up the chain the app
-- held), kept after the post goes, so a reply under a deleted parent stays
-- under its real root's gate. skey: the community spaces' key.
CREATE TABLE umbrae_post_root (
    uri   TEXT PRIMARY KEY,
    skey  TEXT NOT NULL,
    root  TEXT NOT NULL
);
CREATE INDEX umbrae_post_root_skey ON umbrae_post_root (skey);
