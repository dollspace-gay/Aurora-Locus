-- The Umbrae app's notifications (tools.umbrae.notification.*): what a
-- record notifies is decided live from the synced copies; these keep what
-- can't be: each caller's seenAt, invitations and approvals as they
-- stand, and each caller's new-post level. Times are ms.

CREATE TABLE umbrae_seen (
    did      TEXT PRIMARY KEY NOT NULL,
    seen_at  INTEGER NOT NULL
) STRICT;

-- An invitation, kept with where it stands after it's answered or
-- withdrawn. invited_by: the inviting moderator, only when named.
CREATE TABLE umbrae_invite_notice (
    key         TEXT NOT NULL,
    did         TEXT NOT NULL,
    role        TEXT NOT NULL,
    invited_by  TEXT,
    state       TEXT NOT NULL
                CHECK (state IN ('pending', 'joined', 'declined', 'withdrawn')),
    at          INTEGER NOT NULL,
    updated_at  INTEGER,
    PRIMARY KEY (key, did)
) STRICT;
CREATE INDEX umbrae_invite_notice_did ON umbrae_invite_notice (did);

-- A join request a moderator accepted.
CREATE TABLE umbrae_approval_notice (
    key  TEXT NOT NULL,
    did  TEXT NOT NULL,
    at   INTEGER NOT NULL,
    PRIMARY KEY (key, did)
) STRICT;
CREATE INDEX umbrae_approval_notice_did ON umbrae_approval_notice (did);

-- A caller's new-post level (off, groups, all), received at `at`, read
-- as off after expires_at.
CREATE TABLE umbrae_post_level (
    did         TEXT PRIMARY KEY NOT NULL,
    level       TEXT NOT NULL,
    at          INTEGER NOT NULL,
    expires_at  INTEGER NOT NULL
) STRICT;
