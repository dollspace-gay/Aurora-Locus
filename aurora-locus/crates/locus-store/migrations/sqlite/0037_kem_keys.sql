-- Each account's `#atproto_kem` key (P-256): the public did:key here, the
-- private key sealed in `secret` as `kem_key/<did>` (so key backups and
-- rewraps carry it). A key is written once and never replaced: a DID
-- document must never name a KEM key this PDS doesn't hold.
-- published_at: when this PDS saw or put it in the account's DID document.
-- unpublishable: why this PDS can't publish it itself ('did-web' for a
-- did:web it doesn't host, 'rotation-key-not-held', 'signing-key-not-held',
-- 'tombstoned').
CREATE TABLE kem_key (
    did            TEXT PRIMARY KEY NOT NULL,
    did_key        TEXT NOT NULL,
    created_at     INTEGER NOT NULL,
    published_at   INTEGER,
    unpublishable  TEXT
) STRICT;
CREATE INDEX kem_key_unpublished ON kem_key (did) WHERE published_at IS NULL;
