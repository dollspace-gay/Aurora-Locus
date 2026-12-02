-- The Umbrae app's synced copies of the spaces it reads (communities'
-- writer spaces), kept with umbrae-sync. The credential for each space is
-- a secret (`umbrae/credential/<space>`), not a column.

-- A space the app syncs: where it got to (umbrae-sync's SpaceCursor, as
-- JSON), the notification registration's token, and its sync history (ms).
-- host_moved_at: when the authority's host last changed; missing_since:
-- when the host first answered SpaceNotFound after that; unserved: the copy
-- is kept but not shown; due: a host said it changed, sync it soon.
CREATE TABLE umbrae_synced_space (
    space            TEXT PRIMARY KEY NOT NULL,
    cursor           TEXT NOT NULL,
    notify_token     TEXT NOT NULL,
    expires_at       INTEGER,
    synced_at        INTEGER,
    full_at          INTEGER,
    host_moved_at    INTEGER,
    missing_since    INTEGER,
    unserved         INTEGER NOT NULL DEFAULT 0,
    due              INTEGER NOT NULL DEFAULT 0,
    created_at       INTEGER NOT NULL
) STRICT;

-- The records synced from each repo in the space: the value as DRISL
-- bytes, whether it passed Umbrae's checks (an invalid one is never shown),
-- and when the app first saw it.
CREATE TABLE umbrae_synced_record (
    space       TEXT NOT NULL,
    repo        TEXT NOT NULL,
    collection  TEXT NOT NULL,
    rkey        TEXT NOT NULL,
    cid         TEXT NOT NULL,
    value       BLOB NOT NULL,
    valid       INTEGER NOT NULL,
    first_seen  INTEGER NOT NULL,
    PRIMARY KEY (space, repo, collection, rkey)
) STRICT;
CREATE INDEX umbrae_synced_record_collection ON umbrae_synced_record (space, collection);
