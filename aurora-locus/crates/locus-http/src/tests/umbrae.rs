//! Umbrae: Umbrae's methods are answered here, never forwarded.
//! They carry Umbrae records, members and credentials, so none may leave
//! the box through the pipethrough.

use super::*;

#[tokio::test]
async fn umbrae_methods_are_answered_here_and_never_forwarded() {
    let h = harness(false).await;
    let acct = h
        .create_account("umbrae.pds.example.com", "umbrae@example.com", "pw")
        .await;
    let access = acct["accessJwt"].as_str().unwrap().to_owned();
    let (url, script, seen) = scripted_appview().await;
    for (k, v) in [
        ("appview.url", url.as_str()),
        ("appview.did", "did:web:appview.test"),
    ] {
        h.state.settings.set(k, json!(v), "test").await.unwrap();
    }
    // The AppView would answer them: a leak would show as a 200.
    for m in [
        "com.atproto.space.getRecord",
        "com.atproto.space.createRecord",
        "com.atproto.memberspace.putMembers",
        "com.atproto.managedspace.checkAccess",
    ] {
        set_script(&script, m, 200, json!({"leaked": true}));
    }
    let proxy = [("atproto-proxy", "did:web:appview.test#bsky_appview")];
    for (method, path, headers) in [
        // No header: the default service would be the AppView.
        ("GET", "/xrpc/com.atproto.space.getRecord?space=x", &[][..]),
        ("POST", "/xrpc/com.atproto.space.createRecord", &[][..]),
        // The header names it outright.
        (
            "GET",
            "/xrpc/com.atproto.space.getRecord?space=x",
            &proxy[..],
        ),
        (
            "POST",
            "/xrpc/com.atproto.memberspace.putMembers",
            &proxy[..],
        ),
        (
            "POST",
            "/xrpc/com.atproto.managedspace.checkAccess",
            &proxy[..],
        ),
        // Case doesn't get around it.
        ("GET", "/xrpc/COM.ATPROTO.Space.getRecord", &proxy[..]),
    ] {
        let mut hs: Vec<(&str, &str)> = headers.to_vec();
        if method == "POST" {
            hs.push(("content-type", "application/json"));
        }
        let (st, _, body) = h
            .raw(method, path, Some(&access), b"{}".to_vec(), &hs)
            .await;
        let text = String::from_utf8_lossy(&body);
        // Answered here: served (a refusal of this empty input), or
        // MethodNotImplemented without a handler; never the AppView's answer.
        assert!(!text.contains("leaked"), "{method} {path}: {text}");
        assert_ne!(st, StatusCode::OK, "{method} {path}: {text}");
    }
    assert!(
        seen.lock().unwrap().is_empty(),
        "no Umbrae request reached the AppView"
    );
    // The namespaces are exact: a look-alike is still proxied.
    assert!(!crate::pipethrough::is_umbrae_method(
        "com.atproto.spaces.x"
    ));
    assert!(!crate::pipethrough::is_umbrae_method("app.bsky.space.x"));
}

