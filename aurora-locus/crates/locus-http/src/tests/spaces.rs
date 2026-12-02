//! atproto spaces: an account's own space repo (writes, then reads and
//! sync), and the spaces whose authority is an account here.

use super::*;
use locus_umbrae::umbrae_core::LtHash;

/// An account and a space it's the authority of (the space created in the
/// store, as createSpace will).
async fn owner_with_space(h: &Harness, name: &str) -> (String, String, String) {
    let acct = h
        .create_account(
            &format!("{name}.pds.example.com"),
            &format!("{name}@example.com"),
            "pw",
        )
        .await;
    let did = acct["did"].as_str().unwrap().to_owned();
    let space = format!("at:space/{did}/com.example.room/main");
    let mut tx = h.state.store.begin().await.unwrap();
    tx.create_space(
        &locus_store::spaces::Space {
            uri: space.clone(),
            authority: did.clone(),
            space_type: "com.example.room".into(),
            skey: "main".into(),
            created_at: 1,
            deleted_at: None,
        },
        r#"{"$type":"com.atproto.memberspace.policy"}"#,
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    (did, acct["accessJwt"].as_str().unwrap().to_owned(), space)
}

fn note(text: &str) -> Value {
    json!({"$type": "com.example.note", "text": text})
}

#[tokio::test]
async fn an_account_writes_records_to_its_space_repo() {
    let h = harness(false).await;
    let (did, access, space) = owner_with_space(&h, "spacey").await;
    let create = |rkey: Option<&str>, record: Value| {
        let (h, access, did, space) = (&h, &access, &did, &space);
        let mut body = json!({"space": space, "repo": did, "collection": "com.example.note", "record": record});
        if let Some(k) = rkey {
            body["rkey"] = json!(k);
        }
        async move {
            h.post("com.atproto.space.createRecord", Some(access), body)
                .await
        }
    };

    let outbox_before = h.outbox_kinds(&did).await;
    let (st, v) = create(Some("3jzfcijpj2z2a"), note("one")).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert_eq!(
        v["uri"],
        json!(format!("{space}/{did}/com.example.note/3jzfcijpj2z2a"))
    );
    assert_eq!(v["validationStatus"], "unknown", "an unknown lexicon");
    assert!(v.get("commit").is_none(), "no commit in a space write");
    let cid = v["cid"].as_str().unwrap().to_owned();

    // The repo state: one record, its set hash, one op.
    let state = h
        .state
        .store
        .space_repo_state(&did, &space)
        .await
        .unwrap()
        .unwrap();
    let mut expect = LtHash::new();
    expect.add_record("com.example.note", "3jzfcijpj2z2a", &cid);
    assert_eq!(state.set_hash, expect.state().to_vec());
    let rev1 = state.rev.clone();
    let ops = h
        .state
        .store
        .list_space_ops(&did, &space, None, None, 10)
        .await
        .unwrap();
    assert_eq!(ops.len(), 1);
    assert_eq!(
        (ops[0].op.cid.as_deref(), ops[0].op.prev.as_deref()),
        (Some(cid.as_str()), None)
    );
    // Nothing reached the public repo or the firehose.
    assert_eq!(h.outbox_kinds(&did).await, outbox_before, "no public event");

    // A fresh TID when no rkey is given.
    let (st, v) = create(None, note("two")).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    let rkey2 = v["uri"]
        .as_str()
        .unwrap()
        .rsplit('/')
        .next()
        .unwrap()
        .to_owned();
    assert_eq!(rkey2.len(), 13, "a TID: {rkey2}");

    // The same path twice is refused.
    let (st, v) = create(Some("3jzfcijpj2z2a"), note("again")).await;
    assert_eq!(
        (st, v["error"].as_str()),
        (StatusCode::BAD_REQUEST, Some("RecordAlreadyExists"))
    );

    // putRecord updates; the rev moves on.
    let (st, v) = h
        .post(
            "com.atproto.space.putRecord",
            Some(&access),
            json!({"space": space, "repo": did, "collection": "com.example.note",
                "rkey": "3jzfcijpj2z2a", "record": note("one, edited")}),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{v}");
    let cid1b = v["cid"].as_str().unwrap().to_owned();
    assert_ne!(cid1b, cid);
    let state = h
        .state
        .store
        .space_repo_state(&did, &space)
        .await
        .unwrap()
        .unwrap();
    assert!(state.rev > rev1);
    let ops = h
        .state
        .store
        .list_space_ops(&did, &space, None, None, 10)
        .await
        .unwrap();
    let last = &ops.last().unwrap().op;
    assert_eq!(
        (last.cid.as_deref(), last.prev.as_deref()),
        (Some(cid1b.as_str()), Some(cid.as_str()))
    );

    // deleteRecord removes it; deleting it again commits nothing.
    let delete = || {
        let (h, access, did, space) = (&h, &access, &did, &space);
        async move {
            h.post(
                "com.atproto.space.deleteRecord",
                Some(access),
                json!({"space": space, "repo": did, "collection": "com.example.note", "rkey": "3jzfcijpj2z2a"}),
            )
            .await
        }
    };
    let (st, v) = delete().await;
    assert_eq!((st, v), (StatusCode::OK, json!({})));
    assert!(
        h.state
            .store
            .space_record(&did, &space, "com.example.note", "3jzfcijpj2z2a")
            .await
            .unwrap()
            .is_none()
    );
    let rev_after_delete = h
        .state
        .store
        .space_repo_state(&did, &space)
        .await
        .unwrap()
        .unwrap()
        .rev;
    let (st, _) = delete().await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(
        h.state
            .store
            .space_repo_state(&did, &space)
            .await
            .unwrap()
            .unwrap()
            .rev,
        rev_after_delete
    );

    // The set hash tracks exactly what's left: the TID record.
    let state = h
        .state
        .store
        .space_repo_state(&did, &space)
        .await
        .unwrap()
        .unwrap();
    let left = h
        .state
        .store
        .list_space_records(&did, &space, None, None, 10)
        .await
        .unwrap();
    let mut expect = LtHash::new();
    for r in &left {
        expect.add_record(&r.collection, &r.rkey, &r.cid);
    }
    assert_eq!(left.len(), 1);
    assert_eq!(state.set_hash, expect.state().to_vec());
}

#[tokio::test]
async fn space_writes_are_refused_when_they_must_be() {
    let h = harness(false).await;
    let (did, access, space) = owner_with_space(&h, "refusy").await;
    let post = |body: Value| {
        let (h, access) = (&h, &access);
        async move {
            h.post("com.atproto.space.createRecord", Some(access), body)
                .await
        }
    };

    // The authority's own space must exist here.
    let missing = format!("at:space/{did}/com.example.room/nope");
    let (st, v) = post(json!({"space": missing, "repo": did, "collection": "com.example.note", "record": note("x")})).await;
    assert_eq!(
        (st, v["error"].as_str()),
        (StatusCode::BAD_REQUEST, Some("SpaceNotFound"))
    );
    // Someone else's space needn't: its host decides.
    let elsewhere = "at:space/did:plc:elsewhere/com.example.room/main";
    let (st, v) = post(json!({"space": elsewhere, "repo": did, "collection": "com.example.note", "record": note("x")})).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    // Only one's own repo.
    let (st, _) = post(json!({"space": space, "repo": "did:plc:someoneelse", "collection": "com.example.note", "record": note("x")})).await;
    assert_eq!(st, StatusCode::FORBIDDEN);
    // The published configuration collections are the PDS's.
    for c in ["com.atproto.space.policy", "com.atproto.memberspace.member"] {
        let (st, v) = post(json!({"space": space, "repo": did, "collection": c, "rkey": "self", "record": {"$type": c}})).await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "{c}: {v}");
        assert!(
            v["message"]
                .as_str()
                .unwrap()
                .contains("cannot be written directly"),
            "{v}"
        );
    }
    // Strict space refs: the old at:// form is refused.
    let legacy = format!("at://{did}/space/com.example.room/main");
    let (st, v) = post(json!({"space": legacy, "repo": did, "collection": "com.example.note", "record": note("x")})).await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "{v}");
    // Validation as the reference: a known lexicon is validated.
    let (st, v) = post(
        json!({"space": space, "repo": did, "collection": "app.bsky.feed.post",
        "record": {"$type": "app.bsky.feed.post", "text": 5}}),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "{v}");
    let (st, v) = post(
        json!({"space": space, "repo": did, "collection": "com.example.note",
        "validate": true, "record": note("x")}),
    )
    .await;
    assert_eq!(
        st,
        StatusCode::BAD_REQUEST,
        "an unknown lexicon with validate: {v}"
    );
    // A blob must have been uploaded.
    let (st, v) = post(json!({"space": space, "repo": did, "collection": "com.example.note", "record": {
        "$type": "com.example.note",
        "image": {"$type": "blob", "ref": {"$link": "bafkreibme22gw2h7y2h7tg2fhqotaqjucnbc24deqo72b6mkl2egezxhvy"}, "mimeType": "image/png", "size": 3}
    }})).await;
    assert_eq!(
        (st, v["error"].as_str()),
        (StatusCode::BAD_REQUEST, Some("BlobNotFound")),
        "{v}"
    );
    // A deleted space takes no more writes from its authority.
    let mut tx = h.state.store.begin().await.unwrap();
    tx.tombstone_space(&space, 2).await.unwrap();
    tx.commit().await.unwrap();
    let (st, v) = post(
        json!({"space": space, "repo": did, "collection": "com.example.note", "record": note("x")}),
    )
    .await;
    assert_eq!(
        (st, v["error"].as_str()),
        (StatusCode::BAD_REQUEST, Some("SpaceNotFound"))
    );
}

