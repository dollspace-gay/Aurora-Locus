//! atproto spaces storage: spaces whose authority is an account here (the
//! space, its policy, its tombstone), and every account's space repos (the
//! repo state, its records, their blob links and the op log).
//!
//! Space data never touches the public repo: none of this writes blocks,
//! the record index or the outbox, so nothing here reaches the firehose or
//! the public sync routes.
//!
//! Space refs and CIDs are stored as strings, the set hash as its 2048
//! bytes. Writes to one space repo run inside a [`Tx`] holding
//! [`Tx::lock_space_repo`], so a write's records, op log and repo state
//! land together.

use locus_core::CoreResult;

use crate::{PG_NOW_MS, SQLITE_NOW_MS, Store, Tx, db_err};

/// Advisory-lock class for per-space-repo serialization on Postgres.
const SPACE_REPO_LOCK_CLASS: i32 = 0x5350_4352; // "SPCR"

/// The SQLite text of a query written with Postgres's `$n` placeholders.
fn lite(pg: &str) -> String {
    pg.replace('$', "?").replace(PG_NOW_MS, SQLITE_NOW_MS)
}

macro_rules! on_tx {
    ($self:expr, $pg:expr, |$q:ident, $ex:ident| $body:expr) => {{
        let pg: String = $pg.into();
        match $self {
            Tx::Sqlite(t) => {
                let sqlite = lite(&pg);
                let $q = sqlx::AssertSqlSafe::<&str>(&sqlite);
                let $ex = &mut **t;
                $body
            }
            Tx::Postgres(t) => {
                let $q = sqlx::AssertSqlSafe::<&str>(&pg);
                let $ex = &mut **t;
                $body
            }
        }
    }};
}

macro_rules! on_pool {
    ($self:expr, $pg:expr, |$q:ident, $ex:ident| $body:expr) => {{
        let pg: String = $pg.into();
        match $self {
            Store::Sqlite(p) => {
                let sqlite = lite(&pg);
                let $q = sqlx::AssertSqlSafe::<&str>(&sqlite);
                let $ex = p;
                $body
            }
            Store::Postgres(p) => {
                let $q = sqlx::AssertSqlSafe::<&str>(&pg);
                let $ex = p;
                $body
            }
        }
    }};
}

/// A space whose authority is an account here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Space {
    pub uri: String,
    pub authority: String,
    pub space_type: String,
    pub skey: String,
    pub created_at: i64,
    /// Set once the space is deleted: the row stays as its tombstone.
    pub deleted_at: Option<i64>,
}

type SpaceRow = (String, String, String, String, i64, Option<i64>);

impl From<SpaceRow> for Space {
    fn from((uri, authority, space_type, skey, created_at, deleted_at): SpaceRow) -> Self {
        Self {
            uri,
            authority,
            space_type,
            skey,
            created_at,
            deleted_at,
        }
    }
}

/// An account's repo in a space.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpaceRepo {
    pub rev: String,
    /// The 2048-byte set hash state.
    pub set_hash: Vec<u8>,
}

/// A record of a space repo.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpaceRecord {
    pub collection: String,
    pub rkey: String,
    pub cid: String,
    /// DAG-CBOR.
    pub value: Vec<u8>,
    pub repo_rev: String,
    pub takedown_ref: Option<String>,
}

type RecordRow = (String, String, String, Vec<u8>, String, Option<String>);

impl From<RecordRow> for SpaceRecord {
    fn from((collection, rkey, cid, value, repo_rev, takedown_ref): RecordRow) -> Self {
        Self {
            collection,
            rkey,
            cid,
            value,
            repo_rev,
            takedown_ref,
        }
    }
}

/// A record to write into a space repo.
#[derive(Debug, Clone, Copy)]
pub struct PutSpaceRecord<'a> {
    pub collection: &'a str,
    pub rkey: &'a str,
    pub cid: &'a str,
    /// DAG-CBOR.
    pub value: &'a [u8],
    pub repo_rev: &'a str,
    /// The CIDs of the blobs it references.
    pub blobs: &'a [String],
}

/// One entry of a space repo's op log. `cid` is None for a delete, `prev`
/// None for a create.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpaceOp {
    pub collection: String,
    pub rkey: String,
    pub cid: Option<String>,
    pub prev: Option<String>,
}

/// A writer-set row: (did, space rev, repo rev, data, removed).
pub type WriterRow = (String, String, String, Vec<u8>, bool);
/// A queued write notice: (repo, space, rev, data, attempts, expires at).
pub type RepoNotifyRow = (String, String, String, Vec<u8>, i64, i64);
/// A queued syncer notice: (space, endpoint, token, notice, attempts,
/// expires at).
pub type SyncerNoticeRow = (String, String, String, String, i64, i64);

/// (rev, idx, collection, rkey, cid, prev)
type OpRow = (String, i64, String, String, Option<String>, Option<String>);

/// A logged op with its place in the log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoggedSpaceOp {
    pub rev: String,
    pub idx: i64,
    pub op: SpaceOp,
}

const SPACE_COLS: &str = "uri, authority, type, skey, created_at, deleted_at";
const RECORD_COLS: &str = "collection, rkey, cid, value, repo_rev, takedown_ref";

impl Tx {
    // ------------------------------------------------------------ spaces

    /// Records a new space and its policy. Fails (a storage error on the
    /// primary key) if the ref was ever used here, tombstone included.
    pub async fn create_space(&mut self, space: &Space, policy_json: &str) -> CoreResult<()> {
        // A deleted space's ref can be used again (as the reference): its
        // tombstone comes back to life.
        on_tx!(
            self,
            format!(
                "INSERT INTO space ({SPACE_COLS}) VALUES ($1, $2, $3, $4, $5, NULL) \
                 ON CONFLICT (uri) DO UPDATE SET deleted_at = NULL"
            ),
            |q, ex| sqlx::query(q)
                .bind(&space.uri)
                .bind(&space.authority)
                .bind(&space.space_type)
                .bind(&space.skey)
                .bind(space.created_at)
                .execute(ex)
                .await
                .map(|_| ())
                .map_err(db_err)
        )?;
        self.set_space_policy(&space.uri, policy_json).await
    }

    /// A space by its ref, tombstones included, locked for the rest of the
    /// transaction on Postgres.
    pub async fn space_for_update(&mut self, uri: &str) -> CoreResult<Option<Space>> {
        let sql = format!("SELECT {SPACE_COLS} FROM space WHERE uri = $1");
        let row: Option<SpaceRow> = match self {
            Tx::Sqlite(t) => {
                sqlx::query_as(sqlx::AssertSqlSafe(lite(&sql)))
                    .bind(uri)
                    .fetch_optional(&mut **t)
                    .await
            }
            Tx::Postgres(t) => {
                sqlx::query_as(sqlx::AssertSqlSafe(format!("{sql} FOR UPDATE")))
                    .bind(uri)
                    .fetch_optional(&mut **t)
                    .await
            }
        }
        .map_err(db_err)?;
        Ok(row.map(Space::from))
    }

    pub async fn set_space_policy(&mut self, uri: &str, policy_json: &str) -> CoreResult<()> {
        on_tx!(
            self,
            "INSERT INTO space_policy (uri, policy_json) VALUES ($1, $2) \
             ON CONFLICT (uri) DO UPDATE SET policy_json = excluded.policy_json",
            |q, ex| sqlx::query(q)
                .bind(uri)
                .bind(policy_json)
                .execute(ex)
                .await
                .map(|_| ())
                .map_err(db_err)
        )
    }

    /// Tombstones a space: its row stays with `deleted_at` set; its policy,
    /// members, writers and registrations go, and so does the authority's
    /// own repo in it (records, blob links, op log). Returns false if
    /// there's no live space. The caller marks the authority's blobs that
    /// lost their last link unreferenced.
    pub async fn tombstone_space(&mut self, uri: &str, at: i64) -> CoreResult<bool> {
        let n = on_tx!(
            self,
            "UPDATE space SET deleted_at = $2 WHERE uri = $1 AND deleted_at IS NULL",
            |q, ex| sqlx::query(q)
                .bind(uri)
                .bind(at)
                .execute(ex)
                .await
                .map(|r| r.rows_affected())
                .map_err(db_err)
        )?;
        let authority: Option<String> = on_tx!(
            self,
            "SELECT authority FROM space WHERE uri = $1",
            |q, ex| sqlx::query_scalar(q)
                .bind(uri)
                .fetch_optional(ex)
                .await
                .map_err(db_err)
        )?;
        for table in [
            "space_policy WHERE uri",
            "space_member WHERE space",
            "space_writer WHERE space",
            "space_notify_registration WHERE space",
        ] {
            on_tx!(self, format!("DELETE FROM {table} = $1"), |q, ex| {
                sqlx::query(q)
                    .bind(uri)
                    .execute(ex)
                    .await
                    .map(|_| ())
                    .map_err(db_err)
            })?;
        }
        if let Some(authority) = authority {
            for table in [
                "space_record",
                "space_record_blob",
                "space_oplog",
                "space_repo",
            ] {
                on_tx!(
                    self,
                    format!("DELETE FROM {table} WHERE repo = $1 AND space = $2"),
                    |q, ex| sqlx::query(q)
                        .bind(&authority)
                        .bind(uri)
                        .execute(ex)
                        .await
                        .map(|_| ())
                        .map_err(db_err)
                )?;
            }
        }
        Ok(n == 1)
    }

    // ------------------------------------------------------------ space repos

    /// Serializes writers of one space repo for the rest of this
    /// transaction. Postgres: a transaction-scoped advisory lock (it works
    /// before the repo's first write). SQLite: the transaction already holds
    /// the database write lock.
    pub async fn lock_space_repo(&mut self, repo: &str, space: &str) -> CoreResult<()> {
        if let Tx::Postgres(t) = self {
            sqlx::query("SELECT pg_advisory_xact_lock($1, hashtext($2 || ' ' || $3))")
                .bind(SPACE_REPO_LOCK_CLASS)
                .bind(repo)
                .bind(space)
                .execute(&mut **t)
                .await
                .map_err(db_err)?;
        }
        Ok(())
    }

    pub async fn space_repo(&mut self, repo: &str, space: &str) -> CoreResult<Option<SpaceRepo>> {
        let row: Option<(String, Vec<u8>)> = on_tx!(
            self,
            "SELECT rev, set_hash FROM space_repo WHERE repo = $1 AND space = $2",
            |q, ex| sqlx::query_as(q)
                .bind(repo)
                .bind(space)
                .fetch_optional(ex)
                .await
                .map_err(db_err)
        )?;
        Ok(row.map(|(rev, set_hash)| SpaceRepo { rev, set_hash }))
    }

    pub async fn set_space_repo(
        &mut self,
        repo: &str,
        space: &str,
        state: &SpaceRepo,
    ) -> CoreResult<()> {
        on_tx!(
            self,
            "INSERT INTO space_repo (repo, space, rev, set_hash) VALUES ($1, $2, $3, $4) \
             ON CONFLICT (repo, space) DO UPDATE SET rev = excluded.rev, set_hash = excluded.set_hash",
            |q, ex| sqlx::query(q)
                .bind(repo)
                .bind(space)
                .bind(&state.rev)
                .bind(&state.set_hash)
                .execute(ex)
                .await
                .map(|_| ())
                .map_err(db_err)
        )
    }

