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
        let v: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(st, StatusCode::NOT_IMPLEMENTED, "{method} {path}: {v}");
        assert_eq!(v["error"], "MethodNotImplemented", "{path}");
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
