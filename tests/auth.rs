//! Authentication and authorization with access tokens.

mod common;

use std::path::PathBuf;

use apps_infra_mobile_build_cache_server::auth::hash_token;
use apps_infra_mobile_build_cache_server::config::{Access, Config};
use common::*;

const CI: (&str, &str) = ("ci-user", "ci-secret-token");
const DEV: (&str, &str) = ("developer", "dev-secret-token");

fn write_users(path: &PathBuf, users: &[(&str, &str, &str)]) {
    let mut text = String::from("# test users\n");
    for (name, role, token) in users {
        let hash = hash_token(token.as_bytes());
        text.push_str(&format!("{name}:{role}:{hash}\n"));
    }
    std::fs::write(path, text).unwrap();
}

async fn start(configure: impl FnOnce(&mut Config)) -> TestServer {
    let dir = temp_dir("auth");
    let users = dir.join("users.txt");
    write_users(&users, &[(CI.0, "readwrite", CI.1), (DEV.0, "read", DEV.1)]);
    let data = dir.join("data");
    std::fs::create_dir_all(&data).unwrap();
    TestServer::start_in(data, |c| {
        c.users_file = Some(users);
        c.anonymous_access = Access::None;
        configure(c);
    })
    .await
}

fn users_path(s: &TestServer) -> PathBuf {
    s.dir.parent().unwrap().join("users.txt")
}

async fn with_auth(s: &TestServer, method: &str, k: &str, user: (&str, &str), body: &[u8]) -> Resp {
    let auth = basic(user.0, user.1);
    once(
        s.cache,
        method,
        &format!("/cache/{k}"),
        &[("Authorization", &auth)],
        body,
    )
    .await
}

#[tokio::test]
async fn roles() {
    let s = start(|_| {}).await;
    let k = key(1);

    // No credentials: 401 with a challenge.
    let r = get(s.cache, &k).await;
    assert_eq!(r.status, 401);
    assert_eq!(r.header("www-authenticate"), Some("Basic realm=\"cache\""));
    assert_eq!(put(s.cache, &k, b"x").await.status, 401);

    // readwrite: everything.
    assert_eq!(with_auth(&s, "GET", &k, CI, b"").await.status, 404);
    assert_eq!(with_auth(&s, "PUT", &k, CI, b"artifact").await.status, 200);
    assert_eq!(with_auth(&s, "GET", &k, CI, b"").await.body, b"artifact");

    // read: GET and HEAD, but PUT is 403 (a client misconfiguration).
    assert_eq!(with_auth(&s, "GET", &k, DEV, b"").await.body, b"artifact");
    assert_eq!(with_auth(&s, "HEAD", &k, DEV, b"").await.status, 200);
    let r = with_auth(&s, "PUT", &k, DEV, b"poison").await;
    assert_eq!(r.status, 403);
    assert!(r.header("www-authenticate").is_none());
    assert_eq!(with_auth(&s, "GET", &k, CI, b"").await.body, b"artifact");

    // Wrong password, unknown user, malformed header: all 401.
    assert_eq!(
        with_auth(&s, "GET", &k, (CI.0, "wrong"), b"").await.status,
        401
    );
    assert_eq!(
        with_auth(&s, "GET", &k, ("nobody", CI.1), b"").await.status,
        401
    );
    assert_eq!(with_auth(&s, "GET", &k, (CI.0, ""), b"").await.status, 401);
    for header in ["Basic", "Basic !!!", "Bearer abcdef", "Basic Y2ktdXNlcg=="] {
        let r = once(
            s.cache,
            "GET",
            &format!("/cache/{k}"),
            &[("Authorization", header)],
            b"",
        )
        .await;
        assert_eq!(r.status, 401, "{header}");
    }
    // Tokens are compared exactly.
    assert_eq!(
        with_auth(&s, "GET", &k, (CI.0, "ci-secret-token "), b"")
            .await
            .status,
        401
    );
    assert_eq!(
        with_auth(&s, "GET", &k, ("CI-USER", CI.1), b"")
            .await
            .status,
        401
    );
    assert!(s.metric("auth_failures_total").await >= 9.0);
}