    /// The CID of a record in a space repo, if it's there.
    pub async fn space_record_cid(
        &mut self,
        repo: &str,
        space: &str,
        collection: &str,
        rkey: &str,
    ) -> CoreResult<Option<String>> {
        on_tx!(
            self,
            "SELECT cid FROM space_record WHERE repo = $1 AND space = $2 AND collection = $3 AND rkey = $4",
            |q, ex| sqlx::query_scalar(q)
                .bind(repo)
                .bind(space)
                .bind(collection)
                .bind(rkey)
                .fetch_optional(ex)
                .await
                .map_err(db_err)
        )
    }

    /// Creates or replaces a record and its blob links.
    pub async fn put_space_record(
        &mut self,
        repo: &str,
        space: &str,
        record: &PutSpaceRecord<'_>,
    ) -> CoreResult<()> {
        let PutSpaceRecord {
            collection,
            rkey,
            cid,
            value,
            repo_rev,
            blobs,
        } = *record;
        on_tx!(
            self,
            format!(
                "INSERT INTO space_record (repo, space, collection, rkey, cid, value, repo_rev, indexed_at) \
                 VALUES ($1, $2, $3, $4, $5, $6, $7, {PG_NOW_MS}) \
                 ON CONFLICT (repo, space, collection, rkey) DO UPDATE SET \
                 cid = excluded.cid, value = excluded.value, repo_rev = excluded.repo_rev, \
                 indexed_at = excluded.indexed_at"
            ),
            |q, ex| sqlx::query(q)
                .bind(repo)
                .bind(space)
                .bind(collection)
                .bind(rkey)
                .bind(cid)
                .bind(value)
                .bind(repo_rev)
                .execute(ex)
                .await
                .map(|_| ())
                .map_err(db_err)
        )?;
        self.unlink_space_record_blobs(repo, space, collection, rkey)
            .await?;
        for blob in blobs {
            on_tx!(
                self,
                "INSERT INTO space_record_blob (repo, blob_cid, space, collection, rkey) \
                 VALUES ($1, $2, $3, $4, $5) ON CONFLICT DO NOTHING",
                |q, ex| sqlx::query(q)
                    .bind(repo)
                    .bind(blob)
                    .bind(space)
                    .bind(collection)
                    .bind(rkey)
                    .execute(ex)
                    .await
                    .map(|_| ())
                    .map_err(db_err)
            )?;
        }
        Ok(())
    }

    /// Deletes a record and its blob links. Returns whether it was there.
    pub async fn delete_space_record(
        &mut self,
        repo: &str,
        space: &str,
        collection: &str,
        rkey: &str,
    ) -> CoreResult<bool> {
        let n = on_tx!(
            self,
            "DELETE FROM space_record WHERE repo = $1 AND space = $2 AND collection = $3 AND rkey = $4",
            |q, ex| sqlx::query(q)
                .bind(repo)
                .bind(space)
                .bind(collection)
                .bind(rkey)
                .execute(ex)
                .await
                .map(|r| r.rows_affected())
                .map_err(db_err)
        )?;
        self.unlink_space_record_blobs(repo, space, collection, rkey)
            .await?;
        Ok(n == 1)
    }

    async fn unlink_space_record_blobs(
        &mut self,
        repo: &str,
        space: &str,
        collection: &str,
        rkey: &str,
    ) -> CoreResult<()> {
        on_tx!(
            self,
            "DELETE FROM space_record_blob WHERE repo = $1 AND space = $2 AND collection = $3 AND rkey = $4",
            |q, ex| sqlx::query(q)
                .bind(repo)
                .bind(space)
                .bind(collection)
                .bind(rkey)
                .execute(ex)
                .await
                .map(|_| ())
                .map_err(db_err)
        )
    }

    /// The blobs a record links now.
    pub async fn space_record_blob_cids(
        &mut self,
        repo: &str,
        space: &str,
        collection: &str,
        rkey: &str,
    ) -> CoreResult<Vec<String>> {
        on_tx!(
            self,
            "SELECT blob_cid FROM space_record_blob \
             WHERE repo = $1 AND space = $2 AND collection = $3 AND rkey = $4",
            |q, ex| sqlx::query_scalar(q)
                .bind(repo)
                .bind(space)
                .bind(collection)
                .bind(rkey)
                .fetch_all(ex)
                .await
                .map_err(db_err)
        )
    }

    /// The latest space rev the space's writer set recorded (removed
    /// writers included).
    pub async fn space_rev_for_update(&mut self, space: &str) -> CoreResult<Option<String>> {
        on_tx!(
            self,
            "SELECT MAX(space_rev) FROM space_writer WHERE space = $1",
            |q, ex| sqlx::query_scalar(q)
                .bind(space)
                .fetch_one(ex)
                .await
                .map_err(db_err)
        )
    }

    /// Marks a writer removed under `space_rev`. Returns false when it
    /// isn't a writer, or was already removed.
    pub async fn remove_space_writer(
        &mut self,
        space: &str,
        did: &str,
        space_rev: &str,
        at: i64,
    ) -> CoreResult<bool> {
        on_tx!(
            self,
            "UPDATE space_writer SET removed_at = $4, space_rev = $3 \
             WHERE space = $1 AND did = $2 AND removed_at IS NULL",
            |q, ex| sqlx::query(q)
                .bind(space)
                .bind(did)
                .bind(space_rev)
                .bind(at)
                .execute(ex)
                .await
                .map(|r| r.rows_affected() == 1)
                .map_err(db_err)
        )
    }

    /// A writer's row: (repo rev, removed at).
    pub async fn space_writer(
        &mut self,
        space: &str,
        did: &str,
    ) -> CoreResult<Option<(String, Option<i64>)>> {
        on_tx!(
            self,
            "SELECT repo_rev, removed_at FROM space_writer WHERE space = $1 AND did = $2",
            |q, ex| sqlx::query_as(q)
                .bind(space)
                .bind(did)
                .fetch_optional(ex)
                .await
                .map_err(db_err)
        )
    }

    /// Records a writer's latest write under `space_rev`, back in the set
    /// if it had been removed.
    pub async fn put_space_writer(
        &mut self,
        space: &str,
        did: &str,
        space_rev: &str,
        repo_rev: &str,
        data: &[u8],
    ) -> CoreResult<()> {
        on_tx!(
            self,
            "INSERT INTO space_writer (space, did, space_rev, repo_rev, data, removed_at) \
             VALUES ($1, $2, $3, $4, $5, NULL) ON CONFLICT (space, did) DO UPDATE SET \
             space_rev = excluded.space_rev, repo_rev = excluded.repo_rev, data = excluded.data, \
             removed_at = NULL",
            |q, ex| sqlx::query(q)
                .bind(space)
                .bind(did)
                .bind(space_rev)
                .bind(repo_rev)
                .bind(data)
                .execute(ex)
                .await
                .map(|_| ())
                .map_err(db_err)
        )
    }

    /// Adds or renews a notification registration until `expires_at`.
    pub async fn put_space_registration(
        &mut self,
        space: &str,
        endpoint: &str,
        token: &str,
        expires_at: i64,
    ) -> CoreResult<()> {
        on_tx!(
            self,
            "INSERT INTO space_notify_registration (space, endpoint, token, expires_at, expiry_notified) \
             VALUES ($1, $2, $3, $4, FALSE) ON CONFLICT (space, endpoint, token) DO UPDATE SET \
             expires_at = excluded.expires_at, expiry_notified = FALSE",
            |q, ex| sqlx::query(q)
                .bind(space)
                .bind(endpoint)
                .bind(token)
                .bind(expires_at)
                .execute(ex)
                .await
                .map(|_| ())
                .map_err(db_err)
        )
    }

    /// Claims the registrations that lapsed and haven't been told (each
    /// once): (endpoint, token).
    pub async fn claim_lapsed_registrations(
        &mut self,
        space: &str,
        now: i64,
    ) -> CoreResult<Vec<(String, String)>> {
        on_tx!(
            self,
            "UPDATE space_notify_registration SET expiry_notified = TRUE \
             WHERE space = $1 AND expires_at <= $2 AND NOT expiry_notified RETURNING endpoint, token",
            |q, ex| sqlx::query_as(q)
                .bind(space)
                .bind(now)
                .fetch_all(ex)
                .await
                .map_err(db_err)
        )
    }

    /// Replaces a space's writer set with the one its previous host
    /// exported: (did, repo rev, data, space rev).
    pub async fn import_space_writers(
        &mut self,
        space: &str,
        writers: &[(String, String, Vec<u8>, String)],
    ) -> CoreResult<()> {
        on_tx!(
            self,
            "DELETE FROM space_writer WHERE space = $1",
            |q, ex| sqlx::query(q)
                .bind(space)
                .execute(ex)
                .await
                .map(|_| ())
                .map_err(db_err)
        )?;
        for (did, repo_rev, data, space_rev) in writers {
            self.put_space_writer(space, did, space_rev, repo_rev, data)
                .await?;
        }
        Ok(())
    }

    /// Adds or changes a memberspace member.
    pub async fn put_space_member(
        &mut self,
        space: &str,
        did: &str,
        read: bool,
        write: bool,
    ) -> CoreResult<()> {
        on_tx!(
            self,
            "INSERT INTO space_member (space, did, read, write) VALUES ($1, $2, $3, $4) \
             ON CONFLICT (space, did) DO UPDATE SET read = excluded.read, write = excluded.write",
            |q, ex| sqlx::query(q)
                .bind(space)
                .bind(did)
                .bind(read)
                .bind(write)
                .execute(ex)
                .await
                .map(|_| ())
                .map_err(db_err)
        )
    }

    /// Removes a member. Returns whether it was one.
    pub async fn remove_space_member(&mut self, space: &str, did: &str) -> CoreResult<bool> {
        on_tx!(
            self,
            "DELETE FROM space_member WHERE space = $1 AND did = $2",
            |q, ex| sqlx::query(q)
                .bind(space)
                .bind(did)
                .execute(ex)
                .await
                .map(|r| r.rows_affected() == 1)
                .map_err(db_err)
        )
    }

    /// Removes every member (a change of policy type discards the list).
    pub async fn remove_all_space_members(&mut self, space: &str) -> CoreResult<()> {
        on_tx!(
            self,
            "DELETE FROM space_member WHERE space = $1",
            |q, ex| sqlx::query(q)
                .bind(space)
                .execute(ex)
                .await
                .map(|_| ())
                .map_err(db_err)
        )
    }

    /// Every member of a space: (did, read, write).
    pub async fn all_space_members(
        &mut self,
        space: &str,
    ) -> CoreResult<Vec<(String, bool, bool)>> {
        on_tx!(
            self,
            "SELECT did, read, write FROM space_member WHERE space = $1 ORDER BY did",
            |q, ex| sqlx::query_as(q)
                .bind(space)
                .fetch_all(ex)
                .await
                .map_err(db_err)
        )
    }

    /// Appends one write's ops to the op log, numbered from 0 under `rev`.
    pub async fn append_space_ops(
        &mut self,
        repo: &str,
        space: &str,
        rev: &str,
        ops: &[SpaceOp],
    ) -> CoreResult<()> {
        for (idx, op) in ops.iter().enumerate() {
            let idx = i64::try_from(idx).unwrap_or(i64::MAX);
            on_tx!(
                self,
                "INSERT INTO space_oplog (repo, space, rev, idx, collection, rkey, cid, prev) \
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8)",
                |q, ex| sqlx::query(q)
                    .bind(repo)
                    .bind(space)
                    .bind(rev)
                    .bind(idx)
                    .bind(&op.collection)
                    .bind(&op.rkey)
                    .bind(&op.cid)
                    .bind(&op.prev)
                    .execute(ex)
                    .await
                    .map(|_| ())
                    .map_err(db_err)
            )?;
        }
        Ok(())
    }

