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
    join_mode    TEXT NOT NULL DEFAULT 'invite'
                 CHECK (join_mode IN ('open', 'request', 'invite')),
    default_role TEXT NOT NULL DEFAULT 'writer'
                 CHECK (default_role IN ('reader', 'writer')),
    listed       BOOLEAN NOT NULL DEFAULT FALSE,
    labeler      TEXT,
    created_at   BIGINT NOT NULL
);

-- Accounts' standing in it: a member (a reader reads, a writer reads and
-- writes), a request to join, an invitation (with the role it offers), or
-- a removal. A moderator is a member. invited_by names the inviting
-- moderator only when they chose to be named. since is when the state was
-- set.
CREATE TABLE umbrae_community_member (
    key         TEXT NOT NULL,
    did         TEXT NOT NULL,
    state       TEXT NOT NULL
                CHECK (state IN ('member', 'requested', 'invited', 'removed')),
    role        TEXT NOT NULL CHECK (role IN ('reader', 'writer')),
    moderator   BOOLEAN NOT NULL DEFAULT FALSE,
    invited_by  TEXT,
    since       BIGINT NOT NULL,
    PRIMARY KEY (key, did)
);
CREATE INDEX umbrae_community_member_did ON umbrae_community_member (did, state);
CREATE INDEX umbrae_community_member_state ON umbrae_community_member (key, state, did);

-- Accounts whose private space this app serves.
CREATE TABLE umbrae_private_account (
    did            TEXT PRIMARY KEY,
    registered_at  BIGINT NOT NULL
);
