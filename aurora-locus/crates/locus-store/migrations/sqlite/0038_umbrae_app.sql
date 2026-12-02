-- Locus as an Umbrae app (setting umbrae.app): the communities it manages
-- and the private accounts it serves.

-- A community: `{app, key}`, with the app being this PDS's #umbrae_app.
-- skey is community_skey(ref), the key of every member's community space,
-- for mapping a space back to its community.
CREATE TABLE umbrae_community (
    key          TEXT PRIMARY KEY NOT NULL,
    skey         TEXT NOT NULL UNIQUE,
    name         TEXT NOT NULL,
    description  TEXT NOT NULL DEFAULT '',
    join_mode    TEXT NOT NULL DEFAULT 'closed',
    listed       INTEGER NOT NULL DEFAULT 0,
    labeler      TEXT,
    created_at   INTEGER NOT NULL
) STRICT;

-- Its members: a reader reads, a writer reads and writes. A moderator is
-- also a member.
CREATE TABLE umbrae_community_member (
    key        TEXT NOT NULL,
    did        TEXT NOT NULL,
    role       TEXT NOT NULL CHECK (role IN ('reader', 'writer')),
    moderator  INTEGER NOT NULL DEFAULT 0,
    added_at   INTEGER NOT NULL,
    PRIMARY KEY (key, did)
) STRICT;
CREATE INDEX umbrae_community_member_did ON umbrae_community_member (did);

-- Accounts whose private space this app serves.
CREATE TABLE umbrae_private_account (
    did            TEXT PRIMARY KEY NOT NULL,
    registered_at  INTEGER NOT NULL
) STRICT;
