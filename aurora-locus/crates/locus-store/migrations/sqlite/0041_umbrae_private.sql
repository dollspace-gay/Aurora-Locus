-- Private accounts at the Umbrae app: follow requests and unfollows, the
-- app's own state, kept in its own order of events (ms of its clock).

-- A pending follow request from `did` to private account `owner`.
CREATE TABLE umbrae_follow_request (
    owner  TEXT NOT NULL,
    did    TEXT NOT NULL,
    at     INTEGER NOT NULL,
    PRIMARY KEY (owner, did)
) STRICT;

-- An account's unfollow of `owner`: standing (none of its approvals
-- count), or requested again at `at` (only approvals first seen after it
-- count).
CREATE TABLE umbrae_unfollow (
    owner  TEXT NOT NULL,
    did    TEXT NOT NULL,
    state  TEXT NOT NULL CHECK (state IN ('standing', 'requested')),
    at     INTEGER NOT NULL,
    PRIMARY KEY (owner, did)
) STRICT;

-- A request the app dropped because an approval counted: the follower's
-- follow-approved row.
CREATE TABLE umbrae_follow_approved (
    owner  TEXT NOT NULL,
    did    TEXT NOT NULL,
    at     INTEGER NOT NULL,
    PRIMARY KEY (owner, did)
) STRICT;

-- Records tools.umbrae.private.move left where they were because the other
-- side refused them, so later calls move past them.
CREATE TABLE umbrae_move_refused (
    did         TEXT NOT NULL,
    direction   TEXT NOT NULL CHECK (direction IN ('private', 'public')),
    collection  TEXT NOT NULL,
    rkey        TEXT NOT NULL,
    PRIMARY KEY (did, direction, collection, rkey)
) STRICT;