/// `identity publish-kem-keys`: accounts from before KEM keys get one and
/// have it put in their documents; a second run finds nothing to do.
#[tokio::test]
async fn an_operator_publishes_kem_keys_for_older_accounts() {
    let h = harness(false).await;
    let ns = |m: &str| format!("/xrpc/{}.{m}", locus_core::LOCUS_NS);
    let owner = h.owner_with_password("kemop", "kemop-password-123").await;
    let plc_did = h
        .create_account("oldplc.pds.example.com", "oldplc@example.com", "pw")
        .await["did"]
        .as_str()
        .unwrap()
        .to_owned();
    let (st, web) = h
        .call(
            "POST",
            "/xrpc/com.atproto.server.createAccount",
            None,
            Some(
                json!({"handle": "oldweb.pds.example.com", "email": "oldweb@example.com",
                "password": "pw", "locusDidMethod": "web"}),
            ),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{web}");
    let web_did = web["did"].as_str().unwrap().to_owned();
    // Make them older accounts: no key held, and a did:web document
    // without one.
    let signing = h.state.signing_key(&web_did).await.unwrap();
    let mut tx = h.state.store.begin().await.unwrap();
    tx.delete_kem_key(&plc_did).await.unwrap();
    tx.delete_kem_key(&web_did).await.unwrap();
    let bare = locus_identity::did_doc::DidDocument::account(
        &web_did,
        "oldweb.pds.example.com",
        &signing.did(),
        "https://pds.example.com",
    )
    .to_json();
    tx.set_hosted_did_web_doc(&web_did, Some(&bare.to_string()))
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let plc_ops = h.plc.lock().unwrap().log[&plc_did].len();

    let (st, v) = h
        .admin_call(
            "POST",
            &ns("admin.identity.publishKemKeys"),
            &owner,
            Some(json!({})),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{v}");
    let outcome = |did: &str| {
        v["results"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["did"] == json!(did))
            .map(|r| r["outcome"].clone())
    };
    assert_eq!(outcome(&plc_did), Some(json!("published")), "{v}");
    assert_eq!(outcome(&web_did), Some(json!("published")), "{v}");

    // The PLC document names the new key (one operation), held here.
    let kem = held_kem(&h, &plc_did).await;
    assert_eq!(h.plc.lock().unwrap().log[&plc_did].len(), plc_ops + 1);
    let last = h.plc.lock().unwrap().last(&plc_did).unwrap();
    assert_eq!(last["verificationMethods"]["atproto_kem"], json!(kem));
    assert!(
        h.state
            .store
            .kem_key(&plc_did)
            .await
            .unwrap()
            .unwrap()
            .published_at
            .is_some()
    );
    // The hosted document names its key.
    let web_kem = held_kem(&h, &web_did).await;
    let (_, doc) = h
        .call_host(
            "GET",
            "/.well-known/did.json",
            None,
            None,
            "oldweb.pds.example.com",
        )
        .await;
    assert!(
        doc["verificationMethod"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["id"] == json!(format!("{web_did}#atproto_kem"))
                && m["publicKeyMultibase"] == json!(web_kem.trim_start_matches("did:key:"))),
        "{doc}"
    );
    // Each got #identity.
    for did in [&plc_did, &web_did] {
        assert_eq!(
            h.outbox_kinds(did).await.last().map(String::as_str),
            Some("identity"),
            "{did}"
        );
    }

    // Nothing left to do; no PLC operation sent.
    let (st, v) = h
        .admin_call(
            "POST",
            &ns("admin.identity.publishKemKeys"),
            &owner,
            Some(json!({})),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert_eq!(v["results"], json!([]), "{v}");
    assert_eq!(h.plc.lock().unwrap().log[&plc_did].len(), plc_ops + 1);
}

/// A PLC operation may not name another KEM key, nor drop the one the
/// document has.
#[tokio::test]
async fn plc_operations_keep_the_kem_key() {
    let h = harness(false).await;
    let acct = h
        .create_account("kemop2.pds.example.com", "kemop2@example.com", "pw")
        .await;
    let did = acct["did"].as_str().unwrap().to_owned();
    let access = acct["accessJwt"].as_str().unwrap().to_owned();
    let kem = held_kem(&h, &did).await;
    h.post(
        "com.atproto.identity.requestPlcOperationSignature",
        Some(&access),
        json!({}),
    )
    .await;
    let (_, code) = h.last_mail("kemop2@example.com");
    let (st, signed) = h
        .post(
            "com.atproto.identity.signPlcOperation",
            Some(&access),
            json!({"token": code}),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{signed}");
    let op = signed["operation"].clone();
    assert_eq!(
        op["verificationMethods"]["atproto_kem"],
        json!(kem),
        "carried over"
    );

    let submit = |op: Value| {
        let (h, access) = (&h, &access);
        async move {
            h.post(
                "com.atproto.identity.submitPlcOperation",
                Some(access),
                json!({"operation": op}),
            )
            .await
        }
    };
    let mut dropped = op.clone();
    dropped["verificationMethods"]
        .as_object_mut()
        .unwrap()
        .remove("atproto_kem");
    let (st, v) = submit(dropped).await;
    assert_eq!(
        (st, v["error"].as_str(), v["message"].as_str()),
        (
            StatusCode::BAD_REQUEST,
            Some("IncorrectKemKey"),
            Some("Operation would remove the KEM key")
        )
    );
    let mut other = op.clone();
    other["verificationMethods"]["atproto_kem"] =
        json!(locus_umbrae::kem::KemKey::generate().did_key());
    let (st, v) = submit(other).await;
    assert_eq!(
        (st, v["error"].as_str(), v["message"].as_str()),
        (
            StatusCode::BAD_REQUEST,
            Some("IncorrectKemKey"),
            Some("Incorrect KEM key")
        )
    );
    let (st, v) = submit(op).await;
    assert_eq!(st, StatusCode::OK, "{v}");
}

#[tokio::test]
async fn kem_keys_can_be_reserved() {
    let h = harness(false).await;
    let reserve = |body: Value| {
        let h = &h;
        async move {
            h.call(
                "POST",
                "/xrpc/com.atproto.server.reserveKemKey",
                None,
                Some(body),
            )
            .await
        }
    };
    let (st, a) = reserve(json!({"did": "did:plc:reserving"})).await;
    assert_eq!(st, StatusCode::OK, "{a}");
    let key = a["kemKey"].as_str().unwrap().to_owned();
    assert!(locus_umbrae::kem::is_kem_did_key(&key), "{key}");
    // The same DID gets the same key; no DID gets a fresh one.
    let (_, again) = reserve(json!({"did": "did:plc:reserving"})).await;
    assert_eq!(again["kemKey"], json!(key));
    let (_, fresh) = reserve(json!({})).await;
    assert_ne!(fresh["kemKey"], json!(key));
    // Kept apart from reserved signing keys.
    let (_, signing) = h
        .call(
            "POST",
            "/xrpc/com.atproto.server.reserveSigningKey",
            None,
            Some(json!({"did": "did:plc:reserving"})),
        )
        .await;
    assert_ne!(signing["signingKey"], json!(key));
    let (st, _) = reserve(json!({"did": "not-a-did"})).await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
}

/// The `#atproto_kem` key held for an account, opened, as a did:key.
async fn held_kem(h: &Harness, did: &str) -> String {
    let private = h
        .state
        .store
        .kem_private_key(did, &h.state.master_key)
        .await
        .unwrap()
        .expect("a KEM key is held");
    locus_umbrae::kem::KemKey::from_bytes(&private)
        .unwrap()
        .did_key()
}

#[tokio::test]
async fn new_accounts_publish_a_kem_key_of_their_own() {
    let h = harness(false).await;
    let acct = h
        .create_account("kemmy.pds.example.com", "kemmy@example.com", "pw")
        .await;
    let did = acct["did"].as_str().unwrap().to_owned();
    let access = acct["accessJwt"].as_str().unwrap().to_owned();

    // The genesis operation names it, next to (never as) the signing key.
    let genesis = h.plc.lock().unwrap().last(&did).unwrap();
    let kem = genesis["verificationMethods"]["atproto_kem"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(locus_umbrae::kem::is_kem_did_key(&kem), "P-256: {kem}");
    assert_ne!(genesis["verificationMethods"]["atproto"], json!(kem));
    assert_eq!(held_kem(&h, &did).await, kem, "the private half is held");
    let row = h.state.store.kem_key(&did).await.unwrap().unwrap();
    assert!(row.published_at.is_some() && row.unpublishable.is_none());

    // Recommended credentials and the session's didDoc carry it.
    let (st, rec) = h
        .call(
            "GET",
            "/xrpc/com.atproto.identity.getRecommendedDidCredentials",
            Some(&access),
            None,
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{rec}");
    assert_eq!(rec["verificationMethods"]["atproto_kem"], json!(kem));
    let methods = acct["didDoc"]["verificationMethod"].as_array().unwrap();
    assert!(
        methods
            .iter()
            .any(|m| m["id"] == json!(format!("{did}#atproto_kem"))
                && m["publicKeyMultibase"] == json!(kem.trim_start_matches("did:key:"))),
        "{methods:?}"
    );

    // Another account gets another key.
    let other = h
        .create_account("kemmy2.pds.example.com", "kemmy2@example.com", "pw")
        .await;
    assert_ne!(held_kem(&h, other["did"].as_str().unwrap()).await, kem);
}

#[tokio::test]
async fn a_hosted_did_web_document_names_its_kem_key() {
    let h = harness(false).await;
    let (st, acct) = h
        .call(
            "POST",
            "/xrpc/com.atproto.server.createAccount",
            None,
            Some(
                json!({"handle": "webkem.pds.example.com", "email": "webkem@example.com",
                "password": "pw", "locusDidMethod": "web"}),
            ),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{acct}");
    let did = acct["did"].as_str().unwrap().to_owned();
    let kem = held_kem(&h, &did).await;
    let doc_names_it = |doc: &Value| {
        doc["verificationMethod"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| {
                m["id"] == json!(format!("{did}#atproto_kem"))
                    && m["type"] == "Multikey"
                    && m["publicKeyMultibase"] == json!(kem.trim_start_matches("did:key:"))
            })
    };
    let (_, doc) = h
        .call_host(
            "GET",
            "/.well-known/did.json",
            None,
            None,
            "webkem.pds.example.com",
        )
        .await;
    assert!(doc_names_it(&doc), "{doc}");
    // A handle change keeps it.
    let access = acct["accessJwt"].as_str().unwrap();
    let (st, v) = h.update_handle(access, "webkem2.pds.example.com").await;
    assert_eq!(st, StatusCode::OK, "{v}");
    let (_, doc) = h
        .call_host(
            "GET",
            "/.well-known/did.json",
            None,
            None,
            "webkem.pds.example.com",
        )
        .await;
    assert!(doc_names_it(&doc), "{doc}");
}
