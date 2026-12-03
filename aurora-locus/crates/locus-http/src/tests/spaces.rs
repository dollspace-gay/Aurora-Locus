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
    assert_eq!(
        (st, v["error"].as_str()),
        (StatusCode::BAD_REQUEST, Some("InvalidRequest")),
        "{v}"
    );
    // A native record may name at:space URIs where its lexicon says at-uri.
    let parent = format!("{space}/{did}/app.bsky.feed.post/3jzfcijpj2z2a");
    let strong = json!({"uri": parent, "cid": "bafyreie5737gdxlw5i64vzichcalba3z2v5n6icifvx5xytvske7mr3hpm"});
    let (st, v) = post(
        json!({"space": space, "repo": did, "collection": "app.bsky.feed.post", "record": {
        "$type": "app.bsky.feed.post", "text": "a reply", "createdAt": "2026-12-02T00:00:00.000Z",
        "reply": {"root": strong, "parent": strong}}}),
    )
    .await;
    assert_eq!(
        (st, v["validationStatus"].as_str()),
        (StatusCode::OK, Some("valid")),
        "{v}"
    );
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

async fn account(h: &Harness, name: &str) -> (String, String) {
    let a = h
        .create_account(
            &format!("{name}.pds.example.com"),
            &format!("{name}@example.com"),
            "pw",
        )
        .await;
    (
        a["did"].as_str().unwrap().to_owned(),
        a["accessJwt"].as_str().unwrap().to_owned(),
    )
}

/// The writer set: (did, removed), in space rev order.
async fn writers(h: &Harness, space: &str) -> Vec<(String, bool)> {
    h.state
        .store
        .list_space_writers(space, "", 100)
        .await
        .unwrap()
        .into_iter()
        .map(|(d, _, _, _, removed)| (d, removed))
        .collect()
}

