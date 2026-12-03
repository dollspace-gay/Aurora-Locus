-- atproto spaces. A space is named by its ref, `at:space/{authority}/{type}/{skey}`.
-- Tables about a space as such (the space, its policy, members, writers and
-- notification registrations) belong to its authority, an account here.
-- Tables about one account's records in a space (its space repo) are keyed
-- by that account (`repo`), whoever the authority is.
-- Times are ms since the epoch.

-- The spaces whose authority is an account here. A deleted space keeps its
-- row (deleted_at set) as a tombstone, so it answers SpaceDeleted.
CREATE TABLE space (
    uri         TEXT PRIMARY KEY NOT NULL,
    authority   TEXT NOT NULL,
    type        TEXT NOT NULL,
    skey        TEXT NOT NULL,
    created_at  INTEGER NOT NULL,
    deleted_at  INTEGER
) STRICT;
CREATE INDEX space_authority ON space (authority, uri);
CREATE INDEX space_type ON space (type, uri) WHERE deleted_at IS NULL;

-- The policy a space is governed by (JSON, with its $type).
CREATE TABLE space_policy (
    uri          TEXT PRIMARY KEY NOT NULL,
    policy_json  TEXT NOT NULL
) STRICT;

-- The member list of a memberspace.
CREATE TABLE space_member (
    space   TEXT NOT NULL,
    did     TEXT NOT NULL,
    read    INTEGER NOT NULL,
    write   INTEGER NOT NULL,
    PRIMARY KEY (space, did)
) STRICT;

-- An account's repo in a space: its rev and its set hash (the 2048-byte
-- LtHash state; the commit's data is its SHA-256).
CREATE TABLE space_repo (
    repo      TEXT NOT NULL,
    space     TEXT NOT NULL,
    rev       TEXT NOT NULL,
    set_hash  BLOB NOT NULL,
    PRIMARY KEY (repo, space)
) STRICT;
CREATE INDEX space_repo_space ON space_repo (space);

-- The records of an account's space repo (DAG-CBOR in `value`).
CREATE TABLE space_record (
    repo          TEXT NOT NULL,
    space         TEXT NOT NULL,
    collection    TEXT NOT NULL,
    rkey          TEXT NOT NULL,
    cid           TEXT NOT NULL,
    value         BLOB NOT NULL,
    repo_rev      TEXT NOT NULL,
    indexed_at    INTEGER NOT NULL,
    takedown_ref  TEXT,
    PRIMARY KEY (repo, space, collection, rkey)
) STRICT;

-- The blobs a space record references. A blob's own row stays in `blob`.
CREATE TABLE space_record_blob (
    repo        TEXT NOT NULL,
    blob_cid    TEXT NOT NULL,
    space       TEXT NOT NULL,
    collection  TEXT NOT NULL,
    rkey        TEXT NOT NULL,
    PRIMARY KEY (repo, blob_cid, space, collection, rkey)
) STRICT;
CREATE INDEX space_record_blob_record ON space_record_blob (repo, space, collection, rkey);

-- The op log of an account's space repo, for listRepoOps. Ops sharing a
-- rev were written together; cid is null for a delete, prev for a create.
-- It isn't committed state and may be cleared.
CREATE TABLE space_oplog (
    repo        TEXT NOT NULL,
    space       TEXT NOT NULL,
    rev         TEXT NOT NULL,
    idx         INTEGER NOT NULL,
    collection  TEXT NOT NULL,
    rkey        TEXT NOT NULL,
    cid         TEXT,
    prev        TEXT,
    PRIMARY KEY (repo, space, rev, idx)
) STRICT;

-- A space's writers, as its authority last heard of them: the writer's
-- repo rev and commit data, under the space rev that recorded it.
-- removed_at marks a writer removed until it writes again.
CREATE TABLE space_writer (
    space       TEXT NOT NULL,
    did         TEXT NOT NULL,
    space_rev   TEXT NOT NULL,
    repo_rev    TEXT NOT NULL,
    data        BLOB NOT NULL,
    removed_at  INTEGER,
    PRIMARY KEY (space, did)
) STRICT;
CREATE INDEX space_writer_rev ON space_writer (space, space_rev);

-- Endpoints registered by authorizeSpaceSync for a space's notifications,
-- one per (endpoint, token).
CREATE TABLE space_notify_registration (
    space            TEXT NOT NULL,
    endpoint         TEXT NOT NULL,
    token            TEXT NOT NULL,
    expires_at       INTEGER NOT NULL,
    expiry_notified  INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (space, endpoint, token)
) STRICT;
CREATE INDEX space_notify_registration_expires ON space_notify_registration (expires_at);

-- notifyRepoUpdate calls to a remote authority still to be retried: the
-- latest state of one repo in one space.
CREATE TABLE space_repo_notify_retry (
    repo        TEXT NOT NULL,
    space       TEXT NOT NULL,
    repo_rev    TEXT NOT NULL,
    data        BLOB NOT NULL,
    attempts    INTEGER NOT NULL,
    retry_at    INTEGER NOT NULL,
    expires_at  INTEGER NOT NULL,
    PRIMARY KEY (repo, space)
) STRICT;
CREATE INDEX space_repo_notify_retry_at ON space_repo_notify_retry (retry_at);

-- Notices to syncers still to be retried (expiry and deletion notices).
CREATE TABLE space_syncer_notify_retry (
    space        TEXT NOT NULL,
    endpoint     TEXT NOT NULL,
    token        TEXT NOT NULL,
    notice_json  TEXT NOT NULL,
    attempts     INTEGER NOT NULL,
    retry_at     INTEGER NOT NULL,
    expires_at   INTEGER NOT NULL,
    PRIMARY KEY (space, endpoint, token)
) STRICT;
CREATE INDEX space_syncer_notify_retry_at ON space_syncer_notify_retry (retry_at);

-- Space credentials their authority revoked, kept until they'd expire.
CREATE TABLE space_revoked_credential (
    space       TEXT NOT NULL,
    jti         TEXT NOT NULL,
    expires_at  INTEGER NOT NULL,
    PRIMARY KEY (space, jti)
) STRICT;
CREATE INDEX space_revoked_credential_expires ON space_revoked_credential (expires_at);
