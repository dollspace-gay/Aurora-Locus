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