    /// The records of a space repo, for a write that replaces them all
    /// (clearRecords, an import): (collection, rkey, cid).
    pub async fn space_record_cids(
        &mut self,
        repo: &str,
        space: &str,
    ) -> CoreResult<Vec<(String, String, String)>> {
        on_tx!(
            self,
            "SELECT collection, rkey, cid FROM space_record WHERE repo = $1 AND space = $2 \
             ORDER BY collection, rkey",
            |q, ex| sqlx::query_as(q)
                .bind(repo)
                .bind(space)
                .fetch_all(ex)
                .await
                .map_err(db_err)
        )
    }

    /// Clears a space repo's op log (clearRecords resets it).
    pub async fn clear_space_oplog(&mut self, repo: &str, space: &str) -> CoreResult<()> {
        on_tx!(
            self,
            "DELETE FROM space_oplog WHERE repo = $1 AND space = $2",
            |q, ex| sqlx::query(q)
                .bind(repo)
                .bind(space)
                .execute(ex)
                .await
                .map(|_| ())
                .map_err(db_err)
        )
    }

    /// One batch of deleting an account's space data: its space repos,
    /// records, blob links and op logs, then the spaces it's the authority
    /// of (tombstones included) with their policies, members, writers and
    /// registrations. Returns how many rows went; 0 means none are left.
    pub async fn delete_account_spaces_batch(&mut self, did: &str, limit: i64) -> CoreResult<u64> {
        let by_repo = [
            "DELETE FROM space_record WHERE repo = $1 AND (space, collection, rkey) IN \
             (SELECT space, collection, rkey FROM space_record WHERE repo = $1 LIMIT $2)",
            "DELETE FROM space_record_blob WHERE repo = $1 AND (blob_cid, space, collection, rkey) IN \
             (SELECT blob_cid, space, collection, rkey FROM space_record_blob WHERE repo = $1 LIMIT $2)",
            "DELETE FROM space_oplog WHERE repo = $1 AND (space, rev, idx) IN \
             (SELECT space, rev, idx FROM space_oplog WHERE repo = $1 LIMIT $2)",
            "DELETE FROM space_repo WHERE repo = $1 AND space IN \
             (SELECT space FROM space_repo WHERE repo = $1 LIMIT $2)",
            "DELETE FROM space_repo_notify_retry WHERE repo = $1 AND space IN \
             (SELECT space FROM space_repo_notify_retry WHERE repo = $1 LIMIT $2)",
        ];
        // What belongs to the spaces this account is the authority of.
        let owned = "(SELECT uri FROM space WHERE authority = $1)";
        let by_space = [
            format!("DELETE FROM space_member WHERE space IN {owned} AND (space, did) IN \
                     (SELECT space, did FROM space_member WHERE space IN {owned} LIMIT $2)"),
            format!("DELETE FROM space_writer WHERE space IN {owned} AND (space, did) IN \
                     (SELECT space, did FROM space_writer WHERE space IN {owned} LIMIT $2)"),
            format!("DELETE FROM space_notify_registration WHERE space IN {owned} AND (space, endpoint, token) IN \
                     (SELECT space, endpoint, token FROM space_notify_registration WHERE space IN {owned} LIMIT $2)"),
            format!("DELETE FROM space_syncer_notify_retry WHERE space IN {owned} AND (space, endpoint, token) IN \
                     (SELECT space, endpoint, token FROM space_syncer_notify_retry WHERE space IN {owned} LIMIT $2)"),
            format!("DELETE FROM space_revoked_credential WHERE space IN {owned} AND (space, jti) IN \
                     (SELECT space, jti FROM space_revoked_credential WHERE space IN {owned} LIMIT $2)"),
            "DELETE FROM space_policy WHERE uri IN \
             (SELECT uri FROM space WHERE authority = $1 LIMIT $2)"
                .to_owned(),
            // The spaces themselves last: the statements above find their
            // rows through them.
            "DELETE FROM space WHERE authority = $1 AND uri IN \
             (SELECT uri FROM space WHERE authority = $1 AND uri NOT IN (SELECT uri FROM space_policy) LIMIT $2)"
                .to_owned(),
        ];
        for sql in by_repo.iter().map(|s| (*s).to_owned()).chain(by_space) {
            let n = on_tx!(self, sql, |q, ex| sqlx::query(q)
                .bind(did)
                .bind(limit)
                .execute(ex)
                .await
                .map(|r| r.rows_affected())
                .map_err(db_err))?;
            if n > 0 {
                return Ok(n);
            }
        }
        Ok(0)
    }
}

impl Store {
    /// A space by its ref, tombstones included.
    pub async fn space(&self, uri: &str) -> CoreResult<Option<Space>> {
        let row: Option<SpaceRow> = on_pool!(
            self,
            format!("SELECT {SPACE_COLS} FROM space WHERE uri = $1"),
            |q, ex| sqlx::query_as(q)
                .bind(uri)
                .fetch_optional(ex)
                .await
                .map_err(db_err)
        )?;
        Ok(row.map(Space::from))
    }

    pub async fn space_policy(&self, uri: &str) -> CoreResult<Option<String>> {
        on_pool!(
            self,
            "SELECT policy_json FROM space_policy WHERE uri = $1",
            |q, ex| sqlx::query_scalar(q)
                .bind(uri)
                .fetch_optional(ex)
                .await
                .map_err(db_err)
        )
    }

    pub async fn space_repo_state(&self, repo: &str, space: &str) -> CoreResult<Option<SpaceRepo>> {
        let row: Option<(String, Vec<u8>)> = on_pool!(
            self,
            "SELECT rev, set_hash FROM space_repo WHERE repo = $1 AND space = $2",
            |q, ex| sqlx::query_as(q)
                .bind(repo)
                .bind(space)
                .fetch_optional(ex)
                .await
                .map_err(db_err)
        )?;
        Ok(row.map(|(rev, set_hash)| SpaceRepo { rev, set_hash }))
    }

    pub async fn space_record(
        &self,
        repo: &str,
        space: &str,
        collection: &str,
        rkey: &str,
    ) -> CoreResult<Option<SpaceRecord>> {
        let row: Option<RecordRow> = on_pool!(
            self,
            format!(
                "SELECT {RECORD_COLS} FROM space_record \
                 WHERE repo = $1 AND space = $2 AND collection = $3 AND rkey = $4"
            ),
            |q, ex| sqlx::query_as(q)
                .bind(repo)
                .bind(space)
                .bind(collection)
                .bind(rkey)
                .fetch_optional(ex)
                .await
                .map_err(db_err)
        )?;
        Ok(row.map(SpaceRecord::from))
    }

    /// A page of a space repo's records in (collection, rkey) order, after
    /// `after` (exclusive), within `collection` when given.
    pub async fn list_space_records(
        &self,
        repo: &str,
        space: &str,
        collection: Option<&str>,
        after: Option<(&str, &str)>,
        limit: i64,
    ) -> CoreResult<Vec<SpaceRecord>> {
        let (after_c, after_r) = after.unwrap_or(("", ""));
        let rows: Vec<RecordRow> = on_pool!(
            self,
            format!(
                "SELECT {RECORD_COLS} FROM space_record WHERE repo = $1 AND space = $2 \
                 AND ($3 = '' OR collection = $3) \
                 AND (collection > $4 OR (collection = $4 AND rkey > $5)) \
                 ORDER BY collection, rkey LIMIT $6"
            ),
            |q, ex| sqlx::query_as(q)
                .bind(repo)
                .bind(space)
                .bind(collection.unwrap_or(""))
                .bind(after_c)
                .bind(after_r)
                .bind(limit)
                .fetch_all(ex)
                .await
                .map_err(db_err)
        )?;
        Ok(rows.into_iter().map(SpaceRecord::from).collect())
    }

    /// A page of a space repo's records in descending (collection, rkey)
    /// order (the reference lists by URI descending), before `before`
    /// (exclusive), within `collection` when given.
    pub async fn list_space_records_desc(
        &self,
        repo: &str,
        space: &str,
        collection: Option<&str>,
        before: Option<(&str, &str)>,
        limit: i64,
    ) -> CoreResult<Vec<SpaceRecord>> {
        let rows: Vec<RecordRow> = on_pool!(
            self,
            format!(
                "SELECT {RECORD_COLS} FROM space_record WHERE repo = $1 AND space = $2 \
                 AND ($3 = '' OR collection = $3) \
                 AND ($4 = '' OR collection < $4 OR (collection = $4 AND rkey < $5)) \
                 ORDER BY collection DESC, rkey DESC LIMIT $6"
            ),
            |q, ex| sqlx::query_as(q)
                .bind(repo)
                .bind(space)
                .bind(collection.unwrap_or(""))
                .bind(before.map_or("", |b| b.0))
                .bind(before.map_or("", |b| b.1))
                .bind(limit)
                .fetch_all(ex)
                .await
                .map_err(db_err)
        )?;
        Ok(rows.into_iter().map(SpaceRecord::from).collect())
    }

    /// Every space repo `repo` has: (space, rev, set hash).
    pub async fn space_repos_of(&self, repo: &str) -> CoreResult<Vec<(String, String, Vec<u8>)>> {
        on_pool!(
            self,
            "SELECT space, rev, set_hash FROM space_repo WHERE repo = $1 ORDER BY space",
            |q, ex| sqlx::query_as(q)
                .bind(repo)
                .fetch_all(ex)
                .await
                .map_err(db_err)
        )
    }

    /// The live spaces `authority` is the authority of.
    pub async fn spaces_of_authority(&self, authority: &str) -> CoreResult<Vec<Space>> {
        let rows: Vec<SpaceRow> = on_pool!(
            self,
            format!(
                "SELECT {SPACE_COLS} FROM space WHERE authority = $1 AND deleted_at IS NULL ORDER BY uri"
            ),
            |q, ex| sqlx::query_as(q)
                .bind(authority)
                .fetch_all(ex)
                .await
                .map_err(db_err)
        )?;
        Ok(rows.into_iter().map(Space::from).collect())
    }

    /// The latest space rev a space's writer set recorded.
    pub async fn space_rev(&self, space: &str) -> CoreResult<Option<String>> {
        on_pool!(
            self,
            "SELECT MAX(space_rev) FROM space_writer WHERE space = $1",
            |q, ex| sqlx::query_scalar(q)
                .bind(space)
                .fetch_one(ex)
                .await
                .map_err(db_err)
        )
    }

    /// A page of a space's writer set in space rev order, after `after`:
    /// (did, space rev, repo rev, data, removed).
    pub async fn list_space_writers(
        &self,
        space: &str,
        after: &str,
        limit: i64,
    ) -> CoreResult<Vec<WriterRow>> {
        type Raw = (String, String, String, Vec<u8>, Option<i64>);
        let rows: Vec<Raw> = on_pool!(
            self,
            "SELECT did, space_rev, repo_rev, data, removed_at FROM space_writer \
             WHERE space = $1 AND space_rev > $2 ORDER BY space_rev LIMIT $3",
            |q, ex| sqlx::query_as(q)
                .bind(space)
                .bind(after)
                .bind(limit)
                .fetch_all(ex)
                .await
                .map_err(db_err)
        )?;
        Ok(rows
            .into_iter()
            .map(|(d, sr, rr, data, removed)| (d, sr, rr, data, removed.is_some()))
            .collect())
    }

