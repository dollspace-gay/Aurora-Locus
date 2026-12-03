//! Space storage: spaces and tombstones, space repos, records, blob links,
//! the op log, and deleting an account's space data.

use super::*;
use crate::spaces::{PutSpaceRecord, Space, SpaceOp, SpaceRepo};

const SPACE: &str = "at:space/did:plc:owner/com.example.room/main";
const OTHER: &str = "at:space/did:plc:owner/com.example.room/side";

fn space(uri: &str, skey: &str) -> Space {
    Space {
        uri: uri.into(),
        authority: "did:plc:owner".into(),
        space_type: "com.example.room".into(),
        skey: skey.into(),
        created_at: 1_000,
        deleted_at: None,
    }
}

async fn put(tx: &mut Tx, repo: &str, sp: &str, rkey: &str, cid: &str, blobs: &[String]) {
    tx.put_space_record(
        repo,
        sp,
        &PutSpaceRecord {
            collection: "com.example.note",
            rkey,
            cid,
            value: &[0xa0],
            repo_rev: "3jzfcijpj2z2a",
            blobs,
        },
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn spaces_keep_their_tombstones() {
    for b in backends().await {
        let (s, n) = (&b.store, b.name);
        let mut tx = s.begin().await.unwrap();
        tx.create_space(
            &space(SPACE, "main"),
            r#"{"$type":"com.atproto.personalspace.policy"}"#,
        )
        .await
        .unwrap();
        tx.commit().await.unwrap();
        assert_eq!(
            s.space(SPACE).await.unwrap(),
            Some(space(SPACE, "main")),
            "{n}"
        );
        assert!(s.space_policy(SPACE).await.unwrap().is_some(), "{n}");

        let mut tx = s.begin().await.unwrap();
        assert!(tx.tombstone_space(SPACE, 2_000).await.unwrap(), "{n}");
        assert!(
            !tx.tombstone_space(SPACE, 3_000).await.unwrap(),
            "{n}: already gone"
        );
        tx.commit().await.unwrap();
        let gone = s.space(SPACE).await.unwrap().unwrap();
        assert_eq!(gone.deleted_at, Some(2_000), "{n}: the tombstone stays");
        assert_eq!(s.space_policy(SPACE).await.unwrap(), None, "{n}");

        // Created again, the tombstone comes back to life (as the reference).
        let mut tx = s.begin().await.unwrap();
        tx.create_space(&space(SPACE, "main"), "{}").await.unwrap();
        tx.commit().await.unwrap();
        assert_eq!(
            s.space(SPACE).await.unwrap().unwrap().deleted_at,
            None,
            "{n}"
        );
        assert_eq!(
            s.space_policy(SPACE).await.unwrap().as_deref(),
            Some("{}"),
            "{n}"
        );
    }
}

#[tokio::test]
async fn a_space_repo_keeps_records_blobs_and_its_op_log() {
    for b in backends().await {
        let (s, n) = (&b.store, b.name);
        let repo = "did:plc:writer";
        let mut tx = s.begin().await.unwrap();
        tx.lock_space_repo(repo, SPACE).await.unwrap();
        assert_eq!(tx.space_repo(repo, SPACE).await.unwrap(), None, "{n}");
        put(
            &mut tx,
            repo,
            SPACE,
            "a",
            "bafya",
            &["bafyblob1".into(), "bafyblob2".into()],
        )
        .await;
        put(&mut tx, repo, SPACE, "b", "bafyb", &[]).await;
        put(&mut tx, repo, OTHER, "a", "bafyz", &["bafyblob1".into()]).await;
        tx.append_space_ops(
            repo,
            SPACE,
            "3jzfcijpj2z2a",
            &[
                SpaceOp {
                    collection: "com.example.note".into(),
                    rkey: "a".into(),
                    cid: Some("bafya".into()),
                    prev: None,
                },
                SpaceOp {
                    collection: "com.example.note".into(),
                    rkey: "b".into(),
                    cid: Some("bafyb".into()),
                    prev: None,
                },
            ],
        )
        .await
        .unwrap();
        let state = SpaceRepo {
            rev: "3jzfcijpj2z2a".into(),
            set_hash: vec![7; 2048],
        };
        tx.set_space_repo(repo, SPACE, &state).await.unwrap();
        tx.commit().await.unwrap();

        assert_eq!(
            s.space_repo_state(repo, SPACE).await.unwrap(),
            Some(state),
            "{n}"
        );
        let a = s
            .space_record(repo, SPACE, "com.example.note", "a")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            (a.cid.as_str(), a.value.as_slice()),
            ("bafya", &[0xa0][..]),
            "{n}"
        );
        assert_eq!(
            s.space_record(repo, SPACE, "com.example.note", "a")
                .await
                .unwrap()
                .map(|r| r.collection),
            Some("com.example.note".into()),
            "{n}"
        );
        // Another repo, or another space, sees nothing.
        assert_eq!(
            s.space_record("did:plc:else", SPACE, "com.example.note", "a")
                .await
                .unwrap(),
            None,
            "{n}"
        );

        // Listing pages in (collection, rkey) order.
        let page = s
            .list_space_records(repo, SPACE, None, None, 1)
            .await
            .unwrap();
        assert_eq!(
            page.iter().map(|r| r.rkey.as_str()).collect::<Vec<_>>(),
            ["a"],
            "{n}"
        );
        let next = s
            .list_space_records(
                repo,
                SPACE,
                Some("com.example.note"),
                Some(("com.example.note", "a")),
                10,
            )
            .await
            .unwrap();
        assert_eq!(
            next.iter().map(|r| r.rkey.as_str()).collect::<Vec<_>>(),
            ["b"],
            "{n}"
        );
        assert!(
            s.list_space_records(repo, SPACE, Some("com.example.other"), None, 10)
                .await
                .unwrap()
                .is_empty(),
            "{n}"
        );

        // Blobs per space.
        assert_eq!(
            s.list_space_blobs(repo, SPACE, None, 10).await.unwrap(),
            ["bafyblob1", "bafyblob2"],
            "{n}"
        );
        assert!(
            s.space_blob_referenced(repo, OTHER, "bafyblob1")
                .await
                .unwrap(),
            "{n}"
        );
        assert!(
            !s.space_blob_referenced(repo, OTHER, "bafyblob2")
                .await
                .unwrap(),
            "{n}"
        );

        // The op log pages and filters by rev.
        let ops = s.list_space_ops(repo, SPACE, None, None, 10).await.unwrap();
        assert_eq!(ops.iter().map(|o| o.idx).collect::<Vec<_>>(), [0, 1], "{n}");
        let rest = s
            .list_space_ops(repo, SPACE, None, Some(("3jzfcijpj2z2a", 0)), 10)
            .await
            .unwrap();
        assert_eq!(rest.len(), 1, "{n}");
        assert!(
            s.list_space_ops(repo, SPACE, Some("3jzfcijpj2z2a"), None, 10)
                .await
                .unwrap()
                .is_empty(),
            "{n}"
        );

        // Replacing a record replaces its blob links; deleting drops them.
        let mut tx = s.begin().await.unwrap();
        put(&mut tx, repo, SPACE, "a", "bafya2", &["bafyblob3".into()]).await;
        assert_eq!(
            tx.space_record_cid(repo, SPACE, "com.example.note", "a")
                .await
                .unwrap()
                .as_deref(),
            Some("bafya2"),
            "{n}"
        );
        assert!(
            tx.delete_space_record(repo, SPACE, "com.example.note", "b")
                .await
                .unwrap(),
            "{n}"
        );
        assert!(
            !tx.delete_space_record(repo, SPACE, "com.example.note", "b")
                .await
                .unwrap(),
            "{n}"
        );
        assert_eq!(
            tx.space_record_cids(repo, SPACE).await.unwrap().len(),
            1,
            "{n}"
        );
        tx.clear_space_oplog(repo, SPACE).await.unwrap();
        tx.commit().await.unwrap();
        assert_eq!(
            s.list_space_blobs(repo, SPACE, None, 10).await.unwrap(),
            ["bafyblob3"],
            "{n}"
        );
        assert!(
            s.list_space_ops(repo, SPACE, None, None, 10)
                .await
                .unwrap()
                .is_empty(),
            "{n}"
        );
    }
}

#[tokio::test]
async fn a_kem_key_is_written_once_and_goes_with_the_account() {
    use locus_core::keys::{MasterKey, SourceKind};
    for b in backends().await {
        let (s, n) = (&b.store, b.name);
        let key = MasterKey::generate(SourceKind::File);
        let did = "did:plc:kem";
        assert_eq!(s.kem_key(did).await.unwrap(), None, "{n}");

        let mut tx = s.begin().await.unwrap();
        let held = tx
            .put_kem_key(did, "did:key:zDnFirst", b"first", &key, false)
            .await
            .unwrap();
        assert_eq!(held, "did:key:zDnFirst", "{n}");
        // A second key never replaces the first.
        let held = tx
            .put_kem_key(did, "did:key:zDnSecond", b"second", &key, true)
            .await
            .unwrap();
        assert_eq!(held, "did:key:zDnFirst", "{n}");
        tx.commit().await.unwrap();
        let row = s.kem_key(did).await.unwrap().unwrap();
        assert_eq!(
            (row.did_key.as_str(), row.published_at),
            ("did:key:zDnFirst", None),
            "{n}"
        );
        assert_eq!(
            s.kem_private_key(did, &key)
                .await
                .unwrap()
                .unwrap()
                .as_slice(),
            b"first",
            "{n}"
        );
        assert_eq!(
            s.unpublished_kem_keys("", 10).await.unwrap().len(),
            1,
            "{n}"
        );

        let mut tx = s.begin().await.unwrap();
        tx.set_kem_key_state(did, false, Some("did-web"))
            .await
            .unwrap();
        tx.commit().await.unwrap();
        assert_eq!(
            s.kem_key(did)
                .await
                .unwrap()
                .unwrap()
                .unpublishable
                .as_deref(),
            Some("did-web"),
            "{n}"
        );
        let mut tx = s.begin().await.unwrap();
        tx.set_kem_key_state(did, true, None).await.unwrap();
        tx.commit().await.unwrap();
        let row = s.kem_key(did).await.unwrap().unwrap();
        assert!(
            row.published_at.is_some() && row.unpublishable.is_none(),
            "{n}"
        );
        assert!(
            s.unpublished_kem_keys("", 10).await.unwrap().is_empty(),
            "{n}"
        );

        let mut tx = s.begin().await.unwrap();
        tx.delete_kem_key(did).await.unwrap();
        tx.commit().await.unwrap();
        assert_eq!(s.kem_key(did).await.unwrap(), None, "{n}");
        assert!(
            s.get_secret(&crate::kem::kem_secret_name(did), &key)
                .await
                .unwrap()
                .is_none(),
            "{n}"
        );
    }
}

#[tokio::test]
async fn deleting_an_account_takes_its_space_repos_and_spaces() {
    for b in backends().await {
        let (s, n) = (&b.store, b.name);
        let mut tx = s.begin().await.unwrap();
        tx.create_space(&space(SPACE, "main"), "{}").await.unwrap();
        tx.create_space(&space(OTHER, "side"), "{}").await.unwrap();
        tx.tombstone_space(OTHER, 5).await.unwrap();
        // The owner's own records, and another account's in the owner's space.
        for repo in ["did:plc:owner", "did:plc:writer"] {
            put(&mut tx, repo, SPACE, "a", "bafya", &["bafyblob".into()]).await;
            tx.append_space_ops(
                repo,
                SPACE,
                "3jzfcijpj2z2a",
                &[SpaceOp {
                    collection: "com.example.note".into(),
                    rkey: "a".into(),
                    cid: Some("bafya".into()),
                    prev: None,
                }],
            )
            .await
            .unwrap();
            tx.set_space_repo(
                repo,
                SPACE,
                &SpaceRepo {
                    rev: "3jzfcijpj2z2a".into(),
                    set_hash: vec![0; 2048],
                },
            )
            .await
            .unwrap();
        }
        tx.commit().await.unwrap();

        // Small batches, until none are left.
        let mut rounds = 0;
        loop {
            let mut tx = s.begin().await.unwrap();
            let gone = tx
                .delete_account_spaces_batch("did:plc:owner", 1)
                .await
                .unwrap();
            tx.commit().await.unwrap();
            if gone == 0 {
                break;
            }
            rounds += 1;
            assert!(rounds < 50, "{n}: deletion doesn't finish");
        }
        assert_eq!(s.space(SPACE).await.unwrap(), None, "{n}");
        assert_eq!(
            s.space(OTHER).await.unwrap(),
            None,
            "{n}: tombstones go too"
        );
        assert_eq!(
            s.space_repo_state("did:plc:owner", SPACE).await.unwrap(),
            None,
            "{n}"
        );
        assert!(
            s.list_space_blobs("did:plc:owner", SPACE, None, 10)
                .await
                .unwrap()
                .is_empty(),
            "{n}"
        );
        // Another account's repo in that space is that account's to delete.
        assert!(
            s.space_repo_state("did:plc:writer", SPACE)
                .await
                .unwrap()
                .is_some(),
            "{n}"
        );
        assert!(
            s.space_record("did:plc:writer", SPACE, "com.example.note", "a")
                .await
                .unwrap()
                .is_some(),
            "{n}"
        );
    }
}
