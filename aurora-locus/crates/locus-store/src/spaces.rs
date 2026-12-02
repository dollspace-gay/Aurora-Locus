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
                let $q: &str = &sqlite;
                let $ex = &mut **t;
                $body
            }
            Tx::Postgres(t) => {
                let $q: &str = &pg;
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
                let $q: &str = &sqlite;
                let $ex = p;
                $body
            }
            Store::Postgres(p) => {
                let $q: &str = &pg;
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
        on_tx!(
            self,
            format!("INSERT INTO space ({SPACE_COLS}) VALUES ($1, $2, $3, $4, $5, NULL)"),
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
                sqlx::query_as(&lite(&sql))
                    .bind(uri)
                    .fetch_optional(&mut **t)
                    .await
            }
            Tx::Postgres(t) => {
                sqlx::query_as(&format!("{sql} FOR UPDATE"))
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

    /// Tombstones a space: its row stays with `deleted_at` set, and its
    /// policy and members go. The authority's records in it go with
    /// [`Tx::clear_space_repo`]. Returns false if there's no live space.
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
        for table in ["space_policy WHERE uri", "space_member WHERE space"] {
            on_tx!(self, format!("DELETE FROM {table} = $1"), |q, ex| {
                sqlx::query(q)
                    .bind(uri)
                    .execute(ex)
                    .await
                    .map(|_| ())
                    .map_err(db_err)
            })?;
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