    /// A space's notification registrations: (endpoint, token, expires at).
    /// Lapsed ones only with `lapsed`.
    pub async fn space_registrations(
        &self,
        space: &str,
        lapsed: bool,
    ) -> CoreResult<Vec<(String, String, i64)>> {
        on_pool!(
            self,
            format!(
                "SELECT endpoint, token, expires_at FROM space_notify_registration \
                 WHERE space = $1 AND ($2 OR expires_at > {PG_NOW_MS})"
            ),
            |q, ex| sqlx::query_as(q)
                .bind(space)
                .bind(lapsed)
                .fetch_all(ex)
                .await
                .map_err(db_err)
        )
    }

    /// Whether a registration exists (lapsed or not).
    pub async fn space_registration_exists(
        &self,
        space: &str,
        endpoint: &str,
        token: &str,
    ) -> CoreResult<bool> {
        on_pool!(
            self,
            "SELECT EXISTS (SELECT 1 FROM space_notify_registration \
             WHERE space = $1 AND endpoint = $2 AND token = $3)",
            |q, ex| sqlx::query_scalar(q)
                .bind(space)
                .bind(endpoint)
                .bind(token)
                .fetch_one(ex)
                .await
                .map_err(db_err)
        )
    }

    /// Drops a registration (a refused sync, or an abandoned expiry notice
    /// when `only_lapsed`).
    pub async fn remove_space_registration(
        &self,
        space: &str,
        endpoint: &str,
        token: &str,
        only_lapsed: bool,
    ) -> CoreResult<()> {
        on_pool!(
            self,
            format!(
                "DELETE FROM space_notify_registration WHERE space = $1 AND endpoint = $2 \
                 AND token = $3 AND (NOT $4 OR expires_at <= {PG_NOW_MS})"
            ),
            |q, ex| sqlx::query(q)
                .bind(space)
                .bind(endpoint)
                .bind(token)
                .bind(only_lapsed)
                .execute(ex)
                .await
                .map(|_| ())
                .map_err(db_err)
        )
    }

    /// Queues a notifyRepoUpdate for retry, keeping the newest rev of each
    /// (repo, space); a newer rev resets the schedule.
    pub async fn queue_repo_notify(
        &self,
        repo: &str,
        space: &str,
        repo_rev: &str,
        data: &[u8],
        retry_at: i64,
        expires_at: i64,
    ) -> CoreResult<()> {
        on_pool!(
            self,
            "INSERT INTO space_repo_notify_retry (repo, space, repo_rev, data, attempts, retry_at, expires_at) \
             VALUES ($1, $2, $3, $4, 1, $5, $6) ON CONFLICT (repo, space) DO UPDATE SET \
             repo_rev = excluded.repo_rev, data = excluded.data, attempts = 1, \
             retry_at = excluded.retry_at, expires_at = excluded.expires_at \
             WHERE space_repo_notify_retry.repo_rev < excluded.repo_rev",
            |q, ex| sqlx::query(q)
                .bind(repo)
                .bind(space)
                .bind(repo_rev)
                .bind(data)
                .bind(retry_at)
                .bind(expires_at)
                .execute(ex)
                .await
                .map(|_| ())
                .map_err(db_err)
        )
    }

    /// notifyRepoUpdates due for a retry: (repo, space, rev, data, attempts, expires at).
    pub async fn due_repo_notifies(&self, now: i64, limit: i64) -> CoreResult<Vec<RepoNotifyRow>> {
        on_pool!(
            self,
            "SELECT repo, space, repo_rev, data, attempts, expires_at FROM space_repo_notify_retry \
             WHERE retry_at <= $1 ORDER BY retry_at LIMIT $2",
            |q, ex| sqlx::query_as(q)
                .bind(now)
                .bind(limit)
                .fetch_all(ex)
                .await
                .map_err(db_err)
        )
    }

    /// Done with a queued notifyRepoUpdate up to `repo_rev` (a newer one
    /// queued meanwhile stays).
    pub async fn finish_repo_notify(
        &self,
        repo: &str,
        space: &str,
        repo_rev: &str,
    ) -> CoreResult<()> {
        on_pool!(
            self,
            "DELETE FROM space_repo_notify_retry WHERE repo = $1 AND space = $2 AND repo_rev <= $3",
            |q, ex| sqlx::query(q)
                .bind(repo)
                .bind(space)
                .bind(repo_rev)
                .execute(ex)
                .await
                .map(|_| ())
                .map_err(db_err)
        )
    }

    /// Puts a queued notifyRepoUpdate off to `retry_at`.
    pub async fn reschedule_repo_notify(
        &self,
        repo: &str,
        space: &str,
        attempts: i64,
        retry_at: i64,
    ) -> CoreResult<()> {
        on_pool!(
            self,
            "UPDATE space_repo_notify_retry SET attempts = $3, retry_at = $4 WHERE repo = $1 AND space = $2",
            |q, ex| sqlx::query(q)
                .bind(repo)
                .bind(space)
                .bind(attempts)
                .bind(retry_at)
                .execute(ex)
                .await
                .map(|_| ())
                .map_err(db_err)
        )
    }

    /// Queues a notice to a syncer for retry. A deletion notice replaces a
    /// pending one; an expiry notice never does.
    #[allow(clippy::too_many_arguments)]
    pub async fn queue_syncer_notice(
        &self,
        space: &str,
        endpoint: &str,
        token: &str,
        notice_json: &str,
        retry_at: i64,
        expires_at: i64,
        replace: bool,
    ) -> CoreResult<()> {
        on_pool!(
            self,
            "INSERT INTO space_syncer_notify_retry (space, endpoint, token, notice_json, attempts, retry_at, expires_at) \
             VALUES ($1, $2, $3, $4, 1, $5, $6) ON CONFLICT (space, endpoint, token) DO UPDATE SET \
             notice_json = excluded.notice_json, attempts = 1, retry_at = excluded.retry_at, \
             expires_at = excluded.expires_at WHERE $7",
            |q, ex| sqlx::query(q)
                .bind(space)
                .bind(endpoint)
                .bind(token)
                .bind(notice_json)
                .bind(retry_at)
                .bind(expires_at)
                .bind(replace)
                .execute(ex)
                .await
                .map(|_| ())
                .map_err(db_err)
        )
    }

    /// Syncer notices due for a retry: (space, endpoint, token, notice, attempts, expires at).
    pub async fn due_syncer_notices(
        &self,
        now: i64,
        limit: i64,
    ) -> CoreResult<Vec<SyncerNoticeRow>> {
        on_pool!(
            self,
            "SELECT space, endpoint, token, notice_json, attempts, expires_at FROM space_syncer_notify_retry \
             WHERE retry_at <= $1 ORDER BY retry_at LIMIT $2",
            |q, ex| sqlx::query_as(q)
                .bind(now)
                .bind(limit)
                .fetch_all(ex)
                .await
                .map_err(db_err)
        )
    }

    /// Done with a queued syncer notice, or puts it off to `retry_at`
    /// (with `attempts`) when given.
    pub async fn settle_syncer_notice(
        &self,
        space: &str,
        endpoint: &str,
        token: &str,
        retry: Option<(i64, i64)>,
    ) -> CoreResult<()> {
        match retry {
            None => on_pool!(
                self,
                "DELETE FROM space_syncer_notify_retry WHERE space = $1 AND endpoint = $2 AND token = $3",
                |q, ex| sqlx::query(q)
                    .bind(space)
                    .bind(endpoint)
                    .bind(token)
                    .execute(ex)
                    .await
                    .map(|_| ())
                    .map_err(db_err)
            ),
            Some((attempts, at)) => on_pool!(
                self,
                "UPDATE space_syncer_notify_retry SET attempts = $4, retry_at = $5 \
                 WHERE space = $1 AND endpoint = $2 AND token = $3",
                |q, ex| sqlx::query(q)
                    .bind(space)
                    .bind(endpoint)
                    .bind(token)
                    .bind(attempts)
                    .bind(at)
                    .execute(ex)
                    .await
                    .map(|_| ())
                    .map_err(db_err)
            ),
        }
    }

    /// A memberspace member's access: (read, write).
    pub async fn space_member(&self, space: &str, did: &str) -> CoreResult<Option<(bool, bool)>> {
        on_pool!(
            self,
            "SELECT read, write FROM space_member WHERE space = $1 AND did = $2",
            |q, ex| sqlx::query_as(q)
                .bind(space)
                .bind(did)
                .fetch_optional(ex)
                .await
                .map_err(db_err)
        )
    }

    /// A page of a space's members in DID order, after `after`.
    pub async fn list_space_members(
        &self,
        space: &str,
        after: &str,
        limit: i64,
    ) -> CoreResult<Vec<(String, bool, bool)>> {
        on_pool!(
            self,
            "SELECT did, read, write FROM space_member WHERE space = $1 AND did > $2 \
             ORDER BY did LIMIT $3",
            |q, ex| sqlx::query_as(q)
                .bind(space)
                .bind(after)
                .bind(limit)
                .fetch_all(ex)
                .await
                .map_err(db_err)
        )
    }

    /// Takes a space record down (`reference` set) or restores it (None).
    /// Returns whether the record exists.
    pub async fn set_space_record_takedown(
        &self,
        repo: &str,
        space: &str,
        collection: &str,
        rkey: &str,
        reference: Option<&str>,
    ) -> CoreResult<bool> {
        on_pool!(
            self,
            "UPDATE space_record SET takedown_ref = $5 \
             WHERE repo = $1 AND space = $2 AND collection = $3 AND rkey = $4",
            |q, ex| sqlx::query(q)
                .bind(repo)
                .bind(space)
                .bind(collection)
                .bind(rkey)
                .bind(reference)
                .execute(ex)
                .await
                .map(|r| r.rows_affected() == 1)
                .map_err(db_err)
        )
    }

    /// Whether any record of the space repo is taken down.
    pub async fn space_repo_has_takedowns(&self, repo: &str, space: &str) -> CoreResult<bool> {
        on_pool!(
            self,
            "SELECT EXISTS (SELECT 1 FROM space_record WHERE repo = $1 AND space = $2 \
             AND takedown_ref IS NOT NULL)",
            |q, ex| sqlx::query_scalar(q)
                .bind(repo)
                .bind(space)
                .fetch_one(ex)
                .await
                .map_err(db_err)
        )
    }

    /// Whether the space's authority revoked this credential.
    pub async fn space_credential_revoked(&self, space: &str, jti: &str) -> CoreResult<bool> {
        on_pool!(
            self,
            "SELECT EXISTS (SELECT 1 FROM space_revoked_credential WHERE space = $1 AND jti = $2)",
            |q, ex| sqlx::query_scalar(q)
                .bind(space)
                .bind(jti)
                .fetch_one(ex)
                .await
                .map_err(db_err)
        )
    }

    /// Records revoked credentials, each kept until `keep_until` (ms), and
    /// drops the ones whose time has passed.
    pub async fn revoke_space_credentials(
        &self,
        space: &str,
        jtis: &[String],
        keep_until: i64,
    ) -> CoreResult<()> {
        let mut tx = self.begin().await?;
        for jti in jtis {
            on_tx!(
                &mut tx,
                "INSERT INTO space_revoked_credential (space, jti, expires_at) VALUES ($1, $2, $3) \
                 ON CONFLICT (space, jti) DO UPDATE SET expires_at = excluded.expires_at",
                |q, ex| sqlx::query(q)
                    .bind(space)
                    .bind(jti)
                    .bind(keep_until)
                    .execute(ex)
                    .await
                    .map(|_| ())
                    .map_err(db_err)
            )?;
        }
        on_tx!(
            &mut tx,
            format!("DELETE FROM space_revoked_credential WHERE expires_at < {PG_NOW_MS}"),
            |q, ex| sqlx::query(q).execute(ex).await.map(|_| ()).map_err(db_err)
        )?;
        tx.commit().await
    }

