//! Each account's `#atproto_kem` key. The public did:key and its publish
//! state live in `kem_key`; the private key is a sealed secret named
//! `kem_key/<did>`, so key backups, restores and rewraps carry it with the
//! other secrets.
//!
//! A key is written once and never replaced (a DID document must never
//! name a KEM key this PDS doesn't hold): [`Tx::put_kem_key`] keeps the
//! key already stored.

use locus_core::CoreResult;
use locus_core::keys::MasterKey;
use zeroize::Zeroizing;

use crate::{PG_NOW_MS, SQLITE_NOW_MS, Store, Tx, db_err};

/// The secret holding an account's KEM private key.
#[must_use]
pub fn kem_secret_name(did: &str) -> String {
    format!("kem_key/{did}")
}

/// An account's KEM key, without its private half.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KemKeyRow {
    pub did: String,
    pub did_key: String,
    pub created_at: i64,
    /// When this PDS saw or put the key in the account's DID document.
    pub published_at: Option<i64>,
    /// Why this PDS can't publish it itself.
    pub unpublishable: Option<String>,
}

type Row = (String, String, i64, Option<i64>, Option<String>);

impl From<Row> for KemKeyRow {
    fn from((did, did_key, created_at, published_at, unpublishable): Row) -> Self {
        Self {
            did,
            did_key,
            created_at,
            published_at,
            unpublishable,
        }
    }
}

const COLS: &str = "did, did_key, created_at, published_at, unpublishable";

impl Tx {
    /// Stores an account's KEM key unless it already has one. Returns the
    /// did:key the account holds after the call: this one, or the one
    /// stored before (which wins).
    pub async fn put_kem_key(
        &mut self,
        did: &str,
        did_key: &str,
        private_key: &[u8],
        key: &MasterKey,
        published: bool,
    ) -> CoreResult<String> {
        let (sqlite, pg) = (
            format!(
                "INSERT INTO kem_key (did, did_key, created_at, published_at) \
                 VALUES (?1, ?2, {SQLITE_NOW_MS}, CASE WHEN ?3 THEN {SQLITE_NOW_MS} END) \
                 ON CONFLICT (did) DO NOTHING"
            ),
            format!(
                "INSERT INTO kem_key (did, did_key, created_at, published_at) \
                 VALUES ($1, $2, {PG_NOW_MS}, CASE WHEN $3 THEN {PG_NOW_MS} END) \
                 ON CONFLICT (did) DO NOTHING"
            ),
        );
        let inserted = match self {
            Tx::Sqlite(t) => sqlx::query(sqlx::AssertSqlSafe(sqlite.as_str()))
                .bind(did)
                .bind(did_key)
                .bind(published)
                .execute(&mut **t)
                .await
                .map(|r| r.rows_affected() == 1),
            Tx::Postgres(t) => sqlx::query(sqlx::AssertSqlSafe(pg.as_str()))
                .bind(did)
                .bind(did_key)
                .bind(published)
                .execute(&mut **t)
                .await
                .map(|r| r.rows_affected() == 1),
        }
        .map_err(db_err)?;
        if inserted {
            // A secret left by an earlier key that never got its row (it
            // can't be in any document) is replaced.
            self.put_secret(&kem_secret_name(did), private_key, key)
                .await?;
            return Ok(did_key.to_owned());
        }
        let held: String = match self {
            Tx::Sqlite(t) => {
                sqlx::query_scalar("SELECT did_key FROM kem_key WHERE did = ?1")
                    .bind(did)
                    .fetch_one(&mut **t)
                    .await
            }
            Tx::Postgres(t) => {
                sqlx::query_scalar("SELECT did_key FROM kem_key WHERE did = $1")
                    .bind(did)
                    .fetch_one(&mut **t)
                    .await
            }
        }
        .map_err(db_err)?;
        Ok(held)
    }

    /// Records that the account's DID document names its KEM key (now), or
    /// why this PDS can't put it there.
    pub async fn set_kem_key_state(
        &mut self,
        did: &str,
        published: bool,
        unpublishable: Option<&str>,
    ) -> CoreResult<()> {
        let (sqlite, pg) = (
            format!(
                "UPDATE kem_key SET published_at = CASE WHEN ?2 THEN {SQLITE_NOW_MS} END, \
                 unpublishable = ?3 WHERE did = ?1"
            ),
            format!(
                "UPDATE kem_key SET published_at = CASE WHEN $2 THEN {PG_NOW_MS} END, \
                 unpublishable = $3 WHERE did = $1"
            ),
        );
        match self {
            Tx::Sqlite(t) => sqlx::query(sqlx::AssertSqlSafe(sqlite.as_str()))
                .bind(did)
                .bind(published)
                .bind(unpublishable)
                .execute(&mut **t)
                .await
                .map(|_| ()),
            Tx::Postgres(t) => sqlx::query(sqlx::AssertSqlSafe(pg.as_str()))
                .bind(did)
                .bind(published)
                .bind(unpublishable)
                .execute(&mut **t)
                .await
                .map(|_| ()),
        }
        .map_err(db_err)
    }