#[tokio::test]
async fn anonymous_levels() {
    let s = start(|c| c.anonymous_access = Access::Read).await;
    let k = key(2);
    assert_eq!(with_auth(&s, "PUT", &k, CI, b"data").await.status, 200);
    // Anonymous may read but not write.
    assert_eq!(get(s.cache, &k).await.status, 200);
    assert_eq!(put(s.cache, &k, b"x").await.status, 401);
    // Wrong credentials are rejected even though anonymous access would have
    // been enough: a misconfigured password must not go unnoticed.
    assert_eq!(
        with_auth(&s, "GET", &k, (CI.0, "wrong"), b"").await.status,
        401
    );
    assert_eq!(
        with_auth(&s, "GET", &k, ("nobody", "x"), b"").await.status,
        401
    );
}

#[tokio::test]
async fn reloading_the_users_file_takes_effect_immediately() {
    let s = start(|_| {}).await;
    let k = key(5);
    assert_eq!(with_auth(&s, "GET", &k, CI, b"").await.status, 404);
    assert_eq!(with_auth(&s, "GET", &k, DEV, b"").await.status, 404);

    // ci-user gets a new password, developer is removed, a new user appears.
    write_users(
        &users_path(&s),
        &[
            (CI.0, "readwrite", "rotated"),
            ("new-ci", "readwrite", "fresh"),
        ],
    );
    // Until the reload, nothing changes.
    assert_eq!(with_auth(&s, "GET", &k, CI, b"").await.status, 404);
    assert_eq!(s.app().auth.reload(), Ok(2));

    assert_eq!(
        with_auth(&s, "GET", &k, CI, b"").await.status,
        401,
        "old password"
    );
    assert_eq!(
        with_auth(&s, "GET", &k, DEV, b"").await.status,
        401,
        "removed user"
    );
    assert_eq!(
        with_auth(&s, "GET", &k, (CI.0, "rotated"), b"")
            .await
            .status,
        404
    );
    assert_eq!(
        with_auth(&s, "PUT", &k, ("new-ci", "fresh"), b"x")
            .await
            .status,
        200
    );

    // A broken file is refused and the current users stay in effect.
    std::fs::write(users_path(&s), "ci-user:readwrite:not-a-hash\n").unwrap();
    assert!(s.app().auth.reload().is_err());
    assert_eq!(
        with_auth(&s, "GET", &k, (CI.0, "rotated"), b"")
            .await
            .status,
        200
    );
}

#[tokio::test]
async fn auth_failure_with_expect_continue_is_answered_before_the_upload() {
    let s = start(|_| {}).await;
    let k = key(8);
    for (auth, status) in [
        (None, 401),
        (Some(basic(CI.0, "wrong")), 401),
        (Some(basic(DEV.0, DEV.1)), 403),
    ] {
        let mut headers = vec![("Expect", "100-continue")];
        if let Some(a) = &auth {
            headers.push(("Authorization", a));
        }
        let mut c = Conn::open(s.cache).await;
        c.send(&req_head(
            "PUT",
            &format!("/cache/{k}"),
            &headers,
            Some(50 * MIB),
        ))
        .await;
        let r = c.response().await;
        assert_eq!(r.status, status, "final status, never 100 Continue");
        assert!(r.closes());
    }
    assert_eq!(s.metric("bytes_received_total").await, 0.0);

    // A small rejected upload without Expect is drained and the connection lives on.
    let mut c = Conn::open(s.cache).await;
    let dev = basic(DEV.0, DEV.1);
    let r = c
        .request(
            "PUT",
            &format!("/cache/{k}"),
            &[("Authorization", &dev)],
            &[1u8; 2000],
        )
        .await;
    assert_eq!(r.status, 403);
    assert!(!r.closes());
    assert_eq!(
        c.request(
            "GET",
            &format!("/cache/{k}"),
            &[("Authorization", &dev)],
            b""
        )
        .await
        .status,
        404
    );
}

#[tokio::test]
async fn failed_attempts_never_lock_out_a_valid_token() {
    // Nothing is throttled: a flood of wrong tokens from one address costs a
    // hash each and leaves the right token working from that same address.
    let s = start(|_| {}).await;
    let k = key(9);
    assert_eq!(with_auth(&s, "PUT", &k, CI, b"data").await.status, 200);
    for i in 0..50 {
        let r = with_auth(&s, "GET", &k, (CI.0, &format!("guess-{i}")), b"").await;
        assert_eq!(r.status, 401);
    }
    assert_eq!(with_auth(&s, "GET", &k, CI, b"").await.status, 200);
    assert_eq!(with_auth(&s, "GET", &k, DEV, b"").await.status, 200);
    assert_eq!(s.metric("auth_failures_total").await, 50.0);
}