    /// A page of a space repo's op log in (rev, idx) order: ops with a rev
    /// after `since` (exclusive), and after `after` (exclusive) for paging.
    pub async fn list_space_ops(
        &self,
        repo: &str,
        space: &str,
        since: Option<&str>,
        after: Option<(&str, i64)>,
        limit: i64,
    ) -> CoreResult<Vec<LoggedSpaceOp>> {
        let (after_rev, after_idx) = after.unwrap_or(("", -1));
        let rows: Vec<OpRow> = on_pool!(
            self,
            "SELECT rev, idx, collection, rkey, cid, prev FROM space_oplog \
             WHERE repo = $1 AND space = $2 AND rev > $3 \
             AND (rev > $4 OR (rev = $4 AND idx > $5)) \
             ORDER BY rev, idx LIMIT $6",
            |q, ex| sqlx::query_as(q)
                .bind(repo)
                .bind(space)
                .bind(since.unwrap_or(""))
                .bind(after_rev)
                .bind(after_idx)
                .bind(limit)
                .fetch_all(ex)
                .await
                .map_err(db_err)
        )?;
        Ok(rows
            .into_iter()
            .map(|(rev, idx, collection, rkey, cid, prev)| LoggedSpaceOp {
                rev,
                idx,
                op: SpaceOp {
                    collection,
                    rkey,
                    cid,
                    prev,
                },
            })
            .collect())
    }

    /// The blobs a space repo's records reference, in CID order, after
    /// `after` (exclusive).
    pub async fn list_space_blobs(
        &self,
        repo: &str,
        space: &str,
        after: Option<&str>,
        limit: i64,
    ) -> CoreResult<Vec<String>> {
        on_pool!(
            self,
            "SELECT DISTINCT blob_cid FROM space_record_blob WHERE repo = $1 AND space = $2 \
             AND blob_cid > $3 ORDER BY blob_cid LIMIT $4",
            |q, ex| sqlx::query_scalar(q)
                .bind(repo)
                .bind(space)
                .bind(after.unwrap_or(""))
                .bind(limit)
                .fetch_all(ex)
                .await
                .map_err(db_err)
        )
    }

    /// Whether a blob is linked from this account's space records and from
    /// none of its public records: the public sync routes never serve it.
    pub async fn blob_space_only(&self, did: &str, blob_cid: &str) -> CoreResult<bool> {
        on_pool!(
            self,
            "SELECT EXISTS (SELECT 1 FROM space_record_blob WHERE repo = $1 AND blob_cid = $2) \
             AND NOT EXISTS (SELECT 1 FROM record_blob WHERE did = $1 AND blob_cid = $2)",
            |q, ex| sqlx::query_scalar(q)
                .bind(did)
                .bind(blob_cid)
                .fetch_one(ex)
                .await
                .map_err(db_err)
        )
    }

    /// Whether a space record of this account references the blob.
    pub async fn space_blob_referenced(
        &self,
        repo: &str,
        space: &str,
        blob_cid: &str,
    ) -> CoreResult<bool> {
        on_pool!(
            self,
            "SELECT EXISTS (SELECT 1 FROM space_record_blob \
             WHERE repo = $1 AND space = $2 AND blob_cid = $3)",
            |q, ex| sqlx::query_scalar(q)
                .bind(repo)
                .bind(space)
                .bind(blob_cid)
                .fetch_one(ex)
                .await
                .map_err(db_err)
        )
    }
}

// ---------------------------------------------------------------- the Umbrae app

/// A community this PDS manages as an Umbrae app.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Community {
    pub key: String,
    /// The key of every member's community space.
    pub skey: String,
    pub name: String,
    pub description: String,
    /// `open`, `request` or `invite`.
    pub join_mode: String,
    /// The role an account joins with when nothing else names one.
    pub default_role: String,
    pub listed: bool,
    pub labeler: Option<String>,
    pub created_at: i64,
}

type CommunityRow = (
    String,
    String,
    String,
    String,
    String,
    String,
    bool,
    Option<String>,
    i64,
);

impl From<CommunityRow> for Community {
    fn from(
        (key, skey, name, description, join_mode, default_role, listed, labeler, created_at): CommunityRow,
    ) -> Self {
        Self {
            key,
            skey,
            name,
            description,
            join_mode,
            default_role,
            listed,
            labeler,
            created_at,
        }
    }
}

const COMMUNITY_COLS: &str =
    "key, skey, name, description, join_mode, default_role, listed, labeler, created_at";

/// A community member: (role, moderator).
pub type CommunityRole = (String, bool);

/// An account's standing in a community.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Standing {
    /// `member`, `requested`, `invited` or `removed`.
    pub state: String,
    /// A member's role, or the one an invitation offers.
    pub role: String,
    pub moderator: bool,
    /// The moderator an invitation names, when they chose to be named.
    pub invited_by: Option<String>,
    /// When the state was set (ms).
    pub since: i64,
}

type StandingRow = (String, String, bool, Option<String>, i64);

impl From<StandingRow> for Standing {
    fn from((state, role, moderator, invited_by, since): StandingRow) -> Self {
        Self {
            state,
            role,
            moderator,
            invited_by,
            since,
        }
    }
}

const STANDING_COLS: &str = "state, role, moderator, invited_by, since";

impl Store {
    /// Creates a community, or changes its details.
    pub async fn put_community(&self, c: &Community) -> CoreResult<()> {
        on_pool!(
            self,
            format!(
                "INSERT INTO umbrae_community ({COMMUNITY_COLS}) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9) \
                 ON CONFLICT (key) DO UPDATE SET name = excluded.name, description = excluded.description, \
                 join_mode = excluded.join_mode, default_role = excluded.default_role, \
                 listed = excluded.listed, labeler = excluded.labeler"
            ),
            |q, ex| sqlx::query(q)
                .bind(&c.key)
                .bind(&c.skey)
                .bind(&c.name)
                .bind(&c.description)
                .bind(&c.join_mode)
                .bind(&c.default_role)
                .bind(c.listed)
                .bind(&c.labeler)
                .bind(c.created_at)
                .execute(ex)
                .await
                .map(|_| ())
                .map_err(db_err)
        )
    }

    /// The community whose members' spaces have the key `skey`.
    pub async fn community_by_skey(&self, skey: &str) -> CoreResult<Option<Community>> {
        let row: Option<CommunityRow> = on_pool!(
            self,
            format!("SELECT {COMMUNITY_COLS} FROM umbrae_community WHERE skey = $1"),
            |q, ex| sqlx::query_as(q)
                .bind(skey)
                .fetch_optional(ex)
                .await
                .map_err(db_err)
        )?;
        Ok(row.map(Community::from))
    }

    pub async fn community(&self, key: &str) -> CoreResult<Option<Community>> {
        let row: Option<CommunityRow> = on_pool!(
            self,
            format!("SELECT {COMMUNITY_COLS} FROM umbrae_community WHERE key = $1"),
            |q, ex| sqlx::query_as(q)
                .bind(key)
                .fetch_optional(ex)
                .await
                .map_err(db_err)
        )?;
        Ok(row.map(Community::from))
    }

    /// Makes an account a member, or changes its role.
    pub async fn put_community_member(
        &self,
        key: &str,
        did: &str,
        role: &str,
        moderator: bool,
    ) -> CoreResult<()> {
        self.set_community_standing(key, did, "member", role, moderator, None)
            .await
    }

    /// Sets an account's standing in a community, from now.
    pub async fn set_community_standing(
        &self,
        key: &str,
        did: &str,
        state: &str,
        role: &str,
        moderator: bool,
        invited_by: Option<&str>,
    ) -> CoreResult<()> {
        on_pool!(
            self,
            format!(
                "INSERT INTO umbrae_community_member (key, did, {STANDING_COLS}) \
                 VALUES ($1, $2, $3, $4, $5, $6, {PG_NOW_MS}) ON CONFLICT (key, did) DO UPDATE SET \
                 state = excluded.state, role = excluded.role, moderator = excluded.moderator, \
                 invited_by = excluded.invited_by, since = excluded.since"
            ),
            |q, ex| sqlx::query(q)
                .bind(key)
                .bind(did)
                .bind(state)
                .bind(role)
                .bind(moderator)
                .bind(invited_by)
                .execute(ex)
                .await
                .map(|_| ())
                .map_err(db_err)
        )
    }

    /// Forgets an account's standing (it becomes a stranger). Returns
    /// whether it had one.
    pub async fn remove_community_member(&self, key: &str, did: &str) -> CoreResult<bool> {
        on_pool!(
            self,
            "DELETE FROM umbrae_community_member WHERE key = $1 AND did = $2",
            |q, ex| sqlx::query(q)
                .bind(key)
                .bind(did)
                .execute(ex)
                .await
                .map(|r| r.rows_affected() == 1)
                .map_err(db_err)
        )
    }

    /// A member's role, if it's a member.
    pub async fn community_member(
        &self,
        key: &str,
        did: &str,
    ) -> CoreResult<Option<CommunityRole>> {
        on_pool!(
            self,
            "SELECT role, moderator FROM umbrae_community_member \
             WHERE key = $1 AND did = $2 AND state = 'member'",
            |q, ex| sqlx::query_as(q)
                .bind(key)
                .bind(did)
                .fetch_optional(ex)
                .await
                .map_err(db_err)
        )
    }

    /// An account's standing in a community, if it has one.
    pub async fn community_standing(&self, key: &str, did: &str) -> CoreResult<Option<Standing>> {
        let row: Option<StandingRow> = on_pool!(
            self,
            format!(
                "SELECT {STANDING_COLS} FROM umbrae_community_member WHERE key = $1 AND did = $2"
            ),
            |q, ex| sqlx::query_as(q)
                .bind(key)
                .bind(did)
                .fetch_optional(ex)
                .await
                .map_err(db_err)
        )?;
        Ok(row.map(Standing::from))
    }

    /// The accounts in one state in a community, by DID, after `after`.
    pub async fn community_standings(
        &self,
        key: &str,
        state: &str,
        after: Option<&str>,
        limit: i64,
    ) -> CoreResult<Vec<(String, Standing)>> {
        let rows: Vec<(String, String, String, bool, Option<String>, i64)> = on_pool!(
            self,
            format!(
                "SELECT did, {STANDING_COLS} FROM umbrae_community_member \
                 WHERE key = $1 AND state = $2 AND did > $3 ORDER BY did LIMIT $4"
            ),
            |q, ex| sqlx::query_as(q)
                .bind(key)
                .bind(state)
                .bind(after.unwrap_or(""))
                .bind(limit)
                .fetch_all(ex)
                .await
                .map_err(db_err)
        )?;
        Ok(rows
            .into_iter()
            .map(|(did, state, role, moderator, invited_by, since)| {
                (
                    did,
                    Standing::from((state, role, moderator, invited_by, since)),
                )
            })
            .collect())
    }