    /// Removes an account's KEM key (account deletion).
    pub async fn delete_kem_key(&mut self, did: &str) -> CoreResult<()> {
        let name = kem_secret_name(did);
        match self {
            Tx::Sqlite(t) => {
                sqlx::query("DELETE FROM kem_key WHERE did = ?1")
                    .bind(did)
                    .execute(&mut **t)
                    .await
                    .map_err(db_err)?;
                sqlx::query("DELETE FROM secret WHERE name = ?1")
                    .bind(&name)
                    .execute(&mut **t)
                    .await
                    .map_err(db_err)?;
            }
            Tx::Postgres(t) => {
                sqlx::query("DELETE FROM kem_key WHERE did = $1")
                    .bind(did)
                    .execute(&mut **t)
                    .await
                    .map_err(db_err)?;
                sqlx::query("DELETE FROM secret WHERE name = $1")
                    .bind(&name)
                    .execute(&mut **t)
                    .await
                    .map_err(db_err)?;
            }
        }
        Ok(())
    }
}

impl Store {
    /// An account's KEM key, if it has one.
    pub async fn kem_key(&self, did: &str) -> CoreResult<Option<KemKeyRow>> {
        let row: Option<Row> = match self {
            Store::Sqlite(p) => {
                sqlx::query_as(sqlx::AssertSqlSafe(format!(
                    "SELECT {COLS} FROM kem_key WHERE did = ?1"
                )))
                .bind(did)
                .fetch_optional(p)
                .await
            }
            Store::Postgres(p) => {
                sqlx::query_as(sqlx::AssertSqlSafe(format!(
                    "SELECT {COLS} FROM kem_key WHERE did = $1"
                )))
                .bind(did)
                .fetch_optional(p)
                .await
            }
        }
        .map_err(db_err)?;
        Ok(row.map(KemKeyRow::from))
    }

    /// An account's KEM private key, opened.
    pub async fn kem_private_key(
        &self,
        did: &str,
        key: &MasterKey,
    ) -> CoreResult<Option<Zeroizing<Vec<u8>>>> {
        if self.kem_key(did).await?.is_none() {
            return Ok(None);
        }
        self.get_secret(&kem_secret_name(did), key).await
    }

    /// Accounts whose KEM key isn't in their DID document yet, after
    /// `after` (by DID), with or without a recorded reason.
    pub async fn unpublished_kem_keys(
        &self,
        after: &str,
        limit: i64,
    ) -> CoreResult<Vec<KemKeyRow>> {
        let rows: Vec<Row> = match self {
            Store::Sqlite(p) => {
                sqlx::query_as(sqlx::AssertSqlSafe(format!(
                    "SELECT {COLS} FROM kem_key WHERE published_at IS NULL AND did > ?1 \
                 ORDER BY did LIMIT ?2"
                )))
                .bind(after)
                .bind(limit)
                .fetch_all(p)
                .await
            }
            Store::Postgres(p) => {
                sqlx::query_as(sqlx::AssertSqlSafe(format!(
                    "SELECT {COLS} FROM kem_key WHERE published_at IS NULL AND did > $1 \
                 ORDER BY did LIMIT $2"
                )))
                .bind(after)
                .bind(limit)
                .fetch_all(p)
                .await
            }
        }
        .map_err(db_err)?;
        Ok(rows.into_iter().map(KemKeyRow::from).collect())
    }

    /// Accounts, after `after` (by DID), whose KEM key is missing (created
    /// before Locus had them) or not yet in their DID document. Those with
    /// a recorded reason it can't be published are left out unless
    /// `retry`. Deleted accounts are left out.
    pub async fn kem_key_candidates(
        &self,
        after: &str,
        limit: i64,
        retry: bool,
    ) -> CoreResult<Vec<String>> {
        let sql = "SELECT a.did FROM account a LEFT JOIN kem_key k ON k.did = a.did \
                   WHERE a.status <> 'deleted' AND a.did > {1} AND (k.did IS NULL \
                   OR (k.published_at IS NULL AND (k.unpublishable IS NULL OR {3}))) \
                   ORDER BY a.did LIMIT {2}";
        let fill =
            |a: &str, b: &str, c: &str| sql.replace("{1}", a).replace("{2}", b).replace("{3}", c);
        match self {
            Store::Sqlite(p) => {
                sqlx::query_scalar(sqlx::AssertSqlSafe(fill("?1", "?2", "?3")))
                    .bind(after)
                    .bind(limit)
                    .bind(retry)
                    .fetch_all(p)
                    .await
            }
            Store::Postgres(p) => {
                sqlx::query_scalar(sqlx::AssertSqlSafe(fill("$1", "$2", "$3")))
                    .bind(after)
                    .bind(limit)
                    .bind(retry)
                    .fetch_all(p)
                    .await
            }
        }
        .map_err(db_err)
    }
}
