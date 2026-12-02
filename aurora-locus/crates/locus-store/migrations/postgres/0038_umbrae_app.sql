-- Locus as an Umbrae app (setting umbrae.app): the communities it manages
-- and the private accounts it serves.

-- A community: `{app, key}`, with the app being this PDS's #umbrae_app.
-- skey is community_skey(ref), the key of every member's community space,
-- for mapping a space back to its community.
CREATE TABLE umbrae_community (
    key          TEXT PRIMARY KEY,
    skey         TEXT NOT NULL UNIQUE,
    name         TEXT NOT NULL,
    description  TEXT NOT NULL DEFAULT '',
    join_mode    TEXT NOT NULL DEFAULT 'closed',
    listed       BOOLEAN NOT NULL DEFAULT FALSE,
    labeler      TEXT,
    created_at   BIGINT NOT NULL
);

-- Its members: a reader reads, a writer reads and writes. A moderator is
-- also a member.
CREATE TABLE umbrae_community_member (
    key        TEXT NOT NULL,
    did        TEXT NOT NULL,
    role       TEXT NOT NULL CHECK (role IN ('reader', 'writer')),
    moderator  BOOLEAN NOT NULL DEFAULT FALSE,
    added_at   BIGINT NOT NULL,
    PRIMARY KEY (key, did)
);
CREATE INDEX umbrae_community_member_did ON umbrae_community_member (did);

-- Accounts whose private space this app serves.
CREATE TABLE umbrae_private_account (
    did            TEXT PRIMARY KEY,
    registered_at  BIGINT NOT NULL
);