    /// The communities an account is a member of, by key, after `after`,
    /// with its role and moderator flag in each.
    pub async fn member_communities(
        &self,
        did: &str,
        after: Option<&str>,
        limit: i64,
    ) -> CoreResult<Vec<(Community, CommunityRole)>> {
        type Row = (
            String,
            String,
            String,
            String,
            String,
            String,
            bool,
            Option<String>,
            i64,
            String,
            bool,
        );
        let cols = COMMUNITY_COLS
            .split(", ")
            .map(|c| format!("c.{c}"))
            .collect::<Vec<_>>()
            .join(", ");
        let rows: Vec<Row> = on_pool!(
            self,
            format!(
                "SELECT {cols}, m.role, m.moderator FROM umbrae_community_member m \
                 JOIN umbrae_community c ON c.key = m.key \
                 WHERE m.did = $1 AND m.state = 'member' AND m.key > $2 ORDER BY m.key LIMIT $3"
            ),
            |q, ex| sqlx::query_as(q)
                .bind(did)
                .bind(after.unwrap_or(""))
                .bind(limit)
                .fetch_all(ex)
                .await
                .map_err(db_err)
        )?;
        Ok(rows
            .into_iter()
            .map(|(k, sk, n, d, j, dr, l, lb, c, role, moderator)| {
                (
                    Community::from((k, sk, n, d, j, dr, l, lb, c)),
                    (role, moderator),
                )
            })
            .collect())
    }

    /// Whether this app serves the account's private space.
    pub async fn umbrae_private_registered(&self, did: &str) -> CoreResult<bool> {
        on_pool!(
            self,
            "SELECT EXISTS (SELECT 1 FROM umbrae_private_account WHERE did = $1)",
            |q, ex| sqlx::query_scalar(q)
                .bind(did)
                .fetch_one(ex)
                .await
                .map_err(db_err)
        )
    }
}

// ---------------------------------------------------------------- the Umbrae app's synced copies

/// A space the Umbrae app syncs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncedSpace {
    pub space: String,
    pub authority: String,
    /// Read on a member's delegation: renewed only by the next handoff.
    pub delegated: bool,
    /// umbrae-sync's `SpaceCursor`, as JSON.
    pub cursor: String,
    /// The notification registration's token.
    pub notify_token: String,
    /// When the credential held for it expires (Unix seconds).
    pub expires_at: Option<i64>,
    /// When it was last synced, and last fetched in full (ms).
    pub synced_at: Option<i64>,
    pub full_at: Option<i64>,
    /// When the authority's host last changed (ms).
    pub host_moved_at: Option<i64>,
    /// When the host first answered `SpaceNotFound` after that (ms).
    pub missing_since: Option<i64>,
    /// Kept, but not shown.
    pub unserved: bool,
    pub created_at: i64,
}

type SyncedSpaceRow = (
    String,
    String,
    bool,
    String,
    String,
    Option<i64>,
    Option<i64>,
    Option<i64>,
    Option<i64>,
    Option<i64>,
    bool,
    i64,
);

impl From<SyncedSpaceRow> for SyncedSpace {
    fn from(
        (
            space,
            authority,
            delegated,
            cursor,
            notify_token,
            expires_at,
            synced_at,
            full_at,
            host_moved_at,
            missing_since,
            unserved,
            created_at,
        ): SyncedSpaceRow,
    ) -> Self {
        Self {
            space,
            authority,
            delegated,
            cursor,
            notify_token,
            expires_at,
            synced_at,
            full_at,
            host_moved_at,
            missing_since,
            unserved,
            created_at,
        }
    }
}

const SYNCED_SPACE_COLS: &str = "space, authority, delegated, cursor, notify_token, expires_at, synced_at, full_at, \
     host_moved_at, missing_since, unserved, created_at";

/// A record synced from a space.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncedRecord {
    pub repo: String,
    pub collection: String,
    pub rkey: String,
    pub cid: String,
    /// DRISL.
    pub value: Vec<u8>,
    /// Passed Umbrae's checks; an invalid record is never shown.
    pub valid: bool,
    /// When the app first saw it (ms).
    pub first_seen: i64,
}

type SyncedRecordRow = (String, String, String, String, Vec<u8>, bool, i64);

impl From<SyncedRecordRow> for SyncedRecord {
    fn from((repo, collection, rkey, cid, value, valid, first_seen): SyncedRecordRow) -> Self {
        Self {
            repo,
            collection,
            rkey,
            cid,
            value,
            valid,
            first_seen,
        }
    }
}

/// A record to keep from a sync.
#[derive(Debug, Clone, Copy)]
pub struct PutSyncedRecord<'a> {
    pub repo: &'a str,
    pub collection: &'a str,
    pub rkey: &'a str,
    pub cid: &'a str,
    pub value: &'a [u8],
    pub valid: bool,
}

impl Store {
    /// Starts syncing a space, unless it already is. Returns whether it's
    /// new.
    pub async fn put_synced_space(
        &self,
        space: &str,
        authority: &str,
        delegated: bool,
        cursor: &str,
        notify_token: &str,
    ) -> CoreResult<bool> {
        on_pool!(
            self,
            format!(
                "INSERT INTO umbrae_synced_space \
                 (space, authority, delegated, cursor, notify_token, created_at) \
                 VALUES ($1, $2, $3, $4, $5, {PG_NOW_MS}) ON CONFLICT (space) DO NOTHING"
            ),
            |q, ex| sqlx::query(q)
                .bind(space)
                .bind(authority)
                .bind(delegated)
                .bind(cursor)
                .bind(notify_token)
                .execute(ex)
                .await
                .map(|r| r.rows_affected() == 1)
                .map_err(db_err)
        )
    }

    pub async fn synced_space(&self, space: &str) -> CoreResult<Option<SyncedSpace>> {
        let row: Option<SyncedSpaceRow> = on_pool!(
            self,
            format!("SELECT {SYNCED_SPACE_COLS} FROM umbrae_synced_space WHERE space = $1"),
            |q, ex| sqlx::query_as(q)
                .bind(space)
                .fetch_optional(ex)
                .await
                .map_err(db_err)
        )?;
        Ok(row.map(SyncedSpace::from))
    }

    /// The synced spaces, by ref, after `after`.
    pub async fn synced_spaces(&self, after: &str, limit: i64) -> CoreResult<Vec<SyncedSpace>> {
        let rows: Vec<SyncedSpaceRow> = on_pool!(
            self,
            format!(
                "SELECT {SYNCED_SPACE_COLS} FROM umbrae_synced_space WHERE space > $1 \
                 ORDER BY space LIMIT $2"
            ),
            |q, ex| sqlx::query_as(q)
                .bind(after)
                .bind(limit)
                .fetch_all(ex)
                .await
                .map_err(db_err)
        )?;
        Ok(rows.into_iter().map(SyncedSpace::from).collect())
    }

    /// Marks a synced space due for a sync (a host said it changed).
    /// Returns whether the app syncs it.
    pub async fn mark_synced_space_due(&self, space: &str) -> CoreResult<bool> {
        on_pool!(
            self,
            "UPDATE umbrae_synced_space SET due = TRUE WHERE space = $1",
            |q, ex| sqlx::query(q)
                .bind(space)
                .execute(ex)
                .await
                .map(|r| r.rows_affected() == 1)
                .map_err(db_err)
        )
    }

    /// The synced spaces that need work: due, or no full fetch since
    /// `full_before` (ms), or (one the app renews itself) a credential
    /// missing or expiring before `renew_before` (Unix seconds). A delegated
    /// space only while its credential is good at `now` (Unix seconds): only
    /// a handoff renews it.
    pub async fn synced_spaces_needing(
        &self,
        now: i64,
        renew_before: i64,
        full_before: i64,
        limit: i64,
    ) -> CoreResult<Vec<SyncedSpace>> {
        let rows: Vec<SyncedSpaceRow> = on_pool!(
            self,
            format!(
                "SELECT {SYNCED_SPACE_COLS} FROM umbrae_synced_space WHERE \
                 (delegated AND expires_at > $1 AND (due OR full_at IS NULL OR full_at < $3)) \
                 OR (NOT delegated AND (due OR expires_at IS NULL OR expires_at < $2 \
                 OR full_at IS NULL OR full_at < $3)) ORDER BY space LIMIT $4"
            ),
            |q, ex| sqlx::query_as(q)
                .bind(now)
                .bind(renew_before)
                .bind(full_before)
                .bind(limit)
                .fetch_all(ex)
                .await
                .map_err(db_err)
        )?;
        Ok(rows.into_iter().map(SyncedSpace::from).collect())
    }

    /// The synced spaces whose authority is `did`.
    pub async fn synced_spaces_of(&self, did: &str) -> CoreResult<Vec<SyncedSpace>> {
        let rows: Vec<SyncedSpaceRow> = on_pool!(
            self,
            format!(
                "SELECT {SYNCED_SPACE_COLS} FROM umbrae_synced_space WHERE authority = $1 \
                 ORDER BY space"
            ),
            |q, ex| sqlx::query_as(q)
                .bind(did)
                .fetch_all(ex)
                .await
                .map_err(db_err)
        )?;
        Ok(rows.into_iter().map(SyncedSpace::from).collect())
    }

    /// Notes a handoff answered `unavailable`, for the caller's `wanted`.
    pub async fn put_handoff_retry(&self, space: &str, caller: &str) -> CoreResult<()> {
        on_pool!(
            self,
            format!(
                "INSERT INTO umbrae_handoff_retry (space, caller, at) VALUES ($1, $2, {PG_NOW_MS}) \
                 ON CONFLICT (space, caller) DO UPDATE SET at = excluded.at"
            ),
            |q, ex| sqlx::query(q)
                .bind(space)
                .bind(caller)
                .execute(ex)
                .await
                .map(|_| ())
                .map_err(db_err)
        )
    }

    /// Forgets a space's pending handoffs: one caller's, or everyone's.
    pub async fn clear_handoff_retry(&self, space: &str, caller: Option<&str>) -> CoreResult<()> {
        on_pool!(
            self,
            "DELETE FROM umbrae_handoff_retry WHERE space = $1 AND ($2 = '' OR caller = $2)",
            |q, ex| sqlx::query(q)
                .bind(space)
                .bind(caller.unwrap_or(""))
                .execute(ex)
                .await
                .map(|_| ())
                .map_err(db_err)
        )
    }

    /// The spaces a caller's handoffs are pending for.
    pub async fn handoff_retries(&self, caller: &str) -> CoreResult<Vec<String>> {
        on_pool!(
            self,
            "SELECT space FROM umbrae_handoff_retry WHERE caller = $1 ORDER BY at",
            |q, ex| sqlx::query_scalar(q)
                .bind(caller)
                .fetch_all(ex)
                .await
                .map_err(db_err)
        )
    }

    /// Notes a new credential for a synced space.
    pub async fn set_synced_space_expiry(&self, space: &str, expires_at: i64) -> CoreResult<()> {
        on_pool!(
            self,
            "UPDATE umbrae_synced_space SET expires_at = $2 WHERE space = $1",
            |q, ex| sqlx::query(q)
                .bind(space)
                .bind(expires_at)
                .execute(ex)
                .await
                .map(|_| ())
                .map_err(db_err)
        )
    }

    /// Notes what the host's answers say of a space's availability.
    pub async fn set_synced_space_presence(
        &self,
        space: &str,
        host_moved_at: Option<i64>,
        missing_since: Option<i64>,
        unserved: bool,
    ) -> CoreResult<()> {
        on_pool!(
            self,
            "UPDATE umbrae_synced_space SET host_moved_at = $2, missing_since = $3, unserved = $4 \
             WHERE space = $1",
            |q, ex| sqlx::query(q)
                .bind(space)
                .bind(host_moved_at)
                .bind(missing_since)
                .bind(unserved)
                .execute(ex)
                .await
                .map(|_| ())
                .map_err(db_err)
        )
    }