#[tokio::test]
async fn apply_writes_is_one_commit_and_clear_records_empties_the_repo() {
    let h = harness(false).await;
    let (did, access, space) = owner_with_space(&h, "batchy").await;
    let blob = h
        .upload(&access, b"\x89PNG\r\n\x1a\nfake", "image/png")
        .await;
    let w = |t: &str, rkey: &str, value: Option<Value>| {
        let mut v = json!({"$type": format!("com.atproto.space.applyWrites#{t}"), "collection": "com.example.note", "rkey": rkey});
        if let Some(x) = value {
            v["value"] = x;
        }
        v
    };
    let (st, v) = h
        .post(
            "com.atproto.space.applyWrites",
            Some(&access),
            json!({"space": space, "repo": did, "writes": [
                w("create", "a", Some(note("a"))),
                w("create", "b", Some(json!({"$type": "com.example.note", "image": blob}))),
                w("update", "a", Some(note("a2"))),
                w("delete", "a", None),
            ]}),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{v}");
    let types: Vec<&str> = v["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["$type"].as_str().unwrap())
        .collect();
    assert_eq!(
        types,
        [
            "com.atproto.space.applyWrites#createResult",
            "com.atproto.space.applyWrites#createResult",
            "com.atproto.space.applyWrites#updateResult",
            "com.atproto.space.applyWrites#deleteResult"
        ]
    );
    let ops = h
        .state
        .store
        .list_space_ops(&did, &space, None, None, 10)
        .await
        .unwrap();
    assert_eq!(ops.len(), 4);
    assert!(
        ops.iter().all(|o| o.rev == ops[0].rev),
        "one rev for the batch"
    );
    assert_eq!(ops.iter().map(|o| o.idx).collect::<Vec<_>>(), [0, 1, 2, 3]);
    // The blob is linked and permanent.
    let cid = blob["ref"]["$link"].as_str().unwrap();
    assert!(
        h.state
            .store
            .space_blob_referenced(&did, &space, cid)
            .await
            .unwrap()
    );
    let mut tx = h.state.store.begin().await.unwrap();
    let row = tx.blob_for_update(&did, cid).await.unwrap().unwrap();
    tx.rollback().await.unwrap();
    assert_eq!(row.state, "permanent");

    // Too many writes.
    let many: Vec<Value> = (0..201)
        .map(|i| w("create", &format!("k{i}"), Some(note("x"))))
        .collect();
    let (st, v) = h
        .post(
            "com.atproto.space.applyWrites",
            Some(&access),
            json!({"space": space, "repo": did, "writes": many}),
        )
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "{v}");

    // clearRecords: nothing left, the op log reset, a new rev.
    let before = h
        .state
        .store
        .space_repo_state(&did, &space)
        .await
        .unwrap()
        .unwrap()
        .rev;
    let (st, v) = h
        .post(
            "com.atproto.space.clearRecords",
            Some(&access),
            json!({"space": space, "repo": did}),
        )
        .await;
    assert_eq!((st, v), (StatusCode::OK, json!({})));
    assert!(
        h.state
            .store
            .list_space_records(&did, &space, None, None, 10)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        h.state
            .store
            .list_space_ops(&did, &space, None, None, 10)
            .await
            .unwrap()
            .is_empty()
    );
    let after = h
        .state
        .store
        .space_repo_state(&did, &space)
        .await
        .unwrap()
        .unwrap();
    assert!(after.rev > before);
    assert_eq!(after.set_hash, LtHash::new().state().to_vec());
    assert!(
        !h.state
            .store
            .space_blob_referenced(&did, &space, cid)
            .await
            .unwrap()
    );
}

/// A space credential the authority `did` issues, bound to `key`.
async fn credential(
    h: &Harness,
    did: &str,
    space: &str,
    key: &locus_umbrae::CredentialKey,
) -> String {
    use locus_umbrae::umbrae_core::{SpaceRef, tokens};
    let (_, private) = h
        .state
        .store
        .get_signing_key(did, &h.state.master_key)
        .await
        .unwrap()
        .unwrap();
    let signer = locus_umbrae::k256_signer(&private).unwrap();
    tokens::create_space_credential(
        &SpaceRef::parse(space).unwrap(),
        &key.did_key(),
        &signer,
        locus_core::time::now_ms() / 1000,
        600,
    )
    .unwrap()
}

/// A syncer's GET: the credential presented to `audience`, signed, with
/// an optional `Accept-Signature`.
async fn syncer_get(
    h: &Harness,
    path: &str,
    cred: &str,
    key: &locus_umbrae::CredentialKey,
    audience: &str,
    accept_signature: Option<&str>,
) -> (StatusCode, axum::http::HeaderMap, Vec<u8>) {
    let authorization = format!("Atproto-Space-Credential {cred}");
    let sig = key.sign_use(&authorization, audience);
    let mut hs = vec![
        ("authorization", authorization.as_str()),
        ("atproto-space-audience", audience),
        ("signature-input", sig.signature_input.as_str()),
        ("signature", sig.signature.as_str()),
    ];
    if let Some(a) = accept_signature {
        hs.push(("accept-signature", a));
    }
    h.raw("GET", path, None, Vec::new(), &hs).await
}

fn q(s: &str) -> String {
    url::form_urlencoded::byte_serialize(s.as_bytes()).collect()
}

#[tokio::test]
async fn the_account_and_its_syncers_read_a_space_repo() {
    use locus_umbrae::umbrae_core::mac::{self, MacFields, MacProfile};
    use locus_umbrae::umbrae_core::{Commit, SpaceRef, kem, repo_archive, tokens};
    let h = harness(false).await;
    let (did, access, space) = owner_with_space(&h, "ready").await;
    let space_ref = SpaceRef::parse(&space).unwrap();
    for (rkey, text) in [("3jzfcijpj2z2a", "first"), ("3jzfcijpj2z2b", "second")] {
        let (st, v) = h
            .post(
                "com.atproto.space.createRecord",
                Some(&access),
                json!({"space": space, "repo": did, "collection": "com.example.note", "rkey": rkey, "record": note(text)}),
            )
            .await;
        assert_eq!(st, StatusCode::OK, "{v}");
    }
    let base = format!("space={}&repo={}", q(&space), q(&did));

    // The account reads its own repo, no MAC needed.
    let (st, v) = h
        .call("GET", &format!("/xrpc/com.atproto.space.getRecord?{base}&collection=com.example.note&rkey=3jzfcijpj2z2a"), Some(&access), None)
        .await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert_eq!(v["value"]["text"], "first");
    let (_, v) = h
        .call(
            "GET",
            &format!("/xrpc/com.atproto.space.listRecords?{base}&limit=1"),
            Some(&access),
            None,
        )
        .await;
    assert_eq!(
        v["records"][0]["rkey"], "3jzfcijpj2z2b",
        "newest path first: {v}"
    );
    let (_, v2) = h
        .call(
            "GET",
            &format!(
                "/xrpc/com.atproto.space.listRecords?{base}&cursor={}",
                q(v["cursor"].as_str().unwrap())
            ),
            Some(&access),
            None,
        )
        .await;
    assert_eq!(v2["records"].as_array().unwrap().len(), 1);
    assert_eq!(v2["records"][0]["rkey"], "3jzfcijpj2z2a");
    let (st, v) = h
        .call(
            "GET",
            &format!("/xrpc/com.atproto.space.listRepoOps?{base}"),
            Some(&access),
            None,
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert_eq!(v["ops"].as_array().unwrap().len(), 2);
    assert_eq!(v["ops"][0]["value"]["text"], "first");
    let state = h
        .state
        .store
        .space_repo_state(&did, &space)
        .await
        .unwrap()
        .unwrap();
    let commit = Commit::new(
        &did,
        space_ref.clone(),
        &state.rev,
        &LtHash::from_state(&state.set_hash).unwrap(),
    )
    .unwrap();
    assert_eq!(v["commit"]["rev"], json!(state.rev));

    // Another account can't read it.
    let other = h
        .create_account("nosy.pds.example.com", "nosy@example.com", "pw")
        .await;
    let (st, v) = h
        .call(
            "GET",
            &format!("/xrpc/com.atproto.space.getLatestCommit?{base}"),
            other["accessJwt"].as_str(),
            None,
        )
        .await;
    assert_eq!(
        (st, v["error"].as_str()),
        (StatusCode::BAD_REQUEST, Some("RepoNotFound"))
    );

    // A syncer with the authority's credential, which must ask for a MAC.
    let key = locus_umbrae::CredentialKey::generate();
    let cred = credential(&h, &did, &space, &key).await;
    let commit_path = format!("/xrpc/com.atproto.space.getLatestCommit?{base}");
    let (st, _, body) = syncer_get(&h, &commit_path, &cred, &key, &did, None).await;
    let v: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(
        (st, v["error"].as_str()),
        (StatusCode::BAD_REQUEST, Some("InvalidSpaceMac")),
        "{v}"
    );
    let kem_key = h.state.store.kem_key(&did).await.unwrap().unwrap().did_key;
    let enc = kem::encapsulate(&kem_key).unwrap();
    let ask = mac::format_mac_request(MacProfile::Commit, &enc.key_share);
    let (st, hs, body) = syncer_get(&h, &commit_path, &cred, &key, &did, Some(&ask)).await;
    assert_eq!(st, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let field = |n: &str| hs.get(n).and_then(|v| v.to_str().ok());
    mac::verify_commit_mac(
        &commit,
        &enc,
        &MacFields {
            covered: field("atproto-space-commit"),
            signature_input: field("signature-input"),
            signature: field("signature"),
        },
    )
    .expect("the MAC verifies with the syncer's secret");
    assert!(field("vary").is_some_and(|v| v.contains("Accept-Signature")));

    // getRepo: the whole repo as STAR, MAC'd.
    let (st, hs, body) = syncer_get(
        &h,
        &format!("/xrpc/com.atproto.space.getRepo?{base}"),
        &cred,
        &key,
        &did,
        Some(&mac::format_mac_request(
            MacProfile::Commit,
            &kem::encapsulate(&kem_key).unwrap().key_share,
        )),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(hs.get("content-type").unwrap(), "application/vnd.dasl.star");
    let (archived, records) = repo_archive::read_repo_archive(&body).unwrap();
    assert_eq!(archived, commit);
    assert_eq!(records.len(), 2);

    // The audience must be the repo read; a revoked credential is refused.
    let (st, _, _) = syncer_get(
        &h,
        &commit_path,
        &cred,
        &key,
        "did:plc:someoneelse",
        Some(&ask),
    )
    .await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);
    let jti = tokens::parse(tokens::TokenKind::Credential, &cred)
        .unwrap()
        .claims
        .jti;
    h.state
        .store
        .revoke_space_credentials(&space, &[jti], locus_core::time::now_ms() + 60_000)
        .await
        .unwrap();
    let (st, _, body) = syncer_get(&h, &commit_path, &cred, &key, &did, Some(&ask)).await;
    let v: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(
        (st, v["error"].as_str()),
        (StatusCode::UNAUTHORIZED, Some("CredentialRevoked"))
    );
    // A credential signed by someone other than the authority is refused.
    let mut tampered = cred.clone();
    tampered.push('x');
    let (st, _, _) = syncer_get(&h, &commit_path, &tampered, &key, &did, Some(&ask)).await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);

    // A delegation token for the space, addressed to its host.
    let (st, v) = h
        .call(
            "GET",
            &format!(
                "/xrpc/com.atproto.space.getDelegationToken?space={}",
                q(&space)
            ),
            Some(&access),
            None,
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{v}");
    let t = tokens::parse(tokens::TokenKind::Delegation, v["token"].as_str().unwrap()).unwrap();
    assert_eq!(t.claims.iss, did);
    assert_eq!(t.claims.aud, Some(tokens::space_host_aud(&did)));

    // listSpaces: the space, with this account's repo in it.
    let (st, v) = h
        .call(
            "GET",
            "/xrpc/com.atproto.space.listSpaces",
            Some(&access),
            None,
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert_eq!(v["spaces"][0]["space"], json!(space));
    assert_eq!(v["spaces"][0]["repoRev"], json!(state.rev));
}

#[tokio::test]
async fn a_space_blob_is_served_only_through_the_space() {
    let h = harness(false).await;
    let (did, access, space) = owner_with_space(&h, "blobby").await;
    let blob = h.upload(&access, b"space-only bytes", "text/plain").await;
    let cid = blob["ref"]["$link"].as_str().unwrap().to_owned();
    let (st, v) = h
        .post(
            "com.atproto.space.createRecord",
            Some(&access),
            json!({"space": space, "repo": did, "collection": "com.example.note", "record": {"$type": "com.example.note", "file": blob}}),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{v}");
    // Not on the public sync routes, to anyone.
    let (st, _, _) = h
        .raw(
            "GET",
            &format!("/xrpc/com.atproto.sync.getBlob?did={}&cid={cid}", q(&did)),
            Some(&access),
            Vec::new(),
            &[],
        )
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    // Through the space, with its headers.
    let (st, hs, body) = h
        .raw(
            "GET",
            &format!(
                "/xrpc/com.atproto.space.getBlob?space={}&repo={}&cid={cid}",
                q(&space),
                q(&did)
            ),
            Some(&access),
            Vec::new(),
            &[],
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body, b"space-only bytes");
    assert_eq!(
        hs.get("content-security-policy").unwrap(),
        "default-src 'none'; sandbox"
    );
    let (_, v) = h
        .call(
            "GET",
            &format!(
                "/xrpc/com.atproto.space.listBlobs?space={}&repo={}",
                q(&space),
                q(&did)
            ),
            Some(&access),
            None,
        )
        .await;
    assert_eq!(v["cids"], json!([cid]));
    // Another space's getBlob doesn't serve it.
    let other = format!("at:space/{did}/com.example.room/other");
    let (st, _, _) = h
        .raw(
            "GET",
            &format!(
                "/xrpc/com.atproto.space.getBlob?space={}&repo={}&cid={cid}",
                q(&other),
                q(&did)
            ),
            Some(&access),
            Vec::new(),
            &[],
        )
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
}