#[tokio::test]
async fn an_authority_runs_a_memberspace() {
    let h = harness(false).await;
    let (owner, owner_jwt) = account(&h, "hosty").await;
    let (member, member_jwt) = account(&h, "membery").await;
    let (outsider, outsider_jwt) = account(&h, "outsidery").await;

    let (st, v) = h
        .post(
            "com.atproto.space.createSpace",
            Some(&owner_jwt),
            json!({"spaceType": "com.example.room", "skey": "club", "policy": {
                "$type": "com.atproto.memberspace.policy", "publishPolicy": true, "publishMembers": true,
                "unknownField": 1}}),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{v}");
    let space = v["space"].as_str().unwrap().to_owned();
    assert_eq!(space, format!("at:space/{owner}/com.example.room/club"));
    let (st, v) = h
        .post(
            "com.atproto.space.createSpace",
            Some(&owner_jwt),
            json!({"spaceType": "com.example.room", "skey": "club", "policy": {"$type": "com.atproto.personalspace.policy"}}),
        )
        .await;
    assert_eq!(
        (st, v["error"].as_str()),
        (StatusCode::BAD_REQUEST, Some("SpaceAlreadyExists"))
    );
    let (st, v) = h
        .post(
            "com.atproto.space.createSpace",
            Some(&owner_jwt),
            json!({"spaceType": "com.example.room", "policy": {"$type": "com.example.policy"}}),
        )
        .await;
    assert_eq!(
        (st, v["error"].as_str()),
        (StatusCode::BAD_REQUEST, Some("UnsupportedPolicy"))
    );

    // getSpace: the normalized policy (defaults in, unknown fields out).
    let (st, v) = h
        .call(
            "GET",
            &format!("/xrpc/com.atproto.space.getSpace?space={}", q(&space)),
            Some(&owner_jwt),
            None,
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert_eq!(
        v["policy"],
        json!({"$type": "com.atproto.memberspace.policy", "publicRead": false, "publicWrite": false,
            "publishPolicy": true, "publishMembers": true})
    );
    // The policy is published in the authority's repo in the space, and
    // that write put the authority in the writer set.
    let rec = h
        .state
        .store
        .space_record(&owner, &space, "com.atproto.space.policy", "self")
        .await
        .unwrap();
    assert!(rec.is_some());
    assert_eq!(writers(&h, &space).await, [(owner.clone(), false)]);

    // Members, published too.
    let (st, v) = h
        .post(
            "com.atproto.memberspace.putMembers",
            Some(&owner_jwt),
            json!({"space": space, "members": [{"did": member, "read": true, "write": true}]}),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert!(
        h.state
            .store
            .space_record(&owner, &space, "com.atproto.memberspace.member", &member)
            .await
            .unwrap()
            .is_some()
    );
    let (_, v) = h
        .call(
            "GET",
            &format!(
                "/xrpc/com.atproto.memberspace.listMembers?space={}",
                q(&space)
            ),
            Some(&owner_jwt),
            None,
        )
        .await;
    assert_eq!(
        v["members"],
        json!([{"did": member, "read": true, "write": true}])
    );
    // Only the authority manages it.
    let (st, v) = h
        .post(
            "com.atproto.memberspace.putMembers",
            Some(&member_jwt),
            json!({"space": space, "members": [{"did": outsider, "read": true, "write": true}]}),
        )
        .await;
    assert_eq!(
        (st, v["error"].as_str()),
        (StatusCode::BAD_REQUEST, Some("NotAuthorized"))
    );

    // A member's write puts it in the writer set; an outsider's write
    // commits in its own repo but doesn't count.
    let write = |jwt: &str, did: &str| {
        let body = json!({"space": space, "repo": did, "collection": "com.example.note", "record": note("hi")});
        let (h, jwt) = (&h, jwt.to_owned());
        async move {
            h.post("com.atproto.space.createRecord", Some(&jwt), body)
                .await
        }
    };
    let (st, v) = write(&member_jwt, &member).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    let (st, v) = write(&outsider_jwt, &outsider).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    let set = writers(&h, &space).await;
    assert!(set.contains(&(member.clone(), false)), "{set:?}");
    assert!(!set.iter().any(|(d, _)| *d == outsider), "{set:?}");

    // A syncer lists the writer set with a credential addressed to the
    // authority.
    let key = locus_umbrae::CredentialKey::generate();
    let cred = credential(&h, &owner, &space, &key).await;
    let (st, _, body) = syncer_get(
        &h,
        &format!("/xrpc/com.atproto.space.listWriters?space={}", q(&space)),
        &cred,
        &key,
        &owner,
        None,
    )
    .await;
    let v: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(st, StatusCode::OK, "{v}");
    let repos: Vec<&str> = v["repos"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["repo"].as_str().unwrap())
        .collect();
    assert!(
        repos.contains(&member.as_str()) && repos.contains(&owner.as_str()),
        "{v}"
    );
    assert!(
        v["repos"]
            .as_array()
            .unwrap()
            .iter()
            .all(|r| r["$type"] == "com.atproto.space.defs#repoWrite"),
        "the shared defs, as the reference: {v}"
    );

    // Losing write takes the member out of the set.
    let (st, _) = h
        .post(
            "com.atproto.memberspace.putMembers",
            Some(&owner_jwt),
            json!({"space": space, "members": [{"did": member, "read": true, "write": false}]}),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert!(writers(&h, &space).await.contains(&(member.clone(), true)));

    // A change of policy type drops the members and withdraws their records.
    let (st, v) = h
        .post(
            "com.atproto.space.updateSpace",
            Some(&owner_jwt),
            json!({"space": space, "policy": {"$type": "com.atproto.personalspace.policy"}}),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert!(
        h.state
            .store
            .space_record(&owner, &space, "com.atproto.memberspace.member", &member)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        h.state
            .store
            .space_record(&owner, &space, "com.atproto.space.policy", "self")
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(
        h.state.store.space_member(&space, &member).await.unwrap(),
        None
    );

    // Deleting it: a tombstone, the authority's repo gone.
    let (st, _) = h
        .post(
            "com.atproto.space.deleteSpace",
            Some(&owner_jwt),
            json!({"space": space}),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert!(
        h.state
            .store
            .space(&space)
            .await
            .unwrap()
            .unwrap()
            .deleted_at
            .is_some()
    );
    assert!(
        h.state
            .store
            .space_repo_state(&owner, &space)
            .await
            .unwrap()
            .is_none()
    );
    let (st, v) = h
        .call(
            "GET",
            &format!("/xrpc/com.atproto.space.getSpace?space={}", q(&space)),
            Some(&owner_jwt),
            None,
        )
        .await;
    assert_eq!(
        (st, v["error"].as_str()),
        (StatusCode::BAD_REQUEST, Some("SpaceNotFound"))
    );
}

#[tokio::test]
async fn members_get_credentials_through_their_delegation() {
    let h = harness(false).await;
    let (owner, owner_jwt) = account(&h, "credy").await;
    let (member, member_jwt) = account(&h, "credmember").await;
    let (_, outsider_jwt) = account(&h, "credout").await;
    let (_, v) = h
        .post(
            "com.atproto.space.createSpace",
            Some(&owner_jwt),
            json!({"spaceType": "com.example.room", "skey": "private",
                "policy": {"$type": "com.atproto.memberspace.policy"}}),
        )
        .await;
    let space = v["space"].as_str().unwrap().to_owned();
    h.post(
        "com.atproto.memberspace.putMembers",
        Some(&owner_jwt),
        json!({"space": space, "members": [{"did": member, "read": true, "write": true}]}),
    )
    .await;
    let (st, _) = h
        .post(
            "com.atproto.space.createRecord",
            Some(&owner_jwt),
            json!({"space": space, "repo": owner, "collection": "com.example.note", "record": note("for members")}),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let delegation = |jwt: &str| {
        let (h, jwt, space) = (&h, jwt.to_owned(), space.clone());
        async move {
            let (_, v) = h
                .call(
                    "GET",
                    &format!(
                        "/xrpc/com.atproto.space.getDelegationToken?space={}",
                        q(&space)
                    ),
                    Some(&jwt),
                    None,
                )
                .await;
            v["token"].as_str().unwrap().to_owned()
        }
    };
    let key = locus_umbrae::CredentialKey::generate();
    let authorize = |token: Option<String>| {
        let (h, space, ck) = (&h, space.clone(), key.did_key());
        async move {
            let mut body = json!({"space": space, "credentialKey": ck});
            if let Some(t) = token {
                body["delegationToken"] = json!(t);
            }
            h.post("com.atproto.space.authorizeSpaceSync", None, body)
                .await
        }
    };

    // A member's delegation: a credential, which reads the space's repos.
    let token = delegation(&member_jwt).await;
    let (st, v) = authorize(Some(token.clone())).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    let cred = v["credential"].as_str().unwrap().to_owned();
    assert!(v["spaceRev"].is_string(), "{v}");
    let kem_key = h
        .state
        .store
        .kem_key(&owner)
        .await
        .unwrap()
        .unwrap()
        .did_key;
    let ask = locus_umbrae::umbrae_core::mac::format_mac_request(
        locus_umbrae::umbrae_core::mac::MacProfile::Commit,
        &locus_umbrae::umbrae_core::kem::encapsulate(&kem_key)
            .unwrap()
            .key_share,
    );
    let (st, _, body) = syncer_get(
        &h,
        &format!(
            "/xrpc/com.atproto.space.getRepo?space={}&repo={}",
            q(&space),
            q(&owner)
        ),
        &cred,
        &key,
        &owner,
        Some(&ask),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    // A delegation token works once.
    let (st, v) = authorize(Some(token)).await;
    assert_eq!(
        (st, v["error"].as_str()),
        (StatusCode::BAD_REQUEST, Some("InvalidDelegationToken"))
    );
    // An outsider, or no delegation at all: as though there were no space.
    let (st, v) = authorize(Some(delegation(&outsider_jwt).await)).await;
    assert_eq!(
        (st, v["error"].as_str()),
        (StatusCode::BAD_REQUEST, Some("SpaceNotFound"))
    );
    let (st, v) = authorize(None).await;
    assert_eq!(
        (st, v["error"].as_str()),
        (StatusCode::BAD_REQUEST, Some("SpaceNotFound"))
    );
    // A deleted space says so, to anyone.
    h.post(
        "com.atproto.space.deleteSpace",
        Some(&owner_jwt),
        json!({"space": space}),
    )
    .await;
    let (st, v) = authorize(None).await;
    assert_eq!(
        (st, v["error"].as_str()),
        (StatusCode::BAD_REQUEST, Some("SpaceDeleted"))
    );
}

#[tokio::test]
async fn a_managed_space_fails_closed_when_its_app_is_away() {
    let h = harness(false).await;
    let (owner, owner_jwt) = account(&h, "managey").await;
    let (writer, writer_jwt) = account(&h, "writey").await;
    let (st, v) = h
        .post(
            "com.atproto.space.createSpace",
            Some(&owner_jwt),
            json!({"spaceType": "com.example.room", "skey": "managed", "policy": {
                "$type": "com.atproto.managedspace.policy", "managingApp": "did:web:app.invalid#svc"}}),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{v}");
    let space = v["space"].as_str().unwrap().to_owned();
    // The write commits; telling the host fails upstream (no app to ask),
    // so the notice waits for a retry rather than being refused.
    let (st, v) = h
        .post(
            "com.atproto.space.createRecord",
            Some(&writer_jwt),
            json!({"space": space, "repo": writer, "collection": "com.example.note", "record": note("x")}),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert!(writers(&h, &space).await.iter().all(|(d, _)| *d != writer));
    let queued = h.state.store.due_repo_notifies(i64::MAX, 10).await.unwrap();
    assert!(
        queued
            .iter()
            .any(|(r, sp, ..)| *r == writer && *sp == space),
        "{queued:?}"
    );
    // The authority itself never needs the app.
    let (st, v) = h
        .post(
            "com.atproto.space.createRecord",
            Some(&owner_jwt),
            json!({"space": space, "repo": owner, "collection": "com.example.note", "record": note("x")}),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert!(writers(&h, &space).await.contains(&(owner.clone(), false)));
}

#[tokio::test]
async fn a_space_moves_by_its_archives() {
    let h = harness(false).await;
    let (owner, owner_jwt) = account(&h, "movey").await;
    let (member, _) = account(&h, "movemember").await;
    let (_, v) = h
        .post(
            "com.atproto.space.createSpace",
            Some(&owner_jwt),
            json!({"spaceType": "com.example.room", "skey": "moving", "policy": {
                "$type": "com.atproto.memberspace.policy", "publishPolicy": true}}),
        )
        .await;
    let space = v["space"].as_str().unwrap().to_owned();
    h.post(
        "com.atproto.memberspace.putMembers",
        Some(&owner_jwt),
        json!({"space": space, "members": [{"did": member, "read": true, "write": false}]}),
    )
    .await;
    for rkey in ["3jzfcijpj2z2a", "3jzfcijpj2z2b"] {
        h.post(
            "com.atproto.space.createRecord",
            Some(&owner_jwt),
            json!({"space": space, "repo": owner, "collection": "com.example.note", "rkey": rkey, "record": note(rkey)}),
        )
        .await;
    }
    let base = format!("space={}&repo={}", q(&space), q(&owner));
    let (st, _, star) = h
        .raw(
            "GET",
            &format!("/xrpc/com.atproto.space.getRepo?{base}"),
            Some(&owner_jwt),
            Vec::new(),
            &[],
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let (st, _, meta) = h
        .raw(
            "GET",
            &format!(
                "/xrpc/com.atproto.space.exportSpaceMeta?space={}",
                q(&space)
            ),
            Some(&owner_jwt),
            Vec::new(),
            &[],
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    // Gone here, then brought back from the archives.
    h.post(
        "com.atproto.space.deleteSpace",
        Some(&owner_jwt),
        json!({"space": space}),
    )
    .await;
    let star_ct = [("content-type", "application/vnd.dasl.star")];
    let (st, _, body) = h
        .raw(
            "POST",
            "/xrpc/com.atproto.space.importSpaceMeta",
            Some(&owner_jwt),
            meta,
            &star_ct,
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    assert_eq!(
        h.state.store.space_member(&space, &member).await.unwrap(),
        Some((true, false))
    );
    let (st, _, body) = h
        .raw(
            "POST",
            "/xrpc/com.atproto.space.importRepo",
            Some(&owner_jwt),
            star.clone(),
            &star_ct,
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let records = h
        .state
        .store
        .list_space_records(&owner, &space, Some("com.example.note"), None, 10)
        .await
        .unwrap();
    assert_eq!(records.len(), 2);
    // The policy record is published again from the configuration.
    assert!(
        h.state
            .store
            .space_record(&owner, &space, "com.atproto.space.policy", "self")
            .await
            .unwrap()
            .is_some()
    );
    // And the repo is whole: its archive hashes to its commit.
    let (st, _, again) = h
        .raw(
            "GET",
            &format!("/xrpc/com.atproto.space.getRepo?{base}"),
            Some(&owner_jwt),
            Vec::new(),
            &[],
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let (_, archived) = locus_umbrae::umbrae_core::repo_archive::read_repo_archive(&again)
        .expect("a consistent archive after the import");
    assert_eq!(archived.len(), 3, "two notes and the policy record");

    // Another account's archive isn't this account's to import.
    let (_, other_jwt) = account(&h, "moveother").await;
    let (st, _, body) = h
        .raw(
            "POST",
            "/xrpc/com.atproto.space.importRepo",
            Some(&other_jwt),
            star,
            &star_ct,
        )
        .await;
    let v: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(
        (st, v["error"].as_str()),
        (StatusCode::BAD_REQUEST, Some("RepoMismatch"))
    );
}

#[tokio::test]
async fn an_admin_takes_down_a_space_record() {
    let h = harness(false).await;
    let (did, access, space) = owner_with_space(&h, "takey").await;
    let (_, v) = h
        .post(
            "com.atproto.space.createRecord",
            Some(&access),
            json!({"space": space, "repo": did, "collection": "com.example.note", "rkey": "3jzfcijpj2z2a", "record": note("bad")}),
        )
        .await;
    let uri = v["uri"].as_str().unwrap().to_owned();
    let takedown = |applied: bool| {
        json!({"subject": {"$type": "com.atproto.repo.strongRef", "uri": uri, "cid": v["cid"]},
        "takedown": {"applied": applied, "ref": "case-9"}})
    };
    let update = "/xrpc/com.atproto.admin.updateSubjectStatus";
    let (st, r) = h
        .admin_call("POST", update, &h.basic_admin(), Some(takedown(true)))
        .await;
    assert_eq!(st, StatusCode::OK, "{r}");
    let get = format!(
        "/xrpc/com.atproto.space.getRecord?space={}&repo={}&collection=com.example.note&rkey=3jzfcijpj2z2a",
        q(&space),
        q(&did)
    );
    // Hidden from everyone, its author too; the whole repo isn't handed out.
    let (st, r) = h.call("GET", &get, Some(&access), None).await;
    assert_eq!(
        (st, r["error"].as_str()),
        (StatusCode::BAD_REQUEST, Some("RecordNotFound"))
    );
    let (st, r) = h
        .call(
            "GET",
            &format!(
                "/xrpc/com.atproto.space.getRepo?space={}&repo={}",
                q(&space),
                q(&did)
            ),
            Some(&access),
            None,
        )
        .await;
    assert_eq!(
        (st, r["error"].as_str()),
        (StatusCode::BAD_REQUEST, Some("RecordsTakendown"))
    );
    // Restored.
    let (st, _) = h
        .admin_call("POST", update, &h.basic_admin(), Some(takedown(false)))
        .await;
    assert_eq!(st, StatusCode::OK);
    let (st, _) = h.call("GET", &get, Some(&access), None).await;
    assert_eq!(st, StatusCode::OK);
}

/// Clients detect spaces support with an unauthenticated getSpace: 401
/// AuthMissing here, where a PDS without spaces answers 501.
#[tokio::test]
async fn spaces_support_is_detectable() {
    let h = harness(false).await;
    let (st, v) = h
        .call(
            "GET",
            "/xrpc/com.atproto.space.getSpace?space=at%3Aspace%2Fdid%3Aplc%3Aabc%2Fcom.example.room%2Fx",
            None,
            None,
        )
        .await;
    assert_eq!(
        (st, v["error"].as_str()),
        (StatusCode::UNAUTHORIZED, Some("AuthMissing")),
        "{v}"
    );
}

/// Locus as an Umbrae app: its service entry, client metadata and keys,
/// and an attestation a space host accepts.
#[tokio::test]
async fn locus_as_an_app_has_a_client_identity() {
    let h = harness(false).await;
    let (st, _) = h
        .call("GET", "/umbrae/client-metadata.json", None, None)
        .await;
    assert_eq!(st, StatusCode::NOT_FOUND, "off by default");
    h.state
        .settings
        .set("umbrae.app", json!(true), "test")
        .await
        .unwrap();
    let (_, doc) = h.call("GET", "/.well-known/did.json", None, None).await;
    assert!(
        doc["service"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["id"] == "#umbrae_app"),
        "{doc}"
    );
    let (st, metadata) = h
        .call("GET", "/umbrae/client-metadata.json", None, None)
        .await;
    assert_eq!(st, StatusCode::OK, "{metadata}");
    let (st, jwks) = h.call("GET", "/umbrae/jwks.json", None, None).await;
    assert_eq!(st, StatusCode::OK, "{jwks}");
    let client_id = crate::spaces::app::client_id(&h.state);
    assert_eq!(metadata["client_id"], json!(client_id));
    // As though fetched from the network.
    h.state.oauth_clients.seed(&client_id, metadata.clone());
    h.state
        .oauth_clients
        .seed(metadata["jwks_uri"].as_str().unwrap(), jwks);

    // A public-read space that admits only this app.
    let (owner, owner_jwt) = account(&h, "appspace").await;
    let (_, v) = h
        .post(
            "com.atproto.space.createSpace",
            Some(&owner_jwt),
            json!({"spaceType": "com.example.room", "skey": "apps", "policy": {
                "$type": "com.atproto.memberspace.policy", "publicRead": true, "allowedApps": [client_id]}}),
        )
        .await;
    let space = v["space"].as_str().unwrap().to_owned();
    let key = locus_umbrae::CredentialKey::generate();
    let authorize = |attestation: Option<String>| {
        let (h, space, ck) = (&h, space.clone(), key.did_key());
        async move {
            let mut body = json!({"space": space, "credentialKey": ck});
            if let Some(a) = attestation {
                body["clientAttestation"] = json!(a);
            }
            h.post("com.atproto.space.authorizeSpaceSync", None, body)
                .await
        }
    };
    let (st, v) = authorize(None).await;
    assert_eq!(
        (st, v["error"].as_str()),
        (StatusCode::BAD_REQUEST, Some("AppNotAuthorized"))
    );
    let attestation = crate::spaces::app::attestation(&h.state, &owner)
        .await
        .unwrap();
    let (st, v) = authorize(Some(attestation.clone())).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert!(v["credential"].is_string());
    // An attestation works once.
    let (st, v) = authorize(Some(attestation)).await;
    assert_eq!(
        (st, v["error"].as_str()),
        (StatusCode::BAD_REQUEST, Some("InvalidClientAttestation"))
    );
}

/// The app answers checkAccess for its communities' spaces: the
/// authority writes without asking, the community's labeler may write,
/// nobody else; only the app's own client reads, and only while the
/// authority is a writer.
#[tokio::test]
async fn the_app_decides_who_writes_and_reads_community_spaces() {
    use locus_umbrae::umbrae_lexicons::{CommunityRef, community_skey};
    let h = harness(false).await;
    h.state
        .settings
        .set("umbrae.app", json!(true), "test")
        .await
        .unwrap();
    let app = crate::spaces::app::service_ref(&h.state);
    let skey = community_skey(&CommunityRef::new(&app, "club").unwrap());
    let (writer, writer_jwt) = account(&h, "clubwriter").await;
    let (labeler, labeler_jwt) = account(&h, "clublabeler").await;
    let (outsider, outsider_jwt) = account(&h, "clubout").await;
    h.state
        .store
        .put_community(&locus_store::spaces::Community {
            key: "club".into(),
            skey: skey.clone(),
            name: "The Club".into(),
            description: String::new(),
            join_mode: "invite".into(),
            default_role: "writer".into(),
            listed: false,
            labeler: Some(labeler.clone()),
            created_at: 1,
        })
        .await
        .unwrap();
    h.state
        .store
        .put_community_member("club", &writer, "writer", false)
        .await
        .unwrap();

    // The writer's own community space, managed by this app.
    let (st, v) = h
        .post(
            "com.atproto.space.createSpace",
            Some(&writer_jwt),
            json!({"spaceType": "tools.umbrae.space", "skey": skey, "policy": {
                "$type": "com.atproto.managedspace.policy", "managingApp": app, "publishPolicy": true}}),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{v}");
    let space = v["space"].as_str().unwrap().to_owned();
    let write = |jwt: &str, did: &str, collection: &str| {
        let body = json!({"space": space, "repo": did, "collection": collection, "record": {"$type": collection, "val": "x", "uri": "at://x", "cts": "2026-12-02T00:00:00.000Z"}});
        let (h, jwt) = (&h, jwt.to_owned());
        async move {
            h.post("com.atproto.space.createRecord", Some(&jwt), body)
                .await
        }
    };
    write(&writer_jwt, &writer, "com.example.note").await;
    write(&labeler_jwt, &labeler, "com.atproto.label.record").await;
    write(&outsider_jwt, &outsider, "com.example.note").await;
    let set = writers(&h, &space).await;
    assert!(set.contains(&(writer.clone(), false)), "{set:?}");
    assert!(
        set.contains(&(labeler.clone(), false)),
        "the community's labeler writes: {set:?}"
    );
    assert!(!set.iter().any(|(d, _)| *d == outsider), "{set:?}");

    // Only the app's own client reads it, with no account.
    let (_, metadata) = h
        .call("GET", "/umbrae/client-metadata.json", None, None)
        .await;
    let (_, jwks) = h.call("GET", "/umbrae/jwks.json", None, None).await;
    let client_id = crate::spaces::app::client_id(&h.state);
    h.state.oauth_clients.seed(&client_id, metadata.clone());
    h.state
        .oauth_clients
        .seed(metadata["jwks_uri"].as_str().unwrap(), jwks);
    let key = locus_umbrae::CredentialKey::generate();
    let authorize = |attest: bool| {
        let (h, space, ck, writer) = (&h, space.clone(), key.did_key(), writer.clone());
        async move {
            let mut body = json!({"space": space, "credentialKey": ck});
            if attest {
                body["clientAttestation"] = json!(
                    crate::spaces::app::attestation(&h.state, &writer)
                        .await
                        .unwrap()
                );
            }
            h.post("com.atproto.space.authorizeSpaceSync", None, body)
                .await
        }
    };
    let (st, v) = authorize(true).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    let (st, v) = authorize(false).await;
    assert_eq!(
        (st, v["error"].as_str()),
        (StatusCode::BAD_REQUEST, Some("SpaceNotFound"))
    );
    // A writer demoted to reader: nothing more for anyone.
    h.state
        .store
        .put_community_member("club", &writer, "reader", false)
        .await
        .unwrap();
    let (st, v) = authorize(true).await;
    assert_eq!(
        (st, v["error"].as_str()),
        (StatusCode::BAD_REQUEST, Some("SpaceNotFound"))
    );

    // The method itself needs service auth.
    let (st, _) = h
        .call(
            "GET",
            &format!(
                "/xrpc/com.atproto.managedspace.checkAccess?space={}",
                q(&space)
            ),
            None,
            None,
        )
        .await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);
}

/// A call to this PDS's own Umbrae app, through the caller's session with
/// `atproto-proxy` naming the app.
async fn app_call(
    h: &Harness,
    lxm: &str,
    jwt: &str,
    query: &str,
    body: Option<Value>,
) -> (StatusCode, Value, axum::http::HeaderMap) {
    let app = crate::spaces::app::service_ref(&h.state);
    let mut req = Request::builder()
        .method(if body.is_some() { "POST" } else { "GET" })
        .uri(format!("/xrpc/{lxm}{query}"))
        .header("host", h.state.hostname.clone())
        .header("authorization", format!("Bearer {jwt}"))
        .header("atproto-proxy", app);
    let req = match body {
        Some(b) => {
            req = req.header("content-type", "application/json");
            req.body(Body::from(b.to_string()))
        }
        None => req.body(Body::empty()),
    }
    .unwrap();
    let res = h.app.clone().oneshot(req).await.unwrap();
    let status = res.status();
    let headers = res.headers().clone();
    let bytes = res.into_body().collect().await.unwrap().to_bytes();
    let v = serde_json::from_slice(&bytes)
        .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into()));
    (status, v, headers)
}

fn club(key: &str, join_mode: &str, listed: bool, app: &str) -> locus_store::spaces::Community {
    use locus_umbrae::umbrae_lexicons::{CommunityRef, community_skey};
    locus_store::spaces::Community {
        key: key.into(),
        skey: community_skey(&CommunityRef::new(app, key).unwrap()),
        name: format!("The {key}"),
        description: String::new(),
        join_mode: join_mode.into(),
        default_role: "writer".into(),
        listed,
        labeler: None,
        created_at: 1,
    }
}

/// The membership methods: requests, decisions, invitations, removal and
/// leaving, with moderators alone managing members, and an unlisted
/// community hidden from strangers.
#[tokio::test]
async fn the_app_keeps_community_membership() {
    let h = harness(false).await;
    h.state
        .settings
        .set("umbrae.app", json!(true), "test")
        .await
        .unwrap();
    let app = crate::spaces::app::service_ref(&h.state);
    h.state
        .store
        .put_community(&club("club", "request", false, &app))
        .await
        .unwrap();
    let (moder, mod_jwt) = account(&h, "clubmod").await;
    let (asker, ask_jwt) = account(&h, "clubask").await;
    let (guest, guest_jwt) = account(&h, "clubguest").await;
    h.state
        .store
        .put_community_member("club", &moder, "writer", true)
        .await
        .unwrap();
    let call = |lxm: &str, jwt: &str, query: String, body: Option<Value>| {
        let (h, lxm, jwt) = (&h, format!("tools.umbrae.community.{lxm}"), jwt.to_owned());
        async move {
            let (st, v, _) = app_call(h, &lxm, &jwt, &query, body).await;
            (st, v)
        }
    };
    let err = |r: (StatusCode, Value)| (r.0, r.1["error"].as_str().map(str::to_owned));
    let named = |st: StatusCode, e: &str| (st, Some(e.to_owned()));

    // Unlisted: a stranger can't see it, but can ask to join.
    assert_eq!(
        err(call("getCommunity", &ask_jwt, "?key=club".into(), None).await),
        named(StatusCode::BAD_REQUEST, "CommunityNotFound")
    );
    let (st, v, headers) = app_call(
        &h,
        "tools.umbrae.community.getCommunity",
        &mod_jwt,
        "?key=club",
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert_eq!(v["community"], json!({"app": app, "key": "club"}));
    assert_eq!(
        v["viewer"],
        json!({"state": "member", "role": "writer", "moderator": true})
    );
    assert_eq!(
        v["appClientId"],
        json!(crate::spaces::app::client_id(&h.state))
    );
    assert_eq!(headers["cache-control"], "private, no-store");
    let (st, v) = call(
        "join",
        &ask_jwt,
        String::new(),
        Some(json!({"key": "club"})),
    )
    .await;
    assert_eq!((st, v), (StatusCode::OK, json!({"state": "requested"})));
    let (_, v) = call("getCommunity", &ask_jwt, "?key=club".into(), None).await;
    assert_eq!(
        v["viewer"],
        json!({"state": "requested", "moderator": false})
    );

    // Moderators alone see and decide requests.
    assert_eq!(
        err(call(
            "listMembers",
            &ask_jwt,
            "?key=club&state=requested".into(),
            None
        )
        .await),
        named(StatusCode::FORBIDDEN, "NotAllowed")
    );
    let (st, v) = call(
        "listMembers",
        &mod_jwt,
        "?key=club&state=requested".into(),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert_eq!(v["members"][0]["did"], json!(asker));
    assert_eq!(v["members"][0]["handle"], json!("clubask.pds.example.com"));
    assert_eq!(
        err(call("listMembers", &mod_jwt, "?key=club&limit=0".into(), None).await),
        named(StatusCode::BAD_REQUEST, "InvalidRequest")
    );
    assert_eq!(
        err(call(
            "decide",
            &mod_jwt,
            String::new(),
            Some(json!({"key": "club", "did": guest, "accept": true}))
        )
        .await),
        named(StatusCode::BAD_REQUEST, "NoRequest")
    );
    let (st, v) = call(
        "decide",
        &mod_jwt,
        String::new(),
        Some(json!({"key": "club", "did": asker, "accept": true})),
    )
    .await;
    assert_eq!((st, v), (StatusCode::OK, json!({"state": "member"})));
    assert_eq!(
        h.state
            .store
            .community_member("club", &asker)
            .await
            .unwrap(),
        Some(("writer".into(), false))
    );
    let (_, v) = call("listMyCommunities", &ask_jwt, String::new(), None).await;
    assert_eq!(
        v,
        json!({"communities": [{"community": {"app": app, "key": "club"}, "name": "The club", "role": "writer", "moderator": false}]})
    );

    // Removed: no longer a member, can't rejoin, until invited again.
    let (st, _) = call(
        "remove",
        &mod_jwt,
        String::new(),
        Some(json!({"key": "club", "did": asker})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(
        h.state
            .store
            .community_member("club", &asker)
            .await
            .unwrap(),
        None
    );
    assert_eq!(
        err(call(
            "join",
            &ask_jwt,
            String::new(),
            Some(json!({"key": "club"}))
        )
        .await),
        named(StatusCode::BAD_REQUEST, "Removed")
    );
    assert_eq!(
        err(call("getCommunity", &ask_jwt, "?key=club".into(), None).await),
        named(StatusCode::BAD_REQUEST, "CommunityNotFound")
    );
    let (_, v) = call(
        "invite",
        &mod_jwt,
        String::new(),
        Some(json!({"key": "club", "did": asker, "role": "reader"})),
    )
    .await;
    assert_eq!(v, json!({"state": "invited"}));
    let (_, v) = call(
        "join",
        &ask_jwt,
        String::new(),
        Some(json!({"key": "club"})),
    )
    .await;
    assert_eq!(v, json!({"state": "member"}));
    assert_eq!(
        h.state
            .store
            .community_member("club", &asker)
            .await
            .unwrap(),
        Some(("reader".into(), false))
    );

    // An invitation withdrawn leaves a stranger; only a pending one can be.
    let (_, v) = call(
        "invite",
        &mod_jwt,
        String::new(),
        Some(json!({"key": "club", "did": guest})),
    )
    .await;
    assert_eq!(v, json!({"state": "invited"}));
    let (_, v) = call("getCommunity", &guest_jwt, "?key=club".into(), None).await;
    assert_eq!(
        v["viewer"],
        json!({"state": "invited", "role": "writer", "moderator": false})
    );
    let (st, _) = call(
        "cancelInvitation",
        &mod_jwt,
        String::new(),
        Some(json!({"key": "club", "did": guest})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(
        err(call(
            "cancelInvitation",
            &mod_jwt,
            String::new(),
            Some(json!({"key": "club", "did": guest}))
        )
        .await),
        named(StatusCode::BAD_REQUEST, "InvitationNotPending")
    );
    assert_eq!(
        h.state
            .store
            .community_standing("club", &guest)
            .await
            .unwrap(),
        None
    );

    // Leaving makes a stranger again.
    let (st, _) = call(
        "leave",
        &ask_jwt,
        String::new(),
        Some(json!({"key": "club"})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(
        h.state
            .store
            .community_standing("club", &asker)
            .await
            .unwrap(),
        None
    );

    // Join modes: open admits at once, invite-only refuses.
    h.state
        .store
        .put_community(&club("open", "open", true, &app))
        .await
        .unwrap();
    h.state
        .store
        .put_community(&club("closed", "invite", true, &app))
        .await
        .unwrap();
    let (_, v) = call(
        "join",
        &guest_jwt,
        String::new(),
        Some(json!({"key": "open"})),
    )
    .await;
    assert_eq!(v, json!({"state": "member"}));
    assert_eq!(
        err(call(
            "join",
            &guest_jwt,
            String::new(),
            Some(json!({"key": "closed"}))
        )
        .await),
        named(StatusCode::BAD_REQUEST, "JoinClosed")
    );
    let (_, v) = call("getCommunity", &guest_jwt, "?key=closed".into(), None).await;
    assert_eq!(v["viewer"], json!({"state": "none", "moderator": false}));
    assert_eq!(
        err(call(
            "join",
            &guest_jwt,
            String::new(),
            Some(json!({"key": "nowhere"}))
        )
        .await),
        named(StatusCode::BAD_REQUEST, "CommunityNotFound")
    );
}

/// Another PDS forwards a member's call with a service token addressed to
/// the app; with the app off the methods aren't answered here.
#[tokio::test]
async fn the_app_takes_service_auth_for_community_methods() {
    let h = harness(false).await;
    let app = crate::spaces::app::service_ref(&h.state);
    h.state
        .store
        .put_community(&club("club", "open", true, &app))
        .await
        .unwrap();
    let (_, jwt) = account(&h, "svcjoin").await;
    let token = |lxm: &str| {
        let (h, jwt, aud) = (&h, jwt.clone(), app.clone());
        let lxm = lxm.to_owned();
        async move {
            let (st, v) = h
                .call(
                    "GET",
                    &format!(
                        "/xrpc/com.atproto.server.getServiceAuth?aud={}&lxm={lxm}",
                        q(&aud)
                    ),
                    Some(&jwt),
                    None,
                )
                .await;
            assert_eq!(st, StatusCode::OK, "{v}");
            v["token"].as_str().unwrap().to_owned()
        }
    };
    let get = "/xrpc/tools.umbrae.community.getCommunity?key=club";
    h.state
        .settings
        .set("umbrae.app", json!(true), "test")
        .await
        .unwrap();
    let t = token("tools.umbrae.community.getCommunity").await;
    let (st, v) = h.call("GET", get, Some(&t), None).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert_eq!(v["viewer"]["state"], "none");
    // A token for another method is refused.
    let t = token("tools.umbrae.community.join").await;
    let (st, _) = h.call("GET", get, Some(&t), None).await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);
    // A procedure's token works once.
    let (st, v) = h
        .call(
            "POST",
            "/xrpc/tools.umbrae.community.join",
            Some(&t),
            Some(json!({"key": "club"})),
        )
        .await;
    assert_eq!((st, v), (StatusCode::OK, json!({"state": "member"})));
    let (st, _) = h
        .call(
            "POST",
            "/xrpc/tools.umbrae.community.join",
            Some(&t),
            Some(json!({"key": "club"})),
        )
        .await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);

    // Off: a call proxied to the app isn't answered as one.
    h.state
        .settings
        .set("umbrae.app", json!(false), "test")
        .await
        .unwrap();
    let (st, _, _) = app_call(
        &h,
        "tools.umbrae.community.getCommunity",
        &jwt,
        "?key=club",
        None,
    )
    .await;
    assert_ne!(st, StatusCode::OK);
}

/// registerSpace: the app syncs a writer's community space with its own
/// attestation (here, in process), keeps a checked copy, and takes later
/// writes when the host notifies it. Only writers register, and only a
/// space with a published policy naming the app holds up.
#[tokio::test]
async fn the_app_syncs_a_writers_community_space() {
    let h = harness(false).await;
    h.state
        .settings
        .set("umbrae.app", json!(true), "test")
        .await
        .unwrap();
    let (_, metadata) = h
        .call("GET", "/umbrae/client-metadata.json", None, None)
        .await;
    let (_, jwks) = h.call("GET", "/umbrae/jwks.json", None, None).await;
    let client_id = crate::spaces::app::client_id(&h.state);
    h.state.oauth_clients.seed(&client_id, metadata.clone());
    h.state
        .oauth_clients
        .seed(metadata["jwks_uri"].as_str().unwrap(), jwks);
    let app = crate::spaces::app::service_ref(&h.state);
    let community = club("club", "open", true, &app);
    let skey = community.skey.clone();
    h.state.store.put_community(&community).await.unwrap();
    let (writer, writer_jwt) = account(&h, "syncwriter").await;
    let (reader, reader_jwt) = account(&h, "syncreader").await;
    h.state
        .store
        .put_community_member("club", &writer, "writer", false)
        .await
        .unwrap();
    h.state
        .store
        .put_community_member("club", &reader, "reader", false)
        .await
        .unwrap();
    let create = |jwt: &str, publish: bool| {
        let body = json!({"spaceType": "tools.umbrae.space", "skey": skey, "policy": {
            "$type": "com.atproto.managedspace.policy", "managingApp": app, "publishPolicy": publish}});
        let (h, jwt) = (&h, jwt.to_owned());
        async move {
            let (st, v) = h
                .post("com.atproto.space.createSpace", Some(&jwt), body)
                .await;
            assert_eq!(st, StatusCode::OK, "{v}");
            v["space"].as_str().unwrap().to_owned()
        }
    };
    let space = create(&writer_jwt, true).await;
    let write = |text: &str| {
        let body = json!({"space": space, "repo": writer, "collection": "com.example.note", "record": note(text)});
        let (h, jwt) = (&h, writer_jwt.clone());
        async move {
            let (st, v) = h
                .post("com.atproto.space.createRecord", Some(&jwt), body)
                .await;
            assert_eq!(st, StatusCode::OK, "{v}");
        }
    };
    write("first").await;
    let register = |jwt: &str| {
        let (h, jwt) = (&h, jwt.to_owned());
        async move {
            let (st, v, _) = app_call(
                h,
                "tools.umbrae.community.registerSpace",
                &jwt,
                "",
                Some(json!({"key": "club"})),
            )
            .await;
            (st, v)
        }
    };
    let (st, v) = register(&reader_jwt).await;
    assert_eq!(
        (st, v["error"].as_str()),
        (StatusCode::FORBIDDEN, Some("NotAllowed"))
    );
    let (st, v) = register(&writer_jwt).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    let notes = |h: &Harness| {
        let space = space.clone();
        let store = h.state.store.clone();
        async move {
            store
                .synced_records(&space, None)
                .await
                .unwrap()
                .into_iter()
                .filter(|r| r.collection == "com.example.note")
                .count()
        }
    };
    assert_eq!(notes(&h).await, 1);
    let row = h.state.store.synced_space(&space).await.unwrap().unwrap();
    assert!(row.expires_at.is_some() && row.full_at.is_some(), "{row:?}");

    // A later write: the host notifies the app, which syncs it.
    write("second").await;
    let mut synced = 0;
    for _ in 0..40 {
        crate::spaces::appsync::pass(&h.state).await;
        synced = notes(&h).await;
        if synced == 2 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert_eq!(synced, 2, "the notified write reached the app's copy");

    // Demoted to reader: no longer registers.
    h.state
        .store
        .put_community_member("club", &writer, "reader", false)
        .await
        .unwrap();
    let (st, v) = register(&writer_jwt).await;
    assert_eq!(
        (st, v["error"].as_str()),
        (StatusCode::FORBIDDEN, Some("NotAllowed"))
    );

    // A lookalike at the community's key naming another app is refused
    // before any sync, without asking that app.
    let (look, look_jwt) = account(&h, "synclook").await;
    h.state
        .store
        .put_community_member("club", &look, "writer", false)
        .await
        .unwrap();
    let (st, v) = h
        .post(
            "com.atproto.space.createSpace",
            Some(&look_jwt),
            json!({"spaceType": "tools.umbrae.space", "skey": skey, "policy": {
                "$type": "com.atproto.managedspace.policy", "managingApp": "did:web:nowhere.test#missing_app",
                "publishPolicy": true}}),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{v}");
    let (st, v) = register(&look_jwt).await;
    assert_eq!(
        (st, v["error"].as_str()),
        (StatusCode::BAD_REQUEST, Some("SpaceNotFound")),
        "{v}"
    );

    // A space whose policy isn't published doesn't hold up.
    let (other, other_jwt) = account(&h, "syncother").await;
    h.state
        .store
        .put_community_member("club", &other, "writer", false)
        .await
        .unwrap();
    let unpublished = create(&other_jwt, false).await;
    let (st, v) = register(&other_jwt).await;
    assert_eq!(
        (st, v["error"].as_str()),
        (StatusCode::BAD_REQUEST, Some("SpaceNotFound"))
    );
    assert!(
        h.state
            .store
            .synced_space(&unpublished)
            .await
            .unwrap()
            .is_none()
    );
}

/// putDelegations at the community app: a member hands over its profile
/// space, which the app syncs before `ok`; kinds it doesn't take are
/// `notWanted`, a stranger's handoff too; a withdraw drops the copy, and so
/// does leaving the app's last community.
#[tokio::test]
async fn the_app_takes_a_members_profile_by_handoff() {
    let h = harness(false).await;
    h.state
        .settings
        .set("umbrae.app", json!(true), "test")
        .await
        .unwrap();
    let (_, metadata) = h
        .call("GET", "/umbrae/client-metadata.json", None, None)
        .await;
    let (_, jwks) = h.call("GET", "/umbrae/jwks.json", None, None).await;
    let client_id = crate::spaces::app::client_id(&h.state);
    h.state.oauth_clients.seed(&client_id, metadata.clone());
    h.state
        .oauth_clients
        .seed(metadata["jwks_uri"].as_str().unwrap(), jwks);
    let app = crate::spaces::app::service_ref(&h.state);
    h.state
        .store
        .put_community(&club("club", "open", true, &app))
        .await
        .unwrap();
    let (member, member_jwt) = account(&h, "handmember").await;
    let (_, stranger_jwt) = account(&h, "handstranger").await;
    h.state
        .store
        .put_community_member("club", &member, "reader", false)
        .await
        .unwrap();

    // The member's profile space, with a profile in it.
    let (st, v) = h
        .post(
            "com.atproto.space.createSpace",
            Some(&member_jwt),
            json!({"spaceType": "tools.umbrae.space", "skey": "profile", "policy": {
                "$type": "com.atproto.memberspace.policy", "publishPolicy": true, "publishMembers": true}}),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{v}");
    let space = v["space"].as_str().unwrap().to_owned();
    let (st, v) = h
        .post(
            "com.atproto.space.createRecord",
            Some(&member_jwt),
            json!({"space": space, "repo": member, "collection": "com.example.note", "rkey": "self", "record": note("me")}),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{v}");
    let token = |jwt: &str| {
        let (h, jwt, space) = (&h, jwt.to_owned(), space.clone());
        async move {
            let (st, v) = h
                .call(
                    "GET",
                    &format!(
                        "/xrpc/com.atproto.space.getDelegationToken?space={}",
                        q(&space)
                    ),
                    Some(&jwt),
                    None,
                )
                .await;
            assert_eq!(st, StatusCode::OK, "{v}");
            v["token"].as_str().unwrap().to_owned()
        }
    };
    let put = |jwt: &str, entries: Value| {
        let (h, jwt) = (&h, jwt.to_owned());
        async move {
            let (st, v, _) = app_call(
                h,
                "tools.umbrae.space.putDelegations",
                &jwt,
                "",
                Some(json!({ "delegations": entries })),
            )
            .await;
            assert_eq!(st, StatusCode::OK, "{v}");
            v
        }
    };

    let t = token(&member_jwt).await;
    let other = format!("at:space/{member}/com.example.room/main");
    let v = put(
        &member_jwt,
        json!([{"space": space, "token": t}, {"space": space, "withdraw": true},
               {"space": other, "token": "x"}, {"space": "nope", "token": "x"}]),
    )
    .await;
    assert_eq!(
        v["results"],
        json!([{"space": space, "status": "ok"}, {"space": other, "status": "notWanted"},
               {"space": "nope", "status": "invalid"}]),
        "duplicates fold to the first entry"
    );
    assert_eq!(v["appClientId"], json!(client_id));
    assert_eq!(v["wanted"], json!([]));
    assert!(v["callAgainBy"].is_string());
    let held = h.state.store.synced_space(&space).await.unwrap().unwrap();
    assert!(held.delegated && held.expires_at.is_some(), "{held:?}");
    assert_eq!(
        h.state
            .store
            .synced_records(&space, None)
            .await
            .unwrap()
            .iter()
            .filter(|r| r.collection == "com.example.note")
            .count(),
        1,
        "synced before ok"
    );

    // A token spent already: refused, and the copy stays.
    let v = put(&member_jwt, json!([{"space": space, "token": t}])).await;
    assert_eq!(v["results"][0]["status"], "refused", "{v}");
    assert!(h.state.store.synced_space(&space).await.unwrap().is_some());

    // A stranger to every community: notWanted.
    let v = put(&stranger_jwt, json!([{"space": space, "token": "x"}])).await;
    assert_eq!(v["results"][0]["status"], "notWanted", "{v}");

    // Withdrawn by its authority: dropped.
    let v = put(&member_jwt, json!([{"space": space, "withdraw": true}])).await;
    assert_eq!(v["results"][0]["status"], "withdrawn", "{v}");
    assert!(h.state.store.synced_space(&space).await.unwrap().is_none());

    // Handed over again, then the member leaves: dropped too.
    let t = token(&member_jwt).await;
    let v = put(&member_jwt, json!([{"space": space, "token": t}])).await;
    assert_eq!(v["results"][0]["status"], "ok", "{v}");
    let (st, _, _) = app_call(
        &h,
        "tools.umbrae.community.leave",
        &member_jwt,
        "",
        Some(json!({"key": "club"})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert!(h.state.store.synced_space(&space).await.unwrap().is_none());
}

/// The community reads: listRecords serves a writer's feed to members
/// only, and getBlob its avatar, fetched from the writer's host with the
/// app's credential; nothing to anyone else.
#[tokio::test]
async fn the_app_serves_community_records_to_members() {
    let h = harness(false).await;
    h.state
        .settings
        .set("umbrae.app", json!(true), "test")
        .await
        .unwrap();
    let (_, metadata) = h
        .call("GET", "/umbrae/client-metadata.json", None, None)
        .await;
    let (_, jwks) = h.call("GET", "/umbrae/jwks.json", None, None).await;
    let client_id = crate::spaces::app::client_id(&h.state);
    h.state.oauth_clients.seed(&client_id, metadata.clone());
    h.state
        .oauth_clients
        .seed(metadata["jwks_uri"].as_str().unwrap(), jwks);
    let app = crate::spaces::app::service_ref(&h.state);
    let community = club("club", "open", false, &app);
    let skey = community.skey.clone();
    h.state.store.put_community(&community).await.unwrap();
    let (writer, writer_jwt) = account(&h, "readwriter").await;
    let (reader, reader_jwt) = account(&h, "readreader").await;
    let (_, outsider_jwt) = account(&h, "readout").await;
    for (did, role) in [(&writer, "writer"), (&reader, "reader")] {
        h.state
            .store
            .put_community_member("club", did, role, false)
            .await
            .unwrap();
    }
    let (st, v) = h
        .post(
            "com.atproto.space.createSpace",
            Some(&writer_jwt),
            json!({"spaceType": "tools.umbrae.space", "skey": skey, "policy": {
                "$type": "com.atproto.managedspace.policy", "managingApp": app, "publishPolicy": true}}),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{v}");
    let space = v["space"].as_str().unwrap().to_owned();
    let avatar = h.upload(&writer_jwt, b"\x89PNG avatar", "image/png").await;
    let cid = avatar["ref"]["$link"].as_str().unwrap().to_owned();
    let (st, v) = h
        .post(
            "com.atproto.space.createRecord",
            Some(&writer_jwt),
            json!({"space": space, "repo": writer, "collection": "tools.umbrae.feed", "record": {
                "$type": "tools.umbrae.feed", "name": "Art", "avatar": avatar,
                "authors": [writer], "createdAt": "2026-12-02T00:00:00.000Z"}}),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{v}");
    let (st, v, _) = app_call(
        &h,
        "tools.umbrae.community.registerSpace",
        &writer_jwt,
        "",
        Some(json!({"key": "club"})),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{v}");

    let list = |jwt: &str, query: &str| {
        let (h, jwt, query) = (&h, jwt.to_owned(), query.to_owned());
        async move {
            let (st, v, _) = app_call(
                h,
                "tools.umbrae.community.listRecords",
                &jwt,
                &format!("?key=club&{query}"),
                None,
            )
            .await;
            (st, v)
        }
    };
    let (st, v) = list(&reader_jwt, "collection=tools.umbrae.feed").await;
    assert_eq!(st, StatusCode::OK, "{v}");
    let records = v["records"].as_array().unwrap();
    assert_eq!(records.len(), 1, "{v}");
    assert_eq!(records[0]["author"], json!(writer));
    assert_eq!(records[0]["value"]["name"], "Art");
    assert!(v.get("cursor").is_none(), "a short page is the end");
    let (_, v) = list(&reader_jwt, "collection=app.bsky.feed.post").await;
    assert_eq!(
        v["records"],
        json!([]),
        "not a collection listRecords serves"
    );
    let (st, v) = list(&reader_jwt, "collection=tools.umbrae.feed&limit=0").await;
    assert_eq!(
        (st, v["error"].as_str()),
        (StatusCode::BAD_REQUEST, Some("InvalidRequest"))
    );
    let (st, v) = list(&outsider_jwt, "collection=tools.umbrae.feed").await;
    assert_eq!(
        (st, v["error"].as_str()),
        (StatusCode::BAD_REQUEST, Some("CommunityNotFound")),
        "unlisted, to a stranger"
    );

    let blob = |jwt: &str| {
        let (h, jwt, q) = (&h, jwt.to_owned(), format!("?actor={writer}&cid={cid}"));
        async move {
            let (st, v, headers) =
                app_call(h, "tools.umbrae.community.getBlob", &jwt, &q, None).await;
            (st, v, headers)
        }
    };
    let (st, v, headers) = blob(&reader_jwt).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert_eq!(headers["content-type"], "image/png");
    assert_eq!(headers["cache-control"], "private, no-store");
    let (st, v, _) = blob(&outsider_jwt).await;
    assert_eq!(
        (st, v["error"].as_str()),
        (StatusCode::BAD_REQUEST, Some("BlobNotFound"))
    );
}

/// Community posts: the timeline and getRecords serve post views with
/// counts and reply context from every writer's space; a threadgate on the
/// root refuses a reply at display time.
#[tokio::test]
async fn the_app_serves_community_posts() {
    let h = harness(false).await;
    h.state
        .settings
        .set("umbrae.app", json!(true), "test")
        .await
        .unwrap();
    let (_, metadata) = h
        .call("GET", "/umbrae/client-metadata.json", None, None)
        .await;
    let (_, jwks) = h.call("GET", "/umbrae/jwks.json", None, None).await;
    let client_id = crate::spaces::app::client_id(&h.state);
    h.state.oauth_clients.seed(&client_id, metadata.clone());
    h.state
        .oauth_clients
        .seed(metadata["jwks_uri"].as_str().unwrap(), jwks);
    let app = crate::spaces::app::service_ref(&h.state);
    let community = club("club", "open", true, &app);
    let skey = community.skey.clone();
    h.state.store.put_community(&community).await.unwrap();
    let (a, a_jwt) = account(&h, "posta").await;
    let (b, b_jwt) = account(&h, "postb").await;
    let (r, r_jwt) = account(&h, "postr").await;
    for (did, role) in [(&a, "writer"), (&b, "writer"), (&r, "reader")] {
        h.state
            .store
            .put_community_member("club", did, role, false)
            .await
            .unwrap();
    }
    let mut spaces = Vec::new();
    for (did, jwt) in [(&a, &a_jwt), (&b, &b_jwt)] {
        let (st, v) = h
            .post(
                "com.atproto.space.createSpace",
                Some(jwt),
                json!({"spaceType": "tools.umbrae.space", "skey": skey, "policy": {
                    "$type": "com.atproto.managedspace.policy", "managingApp": app, "publishPolicy": true}}),
            )
            .await;
        assert_eq!(st, StatusCode::OK, "{v}");
        spaces.push((
            did.clone(),
            jwt.clone(),
            v["space"].as_str().unwrap().to_owned(),
        ));
    }
    let write = |i: usize, collection: &str, rkey: Option<&str>, record: Value| {
        let (did, jwt, space) = spaces[i].clone();
        let mut body =
            json!({"space": space, "repo": did, "collection": collection, "record": record});
        if let Some(k) = rkey {
            body["rkey"] = json!(k);
        }
        let h = &h;
        async move {
            let (st, v) = h
                .post("com.atproto.space.createRecord", Some(&jwt), body)
                .await;
            assert_eq!(st, StatusCode::OK, "{v}");
            (
                v["uri"].as_str().unwrap().to_owned(),
                v["cid"].as_str().unwrap().to_owned(),
            )
        }
    };
    let (p1, p1_cid) = write(
        0,
        "tools.umbrae.post",
        Some("3mbaaaaaaaaa2"),
        json!({"$type": "tools.umbrae.post", "text": "hello", "createdAt": "2026-12-02T00:00:00.000Z"}),
    )
    .await;
    let strong = json!({"uri": p1, "cid": p1_cid});
    let (reply, _) = write(
        1,
        "tools.umbrae.post",
        None,
        json!({"$type": "tools.umbrae.post", "text": "hi back", "createdAt": "2026-12-02T00:01:00.000Z",
               "reply": {"root": strong, "parent": strong}}),
    )
    .await;
    let (like, _) = write(
        1,
        "tools.umbrae.like",
        None,
        json!({"$type": "tools.umbrae.like", "subject": strong, "createdAt": "2026-12-02T00:02:00.000Z"}),
    )
    .await;
    let sync_all = || {
        let (h, spaces) = (&h, spaces.clone());
        async move {
            for (_, _, space) in spaces {
                let space = locus_umbrae::umbrae_core::SpaceRef::parse(&space).unwrap();
                crate::spaces::appsync::sync(&h.state, &space, false)
                    .await
                    .unwrap();
            }
        }
    };
    for (_, jwt, _) in &spaces {
        let (st, v, _) = app_call(
            &h,
            "tools.umbrae.community.registerSpace",
            jwt,
            "",
            Some(json!({"key": "club"})),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{v}");
    }
    sync_all().await;

    let timeline = |jwt: &str| {
        let (h, jwt) = (&h, jwt.to_owned());
        async move {
            let (st, v, _) = app_call(
                h,
                "tools.umbrae.community.getTimeline",
                &jwt,
                "?key=club",
                None,
            )
            .await;
            assert_eq!(st, StatusCode::OK, "{v}");
            v
        }
    };
    let v = timeline(&r_jwt).await;
    let items = v["items"].as_array().unwrap();
    assert_eq!(items.len(), 2, "{v}");
    assert_eq!(
        items[0]["post"]["record"]["uri"],
        json!(reply),
        "newest first"
    );
    assert_eq!(
        items[0]["post"]["reply"]["parent"]["$type"],
        "tools.umbrae.community.defs#embeddedPost"
    );
    let root = &items[1]["post"];
    assert_eq!(root["record"]["uri"], json!(p1));
    assert_eq!(
        (root["replyCount"].as_i64(), root["likeCount"].as_i64()),
        (Some(1), Some(1))
    );
    assert_eq!(
        root["viewer"]["replyDisabled"], true,
        "a reader doesn't reply"
    );
    let v = timeline(&b_jwt).await;
    assert_eq!(v["items"][1]["post"]["viewer"]["like"], json!(like));
    assert_eq!(v["items"][1]["post"]["viewer"]["replyDisabled"], false);

    let (st, v, _) = app_call(
        &h,
        "tools.umbrae.community.getRecords",
        &r_jwt,
        &format!("?uris={}&uris={}&uris=nope", q(&p1), q(&like)),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{v}");
    let recs = v["records"].as_array().unwrap();
    assert_eq!(
        recs[0]["$type"], "tools.umbrae.community.defs#postView",
        "{v}"
    );
    assert_eq!(
        recs[1]["$type"], "tools.umbrae.private.getRecords#record",
        "{v}"
    );
    assert_eq!(
        recs[2],
        json!({"$type": "tools.umbrae.private.getRecords#notFound", "uri": "nope"})
    );

    // A feed generator naming this app: its skeleton is the posts the
    // viewer is shown, newest first.
    let (generator, _) = write(
        0,
        "tools.umbrae.feedGenerator",
        None,
        json!({"$type": "tools.umbrae.feedGenerator", "service": app, "displayName": "All",
               "createdAt": "2026-12-02T00:00:30.000Z"}),
    )
    .await;
    sync_all().await;
    let (st, v, _) = app_call(
        &h,
        "tools.umbrae.feed.getFeedSkeleton",
        &r_jwt,
        &format!("?feed={}", q(&generator)),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert_eq!(v["feed"], json!([{"post": reply}, {"post": p1}]), "{v}");
    let (st, v, _) = app_call(
        &h,
        "tools.umbrae.feed.getFeedSkeleton",
        &r_jwt,
        &format!("?feed={}", q(&p1)),
        None,
    )
    .await;
    assert_eq!(
        (st, v["error"].as_str()),
        (StatusCode::BAD_REQUEST, Some("UnknownFeed"))
    );

    // The thread around the root: the reply under it, and the reply's
    // parent above it.
    let (st, v, _) = app_call(
        &h,
        "tools.umbrae.community.getPostThread",
        &r_jwt,
        &format!("?uri={}", q(&p1)),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert_eq!(v["thread"]["post"]["record"]["uri"], json!(p1));
    assert_eq!(
        v["thread"]["replies"][0]["post"]["record"]["uri"],
        json!(reply),
        "{v}"
    );
    let (_, v, _) = app_call(
        &h,
        "tools.umbrae.community.getPostThread",
        &r_jwt,
        &format!("?uri={}", q(&reply)),
        None,
    )
    .await;
    assert_eq!(
        v["thread"]["parent"]["post"]["record"]["uri"],
        json!(p1),
        "{v}"
    );
    let (st, v, _) = app_call(
        &h,
        "tools.umbrae.community.getPostThread",
        &r_jwt,
        &format!("?uri={}&depth=11", q(&p1)),
        None,
    )
    .await;
    assert_eq!(
        (st, v["error"].as_str()),
        (StatusCode::BAD_REQUEST, Some("InvalidRequest"))
    );

    // Its interactions: the reply as a post view, the like as a record.
    let (st, v, _) = app_call(
        &h,
        "tools.umbrae.community.listInteractions",
        &r_jwt,
        &format!("?subject={}", q(&p1)),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{v}");
    let recs = v["records"].as_array().unwrap();
    assert_eq!(recs.len(), 2, "{v}");
    assert_eq!(
        recs[0]["$type"], "tools.umbrae.private.getRecords#record",
        "the like is newest"
    );
    assert_eq!(recs[1]["$type"], "tools.umbrae.community.defs#postView");
    let (_, v, _) = app_call(
        &h,
        "tools.umbrae.community.listInteractions",
        &r_jwt,
        &format!("?subject={}&collection=tools.umbrae.like&limit=1", q(&p1)),
        None,
    )
    .await;
    assert_eq!(v["records"].as_array().unwrap().len(), 1, "{v}");
    assert!(v["cursor"].is_string(), "a full page carries a cursor: {v}");

    // The root's author hides the reply: gone for everyone but its author,
    // still counted.
    write(
        0,
        "tools.umbrae.threadgate",
        Some("3mbaaaaaaaaa2"),
        json!({"$type": "tools.umbrae.threadgate", "post": p1, "hiddenReplies": [reply],
               "createdAt": "2026-12-02T00:02:30.000Z"}),
    )
    .await;
    sync_all().await;
    let v = timeline(&r_jwt).await;
    let items = v["items"].as_array().unwrap();
    assert_eq!(items.len(), 1, "hidden from the reader: {v}");
    assert_eq!(items[0]["post"]["replyCount"], 1, "still counted");
    let v = timeline(&b_jwt).await;
    assert_eq!(
        v["items"].as_array().unwrap().len(),
        2,
        "its author still sees it: {v}"
    );
    let (st, v) = h
        .post(
            "com.atproto.space.deleteRecord",
            Some(&a_jwt),
            json!({"space": spaces[0].2, "repo": a, "collection": "tools.umbrae.threadgate",
                   "rkey": "3mbaaaaaaaaa2"}),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{v}");
    sync_all().await;

    // The root's author gates it to nobody: the reply is refused.
    write(
        0,
        "tools.umbrae.threadgate",
        Some("3mbaaaaaaaaa2"),
        json!({"$type": "tools.umbrae.threadgate", "post": p1, "allow": [], "createdAt": "2026-12-02T00:03:00.000Z"}),
    )
    .await;
    sync_all().await;
    let v = timeline(&b_jwt).await;
    let items = v["items"].as_array().unwrap();
    assert_eq!(items.len(), 1, "{v}");
    assert_eq!(items[0]["post"]["replyCount"], 0);
    assert_eq!(items[0]["post"]["viewer"]["replyDisabled"], true);
    assert_eq!(items[0]["post"]["replyGate"], json!({"allow": []}));

    // A reply naming its parent as a false root stays under the real
    // root's gate, even once that parent is deleted (its root is kept).
    let (reply_uri, reply_cid) = (reply.clone(), {
        let (_, v) = h
            .call(
                "GET",
                &format!(
                    "/xrpc/com.atproto.space.getRecord?space={}&repo={}&collection=tools.umbrae.post&rkey={}",
                    q(&spaces[1].2),
                    q(&b),
                    reply.rsplit('/').next().unwrap()
                ),
                Some(&b_jwt),
                None,
            )
            .await;
        v["cid"].as_str().unwrap_or_default().to_owned()
    });
    let parent = json!({"uri": reply_uri, "cid": reply_cid});
    let (escape, _) = write(
        1,
        "tools.umbrae.post",
        None,
        json!({"$type": "tools.umbrae.post", "text": "around the gate", "createdAt": "2026-12-02T00:04:00.000Z",
               "reply": {"root": parent, "parent": parent}}),
    )
    .await;
    sync_all().await;
    let v = timeline(&r_jwt).await;
    assert_eq!(
        v["items"].as_array().unwrap().len(),
        1,
        "refused under the real root: {v}"
    );
    let (st, v) = h
        .post(
            "com.atproto.space.deleteRecord",
            Some(&b_jwt),
            json!({"space": spaces[1].2, "repo": b, "collection": "tools.umbrae.post",
                   "rkey": reply.rsplit('/').next().unwrap()}),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{v}");
    sync_all().await;
    let v = timeline(&r_jwt).await;
    let shown: Vec<&Value> = v["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| &i["post"]["record"]["uri"])
        .collect();
    assert!(
        !shown.contains(&&json!(escape)),
        "still refused after its parent went: {v}"
    );
}

/// A member's hidden profile, handed to the app: shown to the community's
/// members it lists, without the audience list, and to the owner with it;
/// its avatar likewise; nothing to anyone else.
#[tokio::test]
async fn the_app_shows_a_members_profile_to_its_audience() {
    let h = harness(false).await;
    h.state
        .settings
        .set("umbrae.app", json!(true), "test")
        .await
        .unwrap();
    let (_, metadata) = h
        .call("GET", "/umbrae/client-metadata.json", None, None)
        .await;
    let (_, jwks) = h.call("GET", "/umbrae/jwks.json", None, None).await;
    let client_id = crate::spaces::app::client_id(&h.state);
    h.state.oauth_clients.seed(&client_id, metadata.clone());
    h.state
        .oauth_clients
        .seed(metadata["jwks_uri"].as_str().unwrap(), jwks);
    let app = crate::spaces::app::service_ref(&h.state);
    h.state
        .store
        .put_community(&club("club", "open", true, &app))
        .await
        .unwrap();
    let (owner, owner_jwt) = account(&h, "profowner").await;
    let (viewer, viewer_jwt) = account(&h, "profviewer").await;
    let (_, stranger_jwt) = account(&h, "profstranger").await;
    for did in [&owner, &viewer] {
        h.state
            .store
            .put_community_member("club", did, "reader", false)
            .await
            .unwrap();
    }
    let (st, v) = h
        .post(
            "com.atproto.space.createSpace",
            Some(&owner_jwt),
            json!({"spaceType": "tools.umbrae.space", "skey": "profile", "policy": {
                "$type": "com.atproto.memberspace.policy", "publishPolicy": true, "publishMembers": true}}),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{v}");
    let space = v["space"].as_str().unwrap().to_owned();
    let avatar = h.upload(&owner_jwt, b"\x89PNG me", "image/png").await;
    let cid = avatar["ref"]["$link"].as_str().unwrap().to_owned();
    let (st, v) = h
        .post(
            "com.atproto.space.createRecord",
            Some(&owner_jwt),
            json!({"space": space, "repo": owner, "collection": "tools.umbrae.profile", "rkey": "self",
                   "record": {"$type": "tools.umbrae.profile", "displayName": "Owner", "avatar": avatar,
                              "createdAt": "2026-12-02T00:00:00.000Z",
                              "audiences": [{"$type": "tools.umbrae.profile#communityAudience",
                                             "community": {"app": app, "key": "club"}}]}}),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{v}");
    let (_, v) = h
        .call(
            "GET",
            &format!(
                "/xrpc/com.atproto.space.getDelegationToken?space={}",
                q(&space)
            ),
            Some(&owner_jwt),
            None,
        )
        .await;
    let token = v["token"].as_str().unwrap().to_owned();
    let (st, v, _) = app_call(
        &h,
        "tools.umbrae.space.putDelegations",
        &owner_jwt,
        "",
        Some(json!({"delegations": [{"space": space, "token": token}]})),
    )
    .await;
    assert_eq!(
        (st, &v["results"][0]["status"]),
        (StatusCode::OK, &json!("ok")),
        "{v}"
    );

    let profile = |jwt: &str| {
        let (h, jwt, q) = (&h, jwt.to_owned(), format!("?actor={owner}"));
        async move {
            let (st, v, _) = app_call(h, "tools.umbrae.actor.getProfile", &jwt, &q, None).await;
            (st, v)
        }
    };
    let (st, v) = profile(&viewer_jwt).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert_eq!(v["profile"]["displayName"], "Owner");
    assert!(
        v["profile"].get("audiences").is_none(),
        "the list is the owner's: {v}"
    );
    let (_, v) = profile(&owner_jwt).await;
    assert!(v["profile"]["audiences"].is_array(), "{v}");
    let (st, v) = profile(&stranger_jwt).await;
    assert_eq!(
        (st, v["error"].as_str()),
        (StatusCode::BAD_REQUEST, Some("ProfileNotFound"))
    );

    let blob = |jwt: &str| {
        let (h, jwt, q) = (&h, jwt.to_owned(), format!("?actor={owner}&cid={cid}"));
        async move {
            let (st, v, headers) =
                app_call(h, "tools.umbrae.actor.getProfileBlob", &jwt, &q, None).await;
            (st, v, headers)
        }
    };
    let (st, v, headers) = blob(&viewer_jwt).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert_eq!(headers["content-type"], "image/png");
    let (st, v, _) = blob(&stranger_jwt).await;
    assert_eq!(
        (st, v["error"].as_str()),
        (StatusCode::BAD_REQUEST, Some("ProfileNotFound"))
    );

    // The viewer leaves: no longer in the audience.
    h.state
        .store
        .remove_community_member("club", &viewer)
        .await
        .unwrap();
    let (st, _) = profile(&viewer_jwt).await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
}

/// The community's named labeler, writing into a writer's space: its
/// `!takedown` hides the post from everyone, its other labels show on
/// the post's view.
#[tokio::test]
async fn the_communitys_labeler_labels_and_takes_down_posts() {
    let h = harness(false).await;
    h.state
        .settings
        .set("umbrae.app", json!(true), "test")
        .await
        .unwrap();
    let (_, metadata) = h
        .call("GET", "/umbrae/client-metadata.json", None, None)
        .await;
    let (_, jwks) = h.call("GET", "/umbrae/jwks.json", None, None).await;
    let client_id = crate::spaces::app::client_id(&h.state);
    h.state.oauth_clients.seed(&client_id, metadata.clone());
    h.state
        .oauth_clients
        .seed(metadata["jwks_uri"].as_str().unwrap(), jwks);
    let app = crate::spaces::app::service_ref(&h.state);
    let (labeler, labeler_jwt) = account(&h, "lablabeler").await;
    let mut community = club("club", "open", true, &app);
    community.labeler = Some(labeler.clone());
    let skey = community.skey.clone();
    h.state.store.put_community(&community).await.unwrap();
    let (a, a_jwt) = account(&h, "labwriter").await;
    let (r, r_jwt) = account(&h, "labreader").await;
    for (did, role) in [(&a, "writer"), (&r, "reader")] {
        h.state
            .store
            .put_community_member("club", did, role, false)
            .await
            .unwrap();
    }
    let (st, v) = h
        .post(
            "com.atproto.space.createSpace",
            Some(&a_jwt),
            json!({"spaceType": "tools.umbrae.space", "skey": skey, "policy": {
                "$type": "com.atproto.managedspace.policy", "managingApp": app, "publishPolicy": true}}),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{v}");
    let space = v["space"].as_str().unwrap().to_owned();
    let create = |jwt: &str, repo: &str, collection: &str, record: Value| {
        let body =
            json!({"space": space, "repo": repo, "collection": collection, "record": record});
        let (h, jwt) = (&h, jwt.to_owned());
        async move {
            let (st, v) = h
                .post("com.atproto.space.createRecord", Some(&jwt), body)
                .await;
            assert_eq!(st, StatusCode::OK, "{v}");
            v["uri"].as_str().unwrap().to_owned()
        }
    };
    let post = |text: &str| json!({"$type": "tools.umbrae.post", "text": text, "createdAt": "2026-12-02T00:00:00.000Z"});
    let kept = create(&a_jwt, &a, "tools.umbrae.post", post("kept")).await;
    let gone = create(&a_jwt, &a, "tools.umbrae.post", post("gone")).await;
    let label = |uri: &str, val: &str| {
        json!({"$type": "com.atproto.label.record", "uri": uri, "val": val,
               "cts": "2026-12-02T00:05:00.000Z"})
    };
    create(
        &labeler_jwt,
        &labeler,
        "com.atproto.label.record",
        label(&kept, "spoiler"),
    )
    .await;
    create(
        &labeler_jwt,
        &labeler,
        "com.atproto.label.record",
        label(&gone, "!takedown"),
    )
    .await;
    let (st, v, _) = app_call(
        &h,
        "tools.umbrae.community.registerSpace",
        &a_jwt,
        "",
        Some(json!({"key": "club"})),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{v}");

    let (st, v, _) = app_call(
        &h,
        "tools.umbrae.community.getTimeline",
        &r_jwt,
        "?key=club",
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{v}");
    let items = v["items"].as_array().unwrap();
    assert_eq!(items.len(), 1, "taken down: {v}");
    let p = &items[0]["post"];
    assert_eq!(p["record"]["uri"], json!(kept));
    assert_eq!(p["labels"][0]["val"], "spoiler", "{v}");
    assert_eq!(p["labels"][0]["src"], json!(labeler));
    // The author doesn't see it either.
    let (_, v, _) = app_call(
        &h,
        "tools.umbrae.community.getRecords",
        &a_jwt,
        &format!("?uris={}", q(&gone)),
        None,
    )
    .await;
    assert_eq!(
        v["records"][0]["$type"], "tools.umbrae.private.getRecords#notFound",
        "{v}"
    );
}

/// Notifications at the community app: membership rows (a join request to
/// the moderator, an invitation and its outcome, an approval) and record
/// ones (a reply and a like to the post's author, a new post to a
/// subscriber); seenAt marks them read.
#[tokio::test]
async fn the_app_notifies_community_members() {
    let h = harness(false).await;
    h.state
        .settings
        .set("umbrae.app", json!(true), "test")
        .await
        .unwrap();
    let (_, metadata) = h
        .call("GET", "/umbrae/client-metadata.json", None, None)
        .await;
    let (_, jwks) = h.call("GET", "/umbrae/jwks.json", None, None).await;
    let client_id = crate::spaces::app::client_id(&h.state);
    h.state.oauth_clients.seed(&client_id, metadata.clone());
    h.state
        .oauth_clients
        .seed(metadata["jwks_uri"].as_str().unwrap(), jwks);
    let app = crate::spaces::app::service_ref(&h.state);
    let community = club("club", "request", true, &app);
    let skey = community.skey.clone();
    h.state.store.put_community(&community).await.unwrap();
    let (m, m_jwt) = account(&h, "notemod").await;
    let (a, a_jwt) = account(&h, "notewriter").await;
    let (i, i_jwt) = account(&h, "noteinvitee").await;
    let (q, q_jwt) = account(&h, "noterequester").await;
    h.state
        .store
        .put_community_member("club", &m, "writer", true)
        .await
        .unwrap();
    h.state
        .store
        .put_community_member("club", &a, "writer", false)
        .await
        .unwrap();
    let call = |lxm: &str, jwt: &str, query: String, body: Option<Value>| {
        let (h, lxm, jwt) = (&h, lxm.to_owned(), jwt.to_owned());
        async move {
            let (st, v, _) = app_call(h, &lxm, &jwt, &query, body).await;
            assert_eq!(st, StatusCode::OK, "{lxm}: {v}");
            v
        }
    };
    let notes = |jwt: &str| {
        let call = &call;
        let jwt = jwt.to_owned();
        async move {
            call(
                "tools.umbrae.notification.listNotifications",
                &jwt,
                String::new(),
                None,
            )
            .await
        }
    };
    let reasons = |v: &Value| -> Vec<String> {
        v["notifications"]
            .as_array()
            .unwrap()
            .iter()
            .map(|n| n["reason"].as_str().unwrap().to_owned())
            .collect()
    };

    // Membership rows.
    call(
        "tools.umbrae.community.join",
        &q_jwt,
        String::new(),
        Some(json!({"key": "club"})),
    )
    .await;
    let v = notes(&m_jwt).await;
    assert_eq!(reasons(&v), ["join-request"], "{v}");
    assert_eq!(v["notifications"][0]["author"]["did"], json!(q));
    call(
        "tools.umbrae.community.invite",
        &m_jwt,
        String::new(),
        Some(json!({"key": "club", "did": i, "nameInviter": true})),
    )
    .await;
    let v = notes(&i_jwt).await;
    assert_eq!(reasons(&v), ["invite"], "{v}");
    assert_eq!(v["notifications"][0]["author"]["did"], json!(m));
    assert!(
        v["notifications"][0].get("inviteState").is_none(),
        "pending: {v}"
    );
    call(
        "tools.umbrae.community.join",
        &i_jwt,
        String::new(),
        Some(json!({"key": "club"})),
    )
    .await;
    let v = notes(&i_jwt).await;
    assert_eq!(v["notifications"][0]["inviteState"], "joined", "{v}");
    call(
        "tools.umbrae.community.decide",
        &m_jwt,
        String::new(),
        Some(json!({"key": "club", "did": q, "accept": true})),
    )
    .await;
    let v = notes(&q_jwt).await;
    assert_eq!(reasons(&v), ["join-approved"], "{v}");
    let v = notes(&m_jwt).await;
    assert!(reasons(&v).is_empty(), "the request was answered: {v}");

    // Record notifications.
    let mut spaces = Vec::new();
    for (did, jwt) in [(&a, &a_jwt), (&m, &m_jwt)] {
        let (st, v) = h
            .post(
                "com.atproto.space.createSpace",
                Some(jwt),
                json!({"spaceType": "tools.umbrae.space", "skey": skey, "policy": {
                    "$type": "com.atproto.managedspace.policy", "managingApp": app, "publishPolicy": true}}),
            )
            .await;
        assert_eq!(st, StatusCode::OK, "{v}");
        spaces.push((
            did.clone(),
            jwt.clone(),
            v["space"].as_str().unwrap().to_owned(),
        ));
    }
    let write = |i: usize, collection: &str, record: Value| {
        let (did, jwt, space) = spaces[i].clone();
        let body = json!({"space": space, "repo": did, "collection": collection, "record": record});
        let h = &h;
        async move {
            let (st, v) = h
                .post("com.atproto.space.createRecord", Some(&jwt), body)
                .await;
            assert_eq!(st, StatusCode::OK, "{v}");
            json!({"uri": v["uri"], "cid": v["cid"]})
        }
    };
    let sync_all = || {
        let (h, spaces) = (&h, spaces.clone());
        async move {
            for (_, jwt, space) in spaces {
                let _ = app_call(
                    h,
                    "tools.umbrae.community.registerSpace",
                    &jwt,
                    "",
                    Some(json!({"key": "club"})),
                )
                .await;
                let space = locus_umbrae::umbrae_core::SpaceRef::parse(&space).unwrap();
                crate::spaces::appsync::sync(&h.state, &space, false)
                    .await
                    .unwrap();
            }
        }
    };
    let post = write(0, "tools.umbrae.post",
        json!({"$type": "tools.umbrae.post", "text": "hi", "createdAt": "2026-12-02T00:00:00.000Z"})).await;
    write(
        1,
        "tools.umbrae.post",
        json!({"$type": "tools.umbrae.post", "text": "hello",
        "createdAt": "2026-12-02T00:01:00.000Z", "reply": {"root": post, "parent": post}}),
    )
    .await;
    write(1, "tools.umbrae.like",
        json!({"$type": "tools.umbrae.like", "subject": post, "createdAt": "2026-12-02T00:02:00.000Z"})).await;
    sync_all().await;
    let v = notes(&a_jwt).await;
    let mut got = reasons(&v);
    got.sort();
    assert_eq!(got, ["like", "reply"], "{v}");
    assert_eq!(v["notifications"][0]["reasonSubject"], post["uri"]);
    assert_eq!(v["notifications"][0]["isRead"], false);
    let v = call(
        "tools.umbrae.notification.getUnreadCount",
        &a_jwt,
        String::new(),
        None,
    )
    .await;
    assert_eq!(v["count"], 2, "{v}");
    call(
        "tools.umbrae.notification.updateSeen",
        &a_jwt,
        String::new(),
        Some(json!({"seenAt": "2099-01-01T00:00:00.000Z"})),
    )
    .await;
    let v = call(
        "tools.umbrae.notification.getUnreadCount",
        &a_jwt,
        String::new(),
        None,
    )
    .await;
    assert_eq!(v["count"], 0, "{v}");

    // A community post quoting the writer's public post notifies them.
    let (st, public_post) = h
        .post(
            "com.atproto.repo.createRecord",
            Some(&a_jwt),
            json!({"repo": a, "collection": "app.bsky.feed.post",
                   "record": {"$type": "app.bsky.feed.post", "text": "out loud", "createdAt": "2026-12-02T00:03:00.000Z"}}),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{public_post}");
    write(1, "tools.umbrae.post", json!({"$type": "tools.umbrae.post", "text": "look",
        "createdAt": "2026-12-02T00:04:00.000Z",
        "embed": {"$type": "app.bsky.embed.record", "record": {"uri": public_post["uri"], "cid": public_post["cid"]}}})).await;
    sync_all().await;
    let v = notes(&a_jwt).await;
    let quote = v["notifications"]
        .as_array()
        .unwrap()
        .iter()
        .find(|n| n["reason"] == "quote")
        .unwrap_or_else(|| panic!("no quote notification: {v}"))
        .clone();
    assert_eq!(quote["reasonSubject"], public_post["uri"]);

    // A subscriber to new posts hears of one written after it subscribed.
    let v = call(
        "tools.umbrae.notification.putPreferences",
        &m_jwt,
        String::new(),
        Some(json!({"newPosts": "all"})),
    )
    .await;
    assert!(v["callAgainBy"].is_string());
    write(0, "tools.umbrae.post",
        json!({"$type": "tools.umbrae.post", "text": "news", "createdAt": "2099-01-01T00:00:00.000Z"})).await;
    sync_all().await;
    let v = notes(&m_jwt).await;
    assert!(reasons(&v).contains(&"subscribed-post".to_owned()), "{v}");
}

/// An AppView that answers getRelationships with no follows or blocks.
async fn quiet_appview() -> String {
    let app = Router::new().route(
        "/xrpc/app.bsky.graph.getRelationships",
        axum::routing::get(
            |axum::extract::RawQuery(q): axum::extract::RawQuery| async move {
                let others: Vec<String> =
                    url::form_urlencoded::parse(q.unwrap_or_default().as_bytes())
                        .filter(|(k, _)| k == "others")
                        .map(|(_, v)| v.into_owned())
                        .collect();
                let rels: Vec<Value> = others
                    .iter()
                    .map(|d| json!({"$type": "app.bsky.graph.defs#relationship", "did": d}))
                    .collect();
                axum::Json(json!({ "relationships": rels }))
            },
        ),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{addr}")
}

/// A private account at the app: it registers its private space; a
/// follower requests, the owner approves in the space, the follower is
/// allowed and following; an unfollow stands, and the owner is told which
/// approvals to delete.
#[tokio::test]
async fn the_app_keeps_a_private_accounts_followers() {
    let h = harness(false).await;
    for (k, v) in [
        ("umbrae.app", json!(true)),
        ("appview.url", json!(quiet_appview().await)),
        ("appview.did", json!("did:web:appview.test")),
    ] {
        h.state.settings.set(k, v, "test").await.unwrap();
    }
    let (_, metadata) = h
        .call("GET", "/umbrae/client-metadata.json", None, None)
        .await;
    let (_, jwks) = h.call("GET", "/umbrae/jwks.json", None, None).await;
    let client_id = crate::spaces::app::client_id(&h.state);
    h.state.oauth_clients.seed(&client_id, metadata.clone());
    h.state
        .oauth_clients
        .seed(metadata["jwks_uri"].as_str().unwrap(), jwks);
    let app = crate::spaces::app::service_ref(&h.state);
    let (o, o_jwt) = account(&h, "privowner").await;
    let (f, f_jwt) = account(&h, "privfollower").await;
    let (_, x_jwt) = account(&h, "privstranger").await;

    let (st, v) = h
        .post(
            "com.atproto.space.createSpace",
            Some(&o_jwt),
            json!({"spaceType": "tools.umbrae.private", "skey": "self", "policy": {
                "$type": "com.atproto.managedspace.policy", "managingApp": app, "publishPolicy": true}}),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{v}");
    let space = v["space"].as_str().unwrap().to_owned();
    let put = |collection: &str, rkey: &str, record: Value| {
        let body = json!({"space": space, "repo": o, "collection": collection, "rkey": rkey,
                          "record": record, "validate": false});
        let (h, jwt) = (&h, o_jwt.clone());
        async move {
            let (st, v) = h
                .post("com.atproto.space.createRecord", Some(&jwt), body)
                .await;
            assert_eq!(st, StatusCode::OK, "{v}");
        }
    };
    put(
        "tools.umbrae.private.rules",
        "self",
        json!({"$type": "tools.umbrae.private.rules", "approvalsInSpace": true,
               "allow": [{"$type": "tools.umbrae.private.rules#approvedFollowers"}],
               "createdAt": "2026-12-03T00:00:00.000Z"}),
    )
    .await;
    let call = |lxm: &str, jwt: &str, query: String, body: Option<Value>| {
        let (h, lxm, jwt) = (&h, format!("tools.umbrae.private.{lxm}"), jwt.to_owned());
        async move {
            let (st, v, _) = app_call(h, &lxm, &jwt, &query, body).await;
            (st, v)
        }
    };
    let access = |jwt: &str| {
        let (call, q) = (&call, format!("?actor={o}"));
        let jwt = jwt.to_owned();
        async move {
            let (st, v) = call("getAccess", &jwt, q, None).await;
            assert_eq!(st, StatusCode::OK, "{v}");
            v
        }
    };
    let (st, v) = call("register", &o_jwt, String::new(), Some(json!({}))).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert_eq!(access(&o_jwt).await["state"], "owner");
    assert_eq!(
        access(&f_jwt).await,
        json!({"state": "none", "following": false})
    );

    let (st, v) = call(
        "requestFollow",
        &f_jwt,
        String::new(),
        Some(json!({"actor": o})),
    )
    .await;
    assert_eq!(
        (st, v),
        (
            StatusCode::OK,
            json!({"state": "requested", "following": false})
        )
    );
    assert_eq!(access(&f_jwt).await["state"], "requested");
    let (_, v) = call("listRequests", &o_jwt, String::new(), None).await;
    assert_eq!(v["requests"][0]["did"], json!(f), "{v}");
    let (_, v, _) = app_call(
        &h,
        "tools.umbrae.notification.listNotifications",
        &o_jwt,
        "",
        None,
    )
    .await;
    assert_eq!(v["notifications"][0]["reason"], "follow-request", "{v}");
    assert_eq!(v["notifications"][0]["author"]["did"], json!(f));
    let (st, _) = call("listRequests", &x_jwt, String::new(), None).await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "only the owner lists");

    // The owner approves in the space; the app syncs it.
    put(
        "tools.umbrae.private.approval",
        "3mbaaaaaaaaa2",
        json!({"$type": "tools.umbrae.private.approval", "subject": f, "createdAt": "2026-12-03T00:01:00.000Z"}),
    )
    .await;
    let space_ref = locus_umbrae::umbrae_core::SpaceRef::parse(&space).unwrap();
    crate::spaces::appsync::sync(&h.state, &space_ref, false)
        .await
        .unwrap();
    assert_eq!(
        access(&f_jwt).await,
        json!({"state": "allowed", "following": true})
    );
    assert_eq!(access(&x_jwt).await["state"], "none");
    let (_, v) = call("listRequests", &o_jwt, String::new(), None).await;
    assert_eq!(v["requests"], json!([]), "the approval answered it: {v}");
    let (_, v) = call(
        "getAdmitting",
        &f_jwt,
        format!("?actors={o}&actors={o}"),
        None,
    )
    .await;
    assert_eq!(v["admitting"], json!([o]));
    let (_, v) = call("getAdmitting", &x_jwt, format!("?actors={o}"), None).await;
    assert_eq!(v["admitting"], json!([]));

    // The owner posts; the approved follower replies in the owner's space.
    put(
        "app.bsky.feed.post",
        "3mbaaaaaaap22",
        json!({"$type": "app.bsky.feed.post", "text": "inside", "createdAt": "2026-12-03T00:02:00.000Z"}),
    )
    .await;
    let post = format!("{space}/{o}/app.bsky.feed.post/3mbaaaaaaap22");
    let alias = format!("at://{o}/app.bsky.feed.post/3mbaaaaaaap22");
    crate::spaces::appsync::sync(&h.state, &space_ref, false)
        .await
        .unwrap();
    let (_, v) = h
        .call(
            "GET",
            &format!("/xrpc/com.atproto.space.getRecord?space={}&repo={o}&collection=app.bsky.feed.post&rkey=3mbaaaaaaap22", q(&space)),
            Some(&o_jwt),
            None,
        )
        .await;
    let strong = json!({"uri": post, "cid": v["cid"]});
    let (st, v) = h
        .post(
            "com.atproto.space.createRecord",
            Some(&f_jwt),
            json!({"space": space, "repo": f, "collection": "app.bsky.feed.post", "validate": false,
                   "record": {"$type": "app.bsky.feed.post", "text": "hi", "createdAt": "2026-12-03T00:03:00.000Z",
                              "reply": {"root": strong, "parent": strong}}}),
        )
        .await;
    assert_eq!(
        st,
        StatusCode::OK,
        "the follower passes the rules, so may write: {v}"
    );
    let reply = v["uri"].as_str().unwrap().to_owned();
    crate::spaces::appsync::sync(&h.state, &space_ref, false)
        .await
        .unwrap();
    let (st, v) = h
        .post(
            "com.atproto.space.createRecord",
            Some(&x_jwt),
            json!({"space": space, "repo": "x", "collection": "app.bsky.feed.post", "validate": false,
                   "record": {"$type": "app.bsky.feed.post", "text": "no", "createdAt": "2026-12-03T00:03:00.000Z"}}),
        )
        .await;
    assert_ne!(st, StatusCode::OK, "{v}");

    let (_, v) = call(
        "getRecords",
        &f_jwt,
        format!("?uris={}&uris={}", q(&alias), q(&post)),
        None,
    )
    .await;
    assert_eq!(
        v["records"][0]["$type"], "tools.umbrae.private.getRecords#record",
        "{v}"
    );
    assert_eq!(v["records"][0]["value"]["text"], "inside");
    assert_eq!(v["records"][1]["uri"], json!(post), "either form: {v}");
    let (_, v) = call("getRecords", &x_jwt, format!("?uris={}", q(&alias)), None).await;
    assert_eq!(
        v["records"][0]["$type"], "tools.umbrae.private.getRecords#notFound",
        "{v}"
    );
    let (_, v) = call(
        "listRecords",
        &f_jwt,
        format!("?actor={o}&collection=app.bsky.feed.post"),
        None,
    )
    .await;
    assert_eq!(v["records"].as_array().unwrap().len(), 1, "{v}");
    let (_, v) = call(
        "listRecords",
        &x_jwt,
        format!("?actor={o}&collection=app.bsky.feed.post"),
        None,
    )
    .await;
    assert_eq!(v["records"], json!([]), "{v}");
    let (_, v) = call(
        "listInteractions",
        &f_jwt,
        format!("?subject={}", q(&alias)),
        None,
    )
    .await;
    assert_eq!(v["records"][0]["uri"], json!(reply), "{v}");
    let (st, v) = call(
        "listInteractions",
        &x_jwt,
        format!("?subject={}", q(&alias)),
        None,
    )
    .await;
    assert_eq!(
        (st, v["error"].as_str()),
        (StatusCode::BAD_REQUEST, Some("RecordNotFound"))
    );
    let (st, v) = call("getPostThread", &f_jwt, format!("?uri={}", q(&post)), None).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert_eq!(v["thread"]["post"]["record"]["uri"], json!(post));
    assert_eq!(
        v["thread"]["replies"][0]["post"]["record"]["uri"],
        json!(reply),
        "{v}"
    );

    // The follower's timeline has the owner's post; a stranger's doesn't.
    let (st, v) = call("getTimeline", &f_jwt, String::new(), None).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    let got: Vec<&Value> = v["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| &i["record"]["uri"])
        .collect();
    assert!(got.contains(&&json!(post)), "{v}");
    let (_, v) = call("getTimeline", &x_jwt, String::new(), None).await;
    assert_eq!(v["items"], json!([]), "{v}");

    // The owner hears of the reply; the follower of its approval.
    let notes = |jwt: &str| {
        let (h, jwt) = (&h, jwt.to_owned());
        async move {
            let (st, v, _) = app_call(
                h,
                "tools.umbrae.notification.listNotifications",
                &jwt,
                "",
                None,
            )
            .await;
            assert_eq!(st, StatusCode::OK, "{v}");
            v["notifications"]
                .as_array()
                .unwrap()
                .iter()
                .map(|n| n["reason"].as_str().unwrap().to_owned())
                .collect::<Vec<_>>()
        }
    };
    assert_eq!(notes(&o_jwt).await, ["reply"]);
    assert_eq!(notes(&f_jwt).await, ["follow-approved"]);
    assert!(notes(&x_jwt).await.is_empty());

    // A hidden profile for the private audience: the approved follower
    // sees it, the stranger doesn't.
    let (st, v) = h
        .post(
            "com.atproto.space.createSpace",
            Some(&o_jwt),
            json!({"spaceType": "tools.umbrae.space", "skey": "profile", "policy": {
                "$type": "com.atproto.memberspace.policy", "publishPolicy": true, "publishMembers": true}}),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{v}");
    let profile_space = v["space"].as_str().unwrap().to_owned();
    let (st, v) = h
        .post(
            "com.atproto.space.createRecord",
            Some(&o_jwt),
            json!({"space": profile_space, "repo": o, "collection": "tools.umbrae.profile", "rkey": "self",
                   "record": {"$type": "tools.umbrae.profile", "displayName": "Private me",
                              "createdAt": "2026-12-03T00:00:00.000Z",
                              "audiences": [{"$type": "tools.umbrae.profile#privateAudience"}]}}),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{v}");
    let (_, v) = h
        .call(
            "GET",
            &format!(
                "/xrpc/com.atproto.space.getDelegationToken?space={}",
                q(&profile_space)
            ),
            Some(&o_jwt),
            None,
        )
        .await;
    let token = v["token"].as_str().unwrap().to_owned();
    let (st, v, _) = app_call(
        &h,
        "tools.umbrae.space.putDelegations",
        &o_jwt,
        "",
        Some(json!({"delegations": [{"space": profile_space, "token": token}]})),
    )
    .await;
    assert_eq!(
        (st, &v["results"][0]["status"]),
        (StatusCode::OK, &json!("ok")),
        "{v}"
    );
    let (st, v, _) = app_call(
        &h,
        "tools.umbrae.actor.getProfile",
        &f_jwt,
        &format!("?actor={o}"),
        None,
    )
    .await;
    assert_eq!(
        (st, &v["profile"]["displayName"]),
        (StatusCode::OK, &json!("Private me")),
        "{v}"
    );
    let (st, v, _) = app_call(
        &h,
        "tools.umbrae.actor.getProfile",
        &x_jwt,
        &format!("?actor={o}"),
        None,
    )
    .await;
    assert_eq!(
        (st, v["error"].as_str()),
        (StatusCode::BAD_REQUEST, Some("ProfileNotFound"))
    );

    // Unfollowing: the approval no longer counts, and the owner is told
    // which key to delete.
    let (st, v) = call("unfollow", &f_jwt, String::new(), Some(json!({"actor": o}))).await;
    assert_eq!(
        (st, v),
        (StatusCode::OK, json!({"state": "none", "following": false}))
    );
    let (_, v) = call("listRequests", &o_jwt, String::new(), None).await;
    assert_eq!(
        v["departures"],
        json!([{"did": f, "approvals": ["3mbaaaaaaaaa2"]}]),
        "{v}"
    );
    // Asking again doesn't bring the old approval back.
    call(
        "requestFollow",
        &f_jwt,
        String::new(),
        Some(json!({"actor": o})),
    )
    .await;
    assert_eq!(access(&f_jwt).await["state"], "requested");

    // Unregistered: the account isn't served here.
    call("unregister", &o_jwt, String::new(), Some(json!({}))).await;
    let (st, v) = call("getAccess", &f_jwt, format!("?actor={o}"), None).await;
    assert_eq!(
        (st, v["error"].as_str()),
        (StatusCode::BAD_REQUEST, Some("AccountNotFound"))
    );
}

/// tools.umbrae.private.move: an account's posts and likes go into its
/// private space at the same keys and leave the public repo, then come
/// back; with no private space, nothing moves.
#[tokio::test]
async fn an_account_moves_its_records_private_and_back() {
    let h = harness(false).await;
    let (did, jwt) = account(&h, "mover").await;
    let mv = |direction: &str| {
        let (h, jwt) = (&h, jwt.clone());
        let body = json!({ "direction": direction });
        async move { h.post("tools.umbrae.private.move", Some(&jwt), body).await }
    };
    let (st, v) = mv("private").await;
    assert_eq!(
        (st, v["error"].as_str()),
        (StatusCode::BAD_REQUEST, Some("SpaceNotFound"))
    );

    let mut posts = Vec::new();
    for (text, rkey) in [("one", "3mbaaaaaaa3a2"), ("two", "3mbaaaaaaa4a2")] {
        let (st, v) = h
            .post(
                "com.atproto.repo.createRecord",
                Some(&jwt),
                json!({"repo": did, "collection": "app.bsky.feed.post", "rkey": rkey,
                       "record": {"$type": "app.bsky.feed.post", "text": text, "createdAt": "2026-12-03T00:00:00.000Z"}}),
            )
            .await;
        assert_eq!(st, StatusCode::OK, "{v}");
        posts.push(v);
    }
    let (st, v) = h
        .post(
            "com.atproto.repo.createRecord",
            Some(&jwt),
            json!({"repo": did, "collection": "app.bsky.feed.like",
                   "record": {"$type": "app.bsky.feed.like", "subject": {"uri": posts[0]["uri"], "cid": posts[0]["cid"]},
                              "createdAt": "2026-12-03T00:00:00.000Z"}}),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{v}");
    let (st, v) = h
        .post(
            "com.atproto.space.createSpace",
            Some(&jwt),
            json!({"spaceType": "tools.umbrae.private", "skey": "self", "policy": {
                "$type": "com.atproto.managedspace.policy", "managingApp": "did:web:app.example#umbrae_app",
                "publishPolicy": true}}),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{v}");
    let space = v["space"].as_str().unwrap().to_owned();
    let public = |collection: &str| {
        let (h, q) = (
            &h,
            format!("/xrpc/com.atproto.repo.listRecords?repo={did}&collection={collection}"),
        );
        async move {
            let (_, v) = h.call("GET", &q, None, None).await;
            v["records"].as_array().unwrap().len()
        }
    };
    let private = |collection: &str| {
        let (h, jwt) = (&h, jwt.clone());
        let q = format!(
            "/xrpc/com.atproto.space.listRecords?space={}&repo={did}&collection={collection}",
            q(&space)
        );
        async move {
            let (_, v) = h.call("GET", &q, Some(&jwt), None).await;
            v["records"].as_array().map_or(0, Vec::len)
        }
    };

    let (st, v) = mv("private").await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert_eq!(
        (v["moved"].as_i64(), v["done"].as_bool()),
        (Some(3), Some(true)),
        "{v}"
    );
    assert_eq!(
        (
            public("app.bsky.feed.post").await,
            public("app.bsky.feed.like").await
        ),
        (0, 0)
    );
    assert_eq!(
        (
            private("app.bsky.feed.post").await,
            private("app.bsky.feed.like").await
        ),
        (2, 1)
    );
    let (_, v) = mv("private").await;
    assert_eq!(
        (v["moved"].as_i64(), v["done"].as_bool()),
        (Some(0), Some(true)),
        "idempotent: {v}"
    );

    let (st, v) = mv("public").await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert_eq!(
        (v["moved"].as_i64(), v["done"].as_bool()),
        (Some(3), Some(true)),
        "{v}"
    );
    assert_eq!(
        (
            public("app.bsky.feed.post").await,
            public("app.bsky.feed.like").await
        ),
        (2, 1)
    );
    assert_eq!(private("app.bsky.feed.post").await, 0);
    let (_, v) = h
        .call(
            "GET",
            &format!("/xrpc/com.atproto.repo.getRecord?repo={did}&collection=app.bsky.feed.post&rkey=3mbaaaaaaa3a2"),
            None,
            None,
        )
        .await;
    assert_eq!(v["value"]["text"], "one", "same key, same record: {v}");
}

/// The operator's community endpoints: an admin creates a community,
/// names a moderator, lists them; a moderator-role operator can't.
#[tokio::test]
async fn an_admin_creates_communities_and_names_moderators() {
    let h = harness(false).await;
    let admin = format!("Bearer {}", h.operator("ad", "admin").await);
    let moderator = format!("Bearer {}", h.operator("mo", "moderator").await);
    let (m, _) = account(&h, "commmod").await;
    let put = "/xrpc/app.nearhorizon.locus.admin.putCommunity";
    let (st, v) = h
        .admin_call(
            "POST",
            put,
            &admin,
            Some(json!({"key": "art", "name": "Art", "joinMode": "request", "listed": true})),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert_eq!(
        (v["created"].as_bool(), &v["community"]["joinMode"]),
        (Some(true), &json!("request"))
    );
    let (st, _) = h
        .admin_call(
            "POST",
            put,
            &moderator,
            Some(json!({"key": "art2", "name": "No"})),
        )
        .await;
    assert_eq!(st, StatusCode::FORBIDDEN);
    let (st, v) = h
        .admin_call(
            "POST",
            put,
            &admin,
            Some(json!({"key": "Not Valid", "name": "x"})),
        )
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "{v}");
    let (st, v) = h
        .admin_call(
            "POST",
            "/xrpc/app.nearhorizon.locus.admin.setCommunityMember",
            &admin,
            Some(json!({"key": "art", "did": m, "role": "writer", "moderator": true})),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{v}");
    let (_, v) = h
        .admin_call(
            "GET",
            "/xrpc/app.nearhorizon.locus.admin.listCommunities",
            &admin,
            None,
        )
        .await;
    assert_eq!(v["communities"][0]["key"], "art", "{v}");
    assert_eq!(v["communities"][0]["moderators"], json!([m]));
    assert_eq!(
        h.state.store.community_member("art", &m).await.unwrap(),
        Some(("writer".into(), true))
    );
}