    /// The CIDs held for a synced space's records: (repo, collection, rkey,
    /// cid).
    pub async fn synced_cids(
        &self,
        space: &str,
    ) -> CoreResult<Vec<(String, String, String, String)>> {
        on_pool!(
            self,
            "SELECT repo, collection, rkey, cid FROM umbrae_synced_record WHERE space = $1",
            |q, ex| sqlx::query_as(q)
                .bind(space)
                .fetch_all(ex)
                .await
                .map_err(db_err)
        )
    }

    /// A synced space's records, optionally of one repo.
    pub async fn synced_records(
        &self,
        space: &str,
        repo: Option<&str>,
    ) -> CoreResult<Vec<SyncedRecord>> {
        let rows: Vec<SyncedRecordRow> = on_pool!(
            self,
            "SELECT repo, collection, rkey, cid, value, valid, first_seen FROM umbrae_synced_record \
             WHERE space = $1 AND ($2 = '' OR repo = $2) ORDER BY repo, collection, rkey",
            |q, ex| sqlx::query_as(q)
                .bind(space)
                .bind(repo.unwrap_or(""))
                .fetch_all(ex)
                .await
                .map_err(db_err)
        )?;
        Ok(rows.into_iter().map(SyncedRecord::from).collect())
    }

    /// The derived roots kept for a community's posts: (uri, root).
    pub async fn kept_roots(&self, skey: &str) -> CoreResult<Vec<(String, String)>> {
        on_pool!(
            self,
            "SELECT uri, root FROM umbrae_post_root WHERE skey = $1",
            |q, ex| sqlx::query_as(q)
                .bind(skey)
                .fetch_all(ex)
                .await
                .map_err(db_err)
        )
    }

    /// Keeps posts' derived roots: (uri, root).
    pub async fn keep_roots(&self, skey: &str, roots: &[(String, String)]) -> CoreResult<()> {
        if roots.is_empty() {
            return Ok(());
        }
        let mut tx = self.begin().await?;
        for (uri, root) in roots {
            on_tx!(
                &mut tx,
                "INSERT INTO umbrae_post_root (uri, skey, root) VALUES ($1, $2, $3) \
                 ON CONFLICT (uri) DO UPDATE SET root = excluded.root",
                |q, ex| sqlx::query(q)
                    .bind(uri)
                    .bind(skey)
                    .bind(root)
                    .execute(ex)
                    .await
                    .map(|_| ())
                    .map_err(db_err)
            )?;
        }
        tx.commit().await
    }

    /// Stops syncing a space and drops its copy.
    pub async fn delete_synced_space(&self, space: &str) -> CoreResult<()> {
        let mut tx = self.begin().await?;
        tx.delete_synced_records(space, None).await?;
        on_tx!(
            &mut tx,
            "DELETE FROM umbrae_synced_space WHERE space = $1",
            |q, ex| sqlx::query(q)
                .bind(space)
                .execute(ex)
                .await
                .map(|_| ())
                .map_err(db_err)
        )?;
        tx.commit().await
    }
}

impl Tx {
    /// Drops a synced space's records, or one repo's.
    pub async fn delete_synced_records(
        &mut self,
        space: &str,
        repo: Option<&str>,
    ) -> CoreResult<()> {
        on_tx!(
            self,
            "DELETE FROM umbrae_synced_record WHERE space = $1 AND ($2 = '' OR repo = $2)",
            |q, ex| sqlx::query(q)
                .bind(space)
                .bind(repo.unwrap_or(""))
                .execute(ex)
                .await
                .map(|_| ())
                .map_err(db_err)
        )
    }

    /// Keeps a synced record, its first sighting kept across updates.
    pub async fn put_synced_record(
        &mut self,
        space: &str,
        r: PutSyncedRecord<'_>,
    ) -> CoreResult<()> {
        on_tx!(
            self,
            format!(
                "INSERT INTO umbrae_synced_record \
                 (space, repo, collection, rkey, cid, value, valid, first_seen) \
                 VALUES ($1, $2, $3, $4, $5, $6, $7, {PG_NOW_MS}) \
                 ON CONFLICT (space, repo, collection, rkey) DO UPDATE SET \
                 cid = excluded.cid, value = excluded.value, valid = excluded.valid"
            ),
            |q, ex| sqlx::query(q)
                .bind(space)
                .bind(r.repo)
                .bind(r.collection)
                .bind(r.rkey)
                .bind(r.cid)
                .bind(r.value)
                .bind(r.valid)
                .execute(ex)
                .await
                .map(|_| ())
                .map_err(db_err)
        )
    }

    pub async fn delete_synced_record(
        &mut self,
        space: &str,
        repo: &str,
        collection: &str,
        rkey: &str,
    ) -> CoreResult<()> {
        on_tx!(
            self,
            "DELETE FROM umbrae_synced_record \
             WHERE space = $1 AND repo = $2 AND collection = $3 AND rkey = $4",
            |q, ex| sqlx::query(q)
                .bind(space)
                .bind(repo)
                .bind(collection)
                .bind(rkey)
                .execute(ex)
                .await
                .map(|_| ())
                .map_err(db_err)
        )
    }

    /// Where a synced space got to: its cursor, and that it synced now
    /// (`full`: every repo fetched whole).
    pub async fn set_synced_cursor(
        &mut self,
        space: &str,
        cursor: &str,
        full: bool,
    ) -> CoreResult<()> {
        on_tx!(
            self,
            format!(
                "UPDATE umbrae_synced_space SET cursor = $2, synced_at = {PG_NOW_MS}, due = FALSE, \
                 full_at = CASE WHEN $3 THEN {PG_NOW_MS} ELSE full_at END WHERE space = $1"
            ),
            |q, ex| sqlx::query(q)
                .bind(space)
                .bind(cursor)
                .bind(full)
                .execute(ex)
                .await
                .map(|_| ())
                .map_err(db_err)
        )
    }
}

// ---------------------------------------------------------------- the Umbrae app's notifications

/// An invitation as it stands: (community key, role, invited_by, state,
/// at, updated_at).
pub type InviteNotice = (String, String, Option<String>, String, i64, Option<i64>);

impl Store {
    /// The caller's seenAt (ms), if stored.
    pub async fn umbrae_seen(&self, did: &str) -> CoreResult<Option<i64>> {
        on_pool!(
            self,
            "SELECT seen_at FROM umbrae_seen WHERE did = $1",
            |q, ex| sqlx::query_scalar(q)
                .bind(did)
                .fetch_optional(ex)
                .await
                .map_err(db_err)
        )
    }

    /// Moves the caller's seenAt forward to `at` (ms); never back.
    pub async fn set_umbrae_seen(&self, did: &str, at: i64) -> CoreResult<()> {
        on_pool!(
            self,
            "INSERT INTO umbrae_seen (did, seen_at) VALUES ($1, $2) ON CONFLICT (did) DO UPDATE \
             SET seen_at = CASE WHEN excluded.seen_at > umbrae_seen.seen_at \
             THEN excluded.seen_at ELSE umbrae_seen.seen_at END",
            |q, ex| sqlx::query(q)
                .bind(did)
                .bind(at)
                .execute(ex)
                .await
                .map(|_| ())
                .map_err(db_err)
        )
    }

    /// Notes a new invitation (replacing any earlier one).
    pub async fn put_invite_notice(
        &self,
        key: &str,
        did: &str,
        role: &str,
        invited_by: Option<&str>,
    ) -> CoreResult<()> {
        on_pool!(
            self,
            format!(
                "INSERT INTO umbrae_invite_notice (key, did, role, invited_by, state, at, updated_at) \
                 VALUES ($1, $2, $3, $4, 'pending', {PG_NOW_MS}, NULL) ON CONFLICT (key, did) DO UPDATE \
                 SET role = excluded.role, invited_by = excluded.invited_by, state = 'pending', \
                 at = excluded.at, updated_at = NULL"
            ),
            |q, ex| sqlx::query(q)
                .bind(key)
                .bind(did)
                .bind(role)
                .bind(invited_by)
                .execute(ex)
                .await
                .map(|_| ())
                .map_err(db_err)
        )
    }

    /// Where a pending invitation now stands: joined, declined or withdrawn.
    pub async fn settle_invite_notice(&self, key: &str, did: &str, state: &str) -> CoreResult<()> {
        on_pool!(
            self,
            format!(
                "UPDATE umbrae_invite_notice SET state = $3, updated_at = {PG_NOW_MS} \
                 WHERE key = $1 AND did = $2 AND state = 'pending'"
            ),
            |q, ex| sqlx::query(q)
                .bind(key)
                .bind(did)
                .bind(state)
                .execute(ex)
                .await
                .map(|_| ())
                .map_err(db_err)
        )
    }

    /// The invitations an account has had.
    pub async fn invite_notices(&self, did: &str) -> CoreResult<Vec<InviteNotice>> {
        on_pool!(
            self,
            "SELECT key, role, invited_by, state, at, updated_at FROM umbrae_invite_notice \
             WHERE did = $1",
            |q, ex| sqlx::query_as(q)
                .bind(did)
                .fetch_all(ex)
                .await
                .map_err(db_err)
        )
    }

    /// Notes that a moderator accepted an account's request.
    pub async fn put_approval_notice(&self, key: &str, did: &str) -> CoreResult<()> {
        on_pool!(
            self,
            format!(
                "INSERT INTO umbrae_approval_notice (key, did, at) VALUES ($1, $2, {PG_NOW_MS}) \
                 ON CONFLICT (key, did) DO UPDATE SET at = excluded.at"
            ),
            |q, ex| sqlx::query(q)
                .bind(key)
                .bind(did)
                .execute(ex)
                .await
                .map(|_| ())
                .map_err(db_err)
        )
    }

    /// The approvals an account has had: (community key, at).
    pub async fn approval_notices(&self, did: &str) -> CoreResult<Vec<(String, i64)>> {
        on_pool!(
            self,
            "SELECT key, at FROM umbrae_approval_notice WHERE did = $1",
            |q, ex| sqlx::query_as(q)
                .bind(did)
                .fetch_all(ex)
                .await
                .map_err(db_err)
        )
    }

    /// Keeps a caller's new-post level until `expires_at` (ms).
    pub async fn put_post_level(&self, did: &str, level: &str, expires_at: i64) -> CoreResult<()> {
        on_pool!(
            self,
            format!(
                "INSERT INTO umbrae_post_level (did, level, at, expires_at) \
                 VALUES ($1, $2, {PG_NOW_MS}, $3) ON CONFLICT (did) DO UPDATE SET \
                 level = excluded.level, at = excluded.at, expires_at = excluded.expires_at"
            ),
            |q, ex| sqlx::query(q)
                .bind(did)
                .bind(level)
                .bind(expires_at)
                .execute(ex)
                .await
                .map(|_| ())
                .map_err(db_err)
        )
    }

    /// A caller's new-post level, if one is current at `now` (ms): (level,
    /// received at).
    pub async fn post_level(&self, did: &str, now: i64) -> CoreResult<Option<(String, i64)>> {
        on_pool!(
            self,
            "SELECT level, at FROM umbrae_post_level WHERE did = $1 AND expires_at > $2",
            |q, ex| sqlx::query_as(q)
                .bind(did)
                .bind(now)
                .fetch_optional(ex)
                .await
                .map_err(db_err)
        )
    }
}

// ---------------------------------------------------------------- the Umbrae app's private accounts

impl Store {
    /// Notes that the app serves `did`'s private space.
    pub async fn register_umbrae_private(&self, did: &str) -> CoreResult<()> {
        on_pool!(
            self,
            format!(
                "INSERT INTO umbrae_private_account (did, registered_at) VALUES ($1, {PG_NOW_MS}) \
                 ON CONFLICT (did) DO NOTHING"
            ),
            |q, ex| sqlx::query(q)
                .bind(did)
                .execute(ex)
                .await
                .map(|_| ())
                .map_err(db_err)
        )
    }

    /// Forgets a private account: its registration, its requests and
    /// unfollows, and its follow rows.
    pub async fn unregister_umbrae_private(&self, did: &str) -> CoreResult<()> {
        let mut tx = self.begin().await?;
        for table in [
            "umbrae_private_account WHERE did = $1",
            "umbrae_follow_request WHERE owner = $1",
            "umbrae_unfollow WHERE owner = $1",
            "umbrae_follow_approved WHERE owner = $1",
        ] {
            on_tx!(&mut tx, format!("DELETE FROM {table}"), |q, ex| {
                sqlx::query(q)
                    .bind(did)
                    .execute(ex)
                    .await
                    .map(|_| ())
                    .map_err(db_err)
            })?;
        }
        tx.commit().await
    }

    /// The private accounts the app serves, of `dids`.
    pub async fn umbrae_private_among(&self, dids: &[String]) -> CoreResult<Vec<String>> {
        let mut out = Vec::new();
        for d in dids {
            if self.umbrae_private_registered(d).await? {
                out.push(d.clone());
            }
        }
        Ok(out)
    }

    /// A pending follow request's time, if there is one.
    pub async fn follow_request(&self, owner: &str, did: &str) -> CoreResult<Option<i64>> {
        on_pool!(
            self,
            "SELECT at FROM umbrae_follow_request WHERE owner = $1 AND did = $2",
            |q, ex| sqlx::query_scalar(q)
                .bind(owner)
                .bind(did)
                .fetch_optional(ex)
                .await
                .map_err(db_err)
        )
    }

    /// Takes a follow request, now; and, for an account that unfollowed,
    /// notes that it asked again.
    pub async fn put_follow_request(&self, owner: &str, did: &str, now: i64) -> CoreResult<()> {
        let mut tx = self.begin().await?;
        on_tx!(
            &mut tx,
            "INSERT INTO umbrae_follow_request (owner, did, at) VALUES ($1, $2, $3) \
             ON CONFLICT (owner, did) DO NOTHING",
            |q, ex| sqlx::query(q)
                .bind(owner)
                .bind(did)
                .bind(now)
                .execute(ex)
                .await
                .map(|_| ())
                .map_err(db_err)
        )?;
        on_tx!(
            &mut tx,
            "UPDATE umbrae_unfollow SET state = 'requested', at = $3 WHERE owner = $1 AND did = $2",
            |q, ex| sqlx::query(q)
                .bind(owner)
                .bind(did)
                .bind(now)
                .execute(ex)
                .await
                .map(|_| ())
                .map_err(db_err)
        )?;
        tx.commit().await
    }

    /// Drops a pending request. With `stand`, an account that had
    /// unfollowed and asked again stands unfollowed once more.
    pub async fn drop_follow_request(
        &self,
        owner: &str,
        did: &str,
        stand: bool,
    ) -> CoreResult<bool> {
        let mut tx = self.begin().await?;
        let dropped = on_tx!(
            &mut tx,
            "DELETE FROM umbrae_follow_request WHERE owner = $1 AND did = $2",
            |q, ex| sqlx::query(q)
                .bind(owner)
                .bind(did)
                .execute(ex)
                .await
                .map(|r| r.rows_affected() == 1)
                .map_err(db_err)
        )?;
        if stand && dropped {
            on_tx!(
                &mut tx,
                "UPDATE umbrae_unfollow SET state = 'standing' WHERE owner = $1 AND did = $2",
                |q, ex| sqlx::query(q)
                    .bind(owner)
                    .bind(did)
                    .execute(ex)
                    .await
                    .map(|_| ())
                    .map_err(db_err)
            )?;
        }
        tx.commit().await?;
        Ok(dropped)
    }

    /// Records an unfollow, now: it stands until the account asks again,
    /// and any pending request goes.
    pub async fn put_unfollow(&self, owner: &str, did: &str, now: i64) -> CoreResult<()> {
        let mut tx = self.begin().await?;
        on_tx!(
            &mut tx,
            "INSERT INTO umbrae_unfollow (owner, did, state, at) VALUES ($1, $2, 'standing', $3) \
             ON CONFLICT (owner, did) DO UPDATE SET state = 'standing', at = excluded.at",
            |q, ex| sqlx::query(q)
                .bind(owner)
                .bind(did)
                .bind(now)
                .execute(ex)
                .await
                .map(|_| ())
                .map_err(db_err)
        )?;
        on_tx!(
            &mut tx,
            "DELETE FROM umbrae_follow_request WHERE owner = $1 AND did = $2",
            |q, ex| sqlx::query(q)
                .bind(owner)
                .bind(did)
                .execute(ex)
                .await
                .map(|_| ())
                .map_err(db_err)
        )?;
        tx.commit().await
    }

    /// An owner's unfollows: (account, state, at).
    pub async fn unfollows(&self, owner: &str) -> CoreResult<Vec<(String, String, i64)>> {
        on_pool!(
            self,
            "SELECT did, state, at FROM umbrae_unfollow WHERE owner = $1",
            |q, ex| sqlx::query_as(q)
                .bind(owner)
                .fetch_all(ex)
                .await
                .map_err(db_err)
        )
    }

    /// An owner's pending requests, oldest first: (account, at).
    pub async fn follow_requests(&self, owner: &str) -> CoreResult<Vec<(String, i64)>> {
        on_pool!(
            self,
            "SELECT did, at FROM umbrae_follow_request WHERE owner = $1 ORDER BY at, did",
            |q, ex| sqlx::query_as(q)
                .bind(owner)
                .fetch_all(ex)
                .await
                .map_err(db_err)
        )
    }

    /// Notes that an approval counted for a requester: its request goes,
    /// and it gets a follow-approved row.
    pub async fn approve_follow_request(&self, owner: &str, did: &str, now: i64) -> CoreResult<()> {
        let mut tx = self.begin().await?;
        on_tx!(
            &mut tx,
            "DELETE FROM umbrae_follow_request WHERE owner = $1 AND did = $2",
            |q, ex| sqlx::query(q)
                .bind(owner)
                .bind(did)
                .execute(ex)
                .await
                .map(|_| ())
                .map_err(db_err)
        )?;
        on_tx!(
            &mut tx,
            "INSERT INTO umbrae_follow_approved (owner, did, at) VALUES ($1, $2, $3) \
             ON CONFLICT (owner, did) DO UPDATE SET at = excluded.at",
            |q, ex| sqlx::query(q)
                .bind(owner)
                .bind(did)
                .bind(now)
                .execute(ex)
                .await
                .map(|_| ())
                .map_err(db_err)
        )?;
        tx.commit().await
    }
}

impl Store {
    /// Every private account the Umbrae app serves.
    pub async fn umbrae_private_accounts(&self) -> CoreResult<Vec<String>> {
        on_pool!(
            self,
            "SELECT did FROM umbrae_private_account ORDER BY did",
            |q, ex| sqlx::query_scalar(q).fetch_all(ex).await.map_err(db_err)
        )
    }
}

impl Store {
    /// The follow-approved rows of a follower: (owner, at).
    pub async fn follow_approvals_of(&self, did: &str) -> CoreResult<Vec<(String, i64)>> {
        on_pool!(
            self,
            "SELECT owner, at FROM umbrae_follow_approved WHERE did = $1",
            |q, ex| sqlx::query_as(q)
                .bind(did)
                .fetch_all(ex)
                .await
                .map_err(db_err)
        )
    }
}

impl Store {
    /// The records a move in `direction` refused: (collection, rkey).
    pub async fn move_refused(
        &self,
        did: &str,
        direction: &str,
    ) -> CoreResult<Vec<(String, String)>> {
        on_pool!(
            self,
            "SELECT collection, rkey FROM umbrae_move_refused WHERE did = $1 AND direction = $2",
            |q, ex| sqlx::query_as(q)
                .bind(did)
                .bind(direction)
                .fetch_all(ex)
                .await
                .map_err(db_err)
        )
    }

    /// Notes a record a move refused.
    pub async fn put_move_refused(
        &self,
        did: &str,
        direction: &str,
        collection: &str,
        rkey: &str,
    ) -> CoreResult<()> {
        on_pool!(
            self,
            "INSERT INTO umbrae_move_refused (did, direction, collection, rkey) \
             VALUES ($1, $2, $3, $4) ON CONFLICT DO NOTHING",
            |q, ex| sqlx::query(q)
                .bind(did)
                .bind(direction)
                .bind(collection)
                .bind(rkey)
                .execute(ex)
                .await
                .map(|_| ())
                .map_err(db_err)
        )
    }
}

impl Store {
    /// Every community the Umbrae app keeps, by key.
    pub async fn communities(&self) -> CoreResult<Vec<Community>> {
        let rows: Vec<CommunityRow> = on_pool!(
            self,
            format!("SELECT {COMMUNITY_COLS} FROM umbrae_community ORDER BY key"),
            |q, ex| sqlx::query_as(q).fetch_all(ex).await.map_err(db_err)
        )?;
        Ok(rows.into_iter().map(Community::from).collect())
    }
}

impl Store {
    /// What the app knows of a remote public post's postgate: its state,
    /// or `None` when it hasn't asked yet.
    pub async fn public_postgate(&self, uri: &str) -> CoreResult<Option<String>> {
        on_pool!(
            self,
            "SELECT state FROM umbrae_public_postgate WHERE uri = $1",
            |q, ex| sqlx::query_scalar(q)
                .bind(uri)
                .fetch_optional(ex)
                .await
                .map_err(db_err)
        )
    }

    /// Notes that the app wants a remote public post's postgate, to be read
    /// at `next_at` (ms); unknown until then.
    pub async fn want_public_postgate(
        &self,
        uri: &str,
        did: &str,
        rkey: &str,
        next_at: i64,
    ) -> CoreResult<()> {
        on_pool!(
            self,
            "INSERT INTO umbrae_public_postgate (uri, did, rkey, state, next_at) \
             VALUES ($1, $2, $3, 'unknown', $4) ON CONFLICT (uri) DO NOTHING",
            |q, ex| sqlx::query(q)
                .bind(uri)
                .bind(did)
                .bind(rkey)
                .bind(next_at)
                .execute(ex)
                .await
                .map(|_| ())
                .map_err(db_err)
        )
    }

    /// The postgates due a read at `now` (ms): (uri, did, rkey).
    pub async fn due_public_postgates(
        &self,
        now: i64,
        limit: i64,
    ) -> CoreResult<Vec<(String, String, String)>> {
        on_pool!(
            self,
            "SELECT uri, did, rkey FROM umbrae_public_postgate WHERE next_at <= $1 \
             ORDER BY next_at LIMIT $2",
            |q, ex| sqlx::query_as(q)
                .bind(now)
                .bind(limit)
                .fetch_all(ex)
                .await
                .map_err(db_err)
        )
    }

    /// Keeps what a read found, and when to read again (ms).
    pub async fn set_public_postgate(
        &self,
        uri: &str,
        state: &str,
        next_at: i64,
    ) -> CoreResult<()> {
        on_pool!(
            self,
            format!(
                "UPDATE umbrae_public_postgate SET state = $2, next_at = $3, \
                 fetched_at = {PG_NOW_MS} WHERE uri = $1"
            ),
            |q, ex| sqlx::query(q)
                .bind(uri)
                .bind(state)
                .bind(next_at)
                .execute(ex)
                .await
                .map(|_| ())
                .map_err(db_err)
        )
    }
}
