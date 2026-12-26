mod common;

use std::{
    net::SocketAddr,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use axum::{
    Router,
    body::{Body, Bytes},
    extract::Request,
    response::Response,
    routing::any,
};
use common::{Recorded, Recorder, TestProxy, spawn_mock, spawn_proxy, test_config};
use futures_util::future::join_all;
use reqwest::{Method, RequestBuilder};
use serde_json::{Value, json};

const HUB_HOST: &str = "registry-1.docker.io";
const AUTH_URL: &str = "http://auth.docker.io";
const HUB_CHALLENGE: &str =
    r#"Bearer realm="http://auth.docker.io/token",service="registry.docker.io""#;
const QUAY_CHALLENGE: &str =
    r#"Bearer realm="http://quay.io/token",service="quay.io",scope="registry:catalog:*""#;
const MANIFEST_TYPE: &str = "application/vnd.docker.distribution.manifest.v2+json";
const MANIFEST: &str =
    r#"{"schemaVersion":2,"mediaType":"application/vnd.docker.distribution.manifest.v2+json"}"#;
const DIGEST: &str = "sha256:1111111111111111111111111111111111111111111111111111111111111111";
const DENIED_BODY: &str =
    r#"{"errors":[{"code":"DENIED","message":"upstream registry not allowed"}]}"#;
const CLIENT_CREDENTIALS: [(&str, &str); 4] = [
    ("authorization", "Bearer client-token"),
    ("proxy-authorization", "Basic client-proxy-credentials"),
    ("cookie", "session=client-session"),
    ("x-amz-content-sha256", "client-sha"),
];

fn reply(status: u16, headers: &[(&str, &str)], body: impl Into<Body>) -> Response {
    let mut builder = Response::builder().status(status);
    for (name, value) in headers {
        builder = builder.header(*name, *value);
    }
    builder.body(body.into()).unwrap()
}

fn mock_router(handler: impl Fn(&Request) -> Response + Send + Sync + 'static) -> Router {
    let handler = Arc::new(handler);
    Router::new().fallback(move |req: Request| {
        let handler = handler.clone();
        async move { handler(&req) }
    })
}

fn canned(status: u16, headers: &[(&str, &str)], body: impl Into<Vec<u8>>) -> Router {
    let headers: Vec<(String, String)> = headers
        .iter()
        .map(|(name, value)| (name.to_string(), value.to_string()))
        .collect();
    let body = body.into();
    mock_router(move |_| {
        let pairs: Vec<(&str, &str)> = headers
            .iter()
            .map(|(name, value)| (name.as_str(), value.as_str()))
            .collect();
        reply(status, &pairs, body.clone())
    })
}

fn token_router(token: &str) -> Router {
    canned(
        200,
        &[("content-type", "application/json")],
        json!({ "token": token, "expires_in": 3600 }).to_string(),
    )
}

fn authorization(req: &Request) -> Option<&str> {
    req.headers()
        .get("authorization")
        .and_then(|value| value.to_str().ok())
}

fn quay_registry() -> Router {
    mock_router(|req| {
        let authorized = authorization(req) == Some("Bearer quay-token");
        match req.uri().path() {
            "/token" => reply(
                200,
                &[("content-type", "application/json")],
                r#"{"token":"quay-token","expires_in":3600}"#,
            ),
            "/v2/" if authorized => reply(200, &[], "{}"),
            "/v2/" => reply(401, &[("www-authenticate", QUAY_CHALLENGE)], ""),
            path if path.contains("/manifests/") && authorized => reply(
                200,
                &[
                    ("content-type", MANIFEST_TYPE),
                    ("docker-content-digest", DIGEST),
                ],
                MANIFEST,
            ),
            path if path.contains("/manifests/") => {
                reply(401, &[("www-authenticate", QUAY_CHALLENGE)], "")
            }
            _ => reply(404, &[], ""),
        }
    })
}

#[derive(Default)]
struct Mocks {
    hub: Router,
    auth: Router,
    quay: Router,
    cdn: Router,
}

struct World {
    proxy: TestProxy,
    hub: Recorder,
    auth: Recorder,
    quay: Recorder,
    cdn: Recorder,
}

impl World {
    async fn start(vars: &[(&str, &str)], mocks: Mocks) -> World {
        let (hub_addr, hub) = spawn_mock(mocks.hub).await;
        let (auth_addr, auth) = spawn_mock(mocks.auth).await;
        let (quay_addr, quay) = spawn_mock(mocks.quay).await;
        let (cdn_addr, cdn) = spawn_mock(mocks.cdn).await;
        let mut all_vars = vars.to_vec();
        all_vars.push(("AUTH_URL", AUTH_URL));
        let proxy = spawn_proxy(
            test_config(&all_vars),
            &[
                (HUB_HOST, hub_addr),
                ("auth.docker.io", auth_addr),
                ("quay.io", quay_addr),
                ("cdn.test", cdn_addr),
            ],
        )
        .await;
        World {
            proxy,
            hub,
            auth,
            quay,
            cdn,
        }
    }

    async fn hub_only(hub: Router) -> World {
        World::start(
            &[],
            Mocks {
                hub,
                auth: token_router("hub-token"),
                ..Mocks::default()
            },
        )
        .await
    }

    fn upstream_request_count(&self) -> usize {
        self.hub.count() + self.auth.count() + self.quay.count() + self.cdn.count()
    }
}

fn closed_addr() -> SocketAddr {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
}

#[tokio::test]
async fn bridge_result_comes_from_the_processing_stage() {
    const HOP: &str = "x-registryproxy-bridge";
    const RESULT: &str = "x-registryproxy-result";
    let world = World::start(
        &[
            ("AUTH_MODE", "basic"),
            ("AUTH_USER", "client"),
            ("AUTH_PASS", "pass"),
        ],
        Mocks {
            hub: canned(
                401,
                &[(HOP, "1"), (RESULT, "entry"), ("www-authenticate", "Basic")],
                "private",
            ),
            quay: canned(503, &[(HOP, "1"), (RESULT, "unsupported")], "busy"),
            auth: token_router("upstream"),
            ..Mocks::default()
        },
    )
    .await;
    let get = |path| {
        world
            .proxy
            .get(path)
            .header(HOP, "1")
            .header(RESULT, "entry")
    };
    let entry = get("/v2/_catalog").send().await.unwrap();
    assert_eq!(entry.status(), 401);
    assert_eq!(entry.headers()[RESULT], "entry");
    for (path, status, result) in [
        ("/v2/_catalog?ns=other.test", 403, "unsupported"),
        ("/v2/_catalog", 403, "origin"),
        ("/v2/_catalog?ns=quay.io", 503, "origin"),
        ("/v2/_catalog?unknown=1", 400, "request"),
    ] {
        let response = get(path)
            .basic_auth("client", Some("pass"))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), status);
        assert_eq!(response.headers().get_all(RESULT).iter().count(), 1);
        assert_eq!(response.headers()[RESULT], result);
        assert!(!response.headers().contains_key(HOP));
        assert!(!response.headers().contains_key("www-authenticate"));
        assert!(!response.text().await.unwrap().contains("private"));
    }
    let ordinary = world
        .proxy
        .get("/v2/_catalog?ns=quay.io")
        .basic_auth("client", Some("pass"))
        .send()
        .await
        .unwrap();
    assert!(!ordinary.headers().contains_key(RESULT));
    assert!(!ordinary.headers().contains_key(HOP));
    assert_eq!(world.upstream_request_count(), 3);
    for request in world
        .hub
        .requests()
        .into_iter()
        .chain(world.quay.requests())
    {
        for name in [RESULT, HOP, "authorization"] {
            assert!(request.header(name).is_none());
        }
    }
    let proxy = spawn_proxy(test_config(&[]), &[(HUB_HOST, closed_addr())]).await;
    let response = proxy
        .get("/v2/_catalog")
        .header(HOP, "1")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 502);
    assert_eq!(response.headers()[RESULT], "transport");
}

fn query_pairs(recorded: &Recorded) -> Vec<(String, String)> {
    let query = recorded.uri.query().unwrap_or("");
    form_urlencoded::parse(query.as_bytes())
        .into_owned()
        .collect()
}

fn query_values(recorded: &Recorded, key: &str) -> Vec<String> {
    query_pairs(recorded)
        .into_iter()
        .filter(|(name, _)| name == key)
        .map(|(_, value)| value)
        .collect()
}

fn paths(recorder: &Recorder) -> Vec<String> {
    recorder
        .requests()
        .iter()
        .map(|recorded| recorded.uri.path().to_string())
        .collect()
}

fn header<'a>(response: &'a reqwest::Response, name: &str) -> Option<&'a str> {
    response
        .headers()
        .get(name)
        .and_then(|value| value.to_str().ok())
}

fn with_client_credentials(mut request: RequestBuilder) -> RequestBuilder {
    for (name, value) in CLIENT_CREDENTIALS {
        request = request.header(name, value);
    }
    request
}

fn assert_upstream_credentials(recorded: &Recorded, bearer: Option<&str>) {
    assert_eq!(recorded.header("authorization"), bearer, "{recorded:?}");
    assert_eq!(
        recorded.headers.get_all("authorization").iter().count(),
        usize::from(bearer.is_some()),
        "{recorded:?}"
    );
    for (name, _) in &CLIENT_CREDENTIALS[1..] {
        assert!(!recorded.headers.contains_key(*name), "{recorded:?}");
    }
}

fn patterned_bytes(length: usize) -> Vec<u8> {
    (0..length)
        .map(|index| u8::try_from(index % 251).unwrap())
        .collect()
}

#[tokio::test]
async fn hub_manifest_request_adds_library_prefix_and_bearer_token() {
    let hub = canned(200, &[("content-type", MANIFEST_TYPE)], MANIFEST);
    let world = World::hub_only(hub).await;

    let response = with_client_credentials(world.proxy.get("/v2/nginx/manifests/latest"))
        .header("Accept", MANIFEST_TYPE)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);

    assert_eq!(world.auth.count(), 1);
    let token_request = world.auth.last();
    assert_eq!(token_request.uri.path(), "/token");
    assert_eq!(
        query_values(&token_request, "scope"),
        ["repository:library/nginx:pull"]
    );
    assert_eq!(
        query_values(&token_request, "service"),
        ["registry.docker.io"]
    );
    assert_upstream_credentials(&token_request, None);
    assert_eq!(token_request.header("host"), Some("auth.docker.io"));

    assert_eq!(world.hub.count(), 1);
    let upstream = world.hub.last();
    assert_eq!(upstream.method, reqwest::Method::GET);
    assert_eq!(
        upstream.path_and_query(),
        "/v2/library/nginx/manifests/latest"
    );
    assert_upstream_credentials(&upstream, Some("Bearer hub-token"));
    assert_eq!(upstream.header("accept"), Some(MANIFEST_TYPE));
    assert_eq!(upstream.header("cache-control"), Some("max-age=0"));
    assert_eq!(upstream.header("host"), Some(HUB_HOST));
}

#[tokio::test]
async fn hub_manifest_response_is_passed_through_with_cors_headers() {
    let hub = canned(
        200,
        &[
            ("content-type", MANIFEST_TYPE),
            ("docker-content-digest", DIGEST),
            ("etag", "\"abc\""),
            ("x-custom", "kept"),
        ],
        MANIFEST,
    );
    let world = World::hub_only(hub).await;

    let response = world
        .proxy
        .get("/v2/library/nginx/manifests/latest")
        .send()
        .await
        .unwrap();

    assert_eq!(response.status(), 200);
    assert_eq!(header(&response, "content-type"), Some(MANIFEST_TYPE));
    assert_eq!(header(&response, "docker-content-digest"), Some(DIGEST));
    assert_eq!(header(&response, "etag"), Some("\"abc\""));
    assert_eq!(header(&response, "x-custom"), Some("kept"));
    assert_eq!(header(&response, "access-control-allow-origin"), Some("*"));
    assert_eq!(
        header(&response, "access-control-expose-headers"),
        Some("*")
    );
    assert_eq!(response.text().await.unwrap(), MANIFEST);
}

#[tokio::test]
async fn hub_error_status_and_body_are_passed_through() {
    let errors = r#"{"errors":[{"code":"MANIFEST_UNKNOWN","message":"manifest unknown"}]}"#;
    let hub = canned(404, &[("content-type", "application/json")], errors);
    let world = World::hub_only(hub).await;

    let response = world
        .proxy
        .get("/v2/nginx/manifests/missing")
        .send()
        .await
        .unwrap();

    assert_eq!(response.status(), 404);
    assert_eq!(header(&response, "content-type"), Some("application/json"));
    assert_eq!(response.text().await.unwrap(), errors);
}

#[tokio::test]
async fn hub_library_prefix_only_applies_to_three_segment_paths() {
    let world = World::hub_only(canned(200, &[], "ok")).await;
    let cases = [
        (
            "/v2/nginx/blobs/sha256:abc",
            "/v2/library/nginx/blobs/sha256:abc",
        ),
        ("/v2/myorg/app/manifests/v1", "/v2/myorg/app/manifests/v1"),
        (
            "/v2/library/nginx/manifests/v1",
            "/v2/library/nginx/manifests/v1",
        ),
        ("/v2/a/b/c/tags/list", "/v2/a/b/c/tags/list"),
    ];

    for (requested, upstream_path) in cases {
        let response = world.proxy.get(requested).send().await.unwrap();
        assert_eq!(response.status(), 200, "{requested}");
        assert_eq!(
            world.hub.last().path_and_query(),
            upstream_path,
            "{requested}"
        );
    }

    let token_requests = world.auth.requests();
    assert_eq!(token_requests.len(), 3);
    for (request, repo) in token_requests
        .iter()
        .zip(["library/nginx", "myorg/app", "a/b/c"])
    {
        assert_eq!(
            query_values(request, "scope"),
            [format!("repository:{repo}:pull")]
        );
    }
}

#[tokio::test]
async fn hub_token_falls_back_to_access_token_field() {
    let auth = canned(200, &[], r#"{"access_token":"fallback-token"}"#);
    let world = World::start(
        &[],
        Mocks {
            hub: canned(200, &[], "ok"),
            auth,
            ..Mocks::default()
        },
    )
    .await;

    let response = world
        .proxy
        .get("/v2/nginx/manifests/latest")
        .send()
        .await
        .unwrap();

    assert_eq!(response.status(), 200);
    assert_eq!(
        world.hub.last().header("authorization"),
        Some("Bearer fallback-token")
    );
}

#[tokio::test]
async fn hub_request_proceeds_without_authorization_when_token_is_missing() {
    let auth = canned(200, &[], "{}");
    let world = World::start(
        &[],
        Mocks {
            hub: canned(200, &[], "ok"),
            auth,
            ..Mocks::default()
        },
    )
    .await;

    let response = world
        .proxy
        .get("/v2/nginx/manifests/latest")
        .header("Authorization", "Bearer client-token")
        .send()
        .await
        .unwrap();

    assert_eq!(response.status(), 200);
    assert_eq!(world.hub.count(), 1);
    assert_eq!(world.hub.last().header("authorization"), None);
}

#[tokio::test]
async fn hub_token_response_that_is_not_json_returns_bad_gateway() {
    let auth = canned(200, &[], "<html>nope</html>");
    let world = World::start(
        &[],
        Mocks {
            hub: canned(200, &[], "ok"),
            auth,
            ..Mocks::default()
        },
    )
    .await;

    let response = world
        .proxy
        .get("/v2/nginx/manifests/latest")
        .send()
        .await
        .unwrap();

    assert_eq!(response.status(), 502);
    let body: Value = serde_json::from_slice(&response.bytes().await.unwrap()).unwrap();
    assert_eq!(body["error"], "Bad Gateway");
    assert_eq!(world.hub.count(), 0);
}

#[tokio::test]
async fn hub_token_endpoint_unreachable_returns_bad_gateway() {
    let (hub_addr, hub) = spawn_mock(canned(200, &[], "ok")).await;
    let proxy = spawn_proxy(
        test_config(&[("AUTH_URL", AUTH_URL)]),
        &[(HUB_HOST, hub_addr), ("auth.docker.io", closed_addr())],
    )
    .await;

    let response = proxy
        .get("/v2/nginx/manifests/latest")
        .send()
        .await
        .unwrap();

    assert_eq!(response.status(), 502);
    assert_eq!(hub.count(), 0);
}

#[tokio::test]
async fn concurrent_hub_pulls_share_one_token_exchange_per_repository() {
    let auth = Router::new().fallback(any(|| async {
        // Keep the exchange in flight while the concurrent pulls reach the proxy.
        tokio::time::sleep(Duration::from_millis(100)).await;
        reply(200, &[], r#"{"token":"hub-token","expires_in":3600}"#)
    }));
    let world = World::start(
        &[],
        Mocks {
            hub: canned(200, &[], MANIFEST),
            auth,
            ..Mocks::default()
        },
    )
    .await;

    let pulls = (0..8).map(|tag| {
        world
            .proxy
            .get(&format!("/v2/nginx/manifests/v{tag}"))
            .timeout(Duration::from_secs(5))
            .send()
    });
    for result in join_all(pulls).await {
        assert_eq!(result.unwrap().status(), 200);
    }
    assert_eq!(world.auth.count(), 1);
    assert_eq!(world.hub.count(), 8);

    let same_repo = world
        .proxy
        .request(
            Method::HEAD,
            "/v2/library/nginx/manifests/latest?ns=docker.io",
        )
        .send()
        .await
        .unwrap();
    assert_eq!(same_repo.status(), 200);
    assert_eq!(world.auth.count(), 1);
    for recorded in world.hub.requests() {
        assert_upstream_credentials(&recorded, Some("Bearer hub-token"));
    }

    let other_repo = world
        .proxy
        .get("/v2/busybox/manifests/latest")
        .send()
        .await
        .unwrap();
    assert_eq!(other_repo.status(), 200);
    let exchanges = world.auth.requests();
    assert_eq!(exchanges.len(), 2);
    assert_eq!(
        query_values(&exchanges[0], "scope"),
        ["repository:library/nginx:pull"]
    );
    assert_eq!(
        query_values(&exchanges[1], "scope"),
        ["repository:library/busybox:pull"]
    );
}

#[tokio::test]
async fn pull_tokens_are_cached_separately_for_upstreams_that_share_an_issuer() {
    fn registry(token: &'static str) -> Router {
        mock_router(move |req| match req.uri().path() {
            "/v2/" => reply(
                401,
                &[(
                    "www-authenticate",
                    r#"Bearer realm="http://auth.docker.io/shared/token",service="shared-registry""#,
                )],
                "",
            ),
            _ if authorization(req) == Some(token) => reply(200, &[], MANIFEST),
            _ => reply(400, &[], "unexpected pull token"),
        })
    }

    let exchanges = AtomicUsize::new(0);
    let auth = mock_router(move |_| {
        let request = exchanges.fetch_add(1, Ordering::Relaxed);
        reply(
            200,
            &[],
            json!({"token": format!("token-{request}"), "expires_in": 3600}).to_string(),
        )
    });
    let world = World::start(
        &[("UPSTREAM", "cdn.test")],
        Mocks {
            auth,
            cdn: registry("Bearer token-0"),
            quay: registry("Bearer token-1"),
            ..Mocks::default()
        },
    )
    .await;

    for ns in ["cdn.test", "quay.io", "cdn.test", "quay.io"] {
        let target = format!("/v2/org/app/manifests/latest?ns={ns}");
        let response = world.proxy.get(&target).send().await.unwrap();
        assert_eq!(response.status(), 200, "{target}");
    }
    assert_eq!(world.auth.count(), 2);
    for exchange in world.auth.requests() {
        assert_eq!(exchange.uri.path(), "/shared/token");
        assert_eq!(query_values(&exchange, "service"), ["shared-registry"]);
        assert_eq!(
            query_values(&exchange, "scope"),
            ["repository:org/app:pull"]
        );
    }
}

#[tokio::test]
async fn concurrent_pull_token_exchanges_distinguish_issuer_and_service() {
    let anonymous_pulls = Arc::new(tokio::sync::Barrier::new(3));
    let quay = Router::new().fallback(move |req: Request| {
        let anonymous_pulls = anonymous_pulls.clone();
        async move {
            let (challenge, token) = match req.uri().path() {
                "/v2/" => return reply(200, &[], "{}"),
                "/v2/org/app/manifests/first" => (
                    r#"Bearer realm="http://auth.docker.io/first/token",service="one""#,
                    "Bearer first-token",
                ),
                "/v2/org/app/manifests/other-service" => (
                    r#"Bearer realm="http://auth.docker.io/first/token",service="two""#,
                    "Bearer other-service-token",
                ),
                "/v2/org/app/manifests/other-issuer" => (
                    r#"Bearer realm="http://auth.docker.io/second/token",service="one""#,
                    "Bearer other-issuer-token",
                ),
                _ => return reply(404, &[], ""),
            };
            match authorization(&req) {
                None => {
                    // Let all three pulls encounter a challenge before any token is issued.
                    anonymous_pulls.wait().await;
                    reply(401, &[("www-authenticate", challenge)], "")
                }
                Some(bearer) if bearer == token => reply(200, &[], MANIFEST),
                Some(_) => reply(400, &[], "unexpected pull token"),
            }
        }
    });
    let auth = mock_router(|req| {
        let service = form_urlencoded::parse(req.uri().query().unwrap_or("").as_bytes())
            .find(|(key, _)| key == "service")
            .map(|(_, value)| value);
        let token = match (req.uri().path(), service.as_deref()) {
            ("/first/token", Some("one")) => "first-token",
            ("/first/token", Some("two")) => "other-service-token",
            ("/second/token", Some("one")) => "other-issuer-token",
            _ => return reply(400, &[], "unexpected token exchange"),
        };
        reply(
            200,
            &[],
            json!({"token": token, "expires_in": 3600}).to_string(),
        )
    });
    let world = World::start(
        &[],
        Mocks {
            quay,
            auth,
            ..Mocks::default()
        },
    )
    .await;

    let pulls = ["first", "other-service", "other-issuer"].map(|tag| {
        world
            .proxy
            .get(&format!("/v2/org/app/manifests/{tag}?ns=quay.io"))
            .timeout(Duration::from_secs(5))
            .send()
    });
    for response in join_all(pulls).await {
        assert_eq!(response.unwrap().status(), 200);
    }
    assert_eq!(world.auth.count(), 3);
    for exchange in world.auth.requests() {
        assert_eq!(
            query_values(&exchange, "scope"),
            ["repository:org/app:pull"]
        );
    }
}

#[tokio::test]
async fn expired_token_is_replaced_before_the_next_pull() {
    const TOKEN_LIFETIME: Duration = Duration::from_secs(2);
    let exchanges = AtomicUsize::new(0);
    let auth = mock_router(move |_| {
        let request = exchanges.fetch_add(1, Ordering::Relaxed);
        reply(
            200,
            &[],
            json!({"token": format!("token-{request}"), "expires_in": TOKEN_LIFETIME.as_secs()})
                .to_string(),
        )
    });
    let world = World::start(
        &[],
        Mocks {
            hub: canned(200, &[], MANIFEST),
            auth,
            ..Mocks::default()
        },
    )
    .await;
    let target = "/v2/nginx/manifests/latest";

    for _ in 0..2 {
        let response = world.proxy.get(target).send().await.unwrap();
        assert_eq!(response.status(), 200);
        assert_upstream_credentials(&world.hub.last(), Some("Bearer token-0"));
    }
    assert_eq!(world.auth.count(), 1);

    tokio::time::sleep(TOKEN_LIFETIME).await;

    let fresh = world.proxy.get(target).send().await.unwrap();
    assert_eq!(fresh.status(), 200);
    assert_eq!(world.auth.count(), 2);
    assert_eq!(world.hub.count(), 3);
    assert_upstream_credentials(&world.hub.last(), Some("Bearer token-1"));
}

#[tokio::test]
async fn hub_401_replaces_the_cached_token_and_retries_the_pull_once() {
    let exchanges = AtomicUsize::new(0);
    let auth = mock_router(move |_| {
        let token = if exchanges.fetch_add(1, Ordering::Relaxed) == 0 {
            "old-token"
        } else {
            "fresh-token"
        };
        reply(
            200,
            &[],
            json!({"token": token, "expires_in": 3600}).to_string(),
        )
    });
    let hub = mock_router(|req| match (req.uri().path(), authorization(req)) {
        ("/v2/library/nginx/manifests/first", Some("Bearer old-token"))
        | ("/v2/library/nginx/manifests/next", Some("Bearer fresh-token")) => {
            reply(200, &[], MANIFEST)
        }
        _ => reply(401, &[("www-authenticate", HUB_CHALLENGE)], ""),
    });
    let world = World::start(
        &[],
        Mocks {
            hub,
            auth,
            ..Mocks::default()
        },
    )
    .await;

    let warm = world
        .proxy
        .get("/v2/nginx/manifests/first")
        .send()
        .await
        .unwrap();
    assert_eq!(warm.status(), 200);
    assert_eq!(world.auth.count(), 1);
    let next = "/v2/nginx/manifests/next";

    let retried = world
        .proxy
        .get(next)
        .timeout(Duration::from_secs(5))
        .send()
        .await
        .unwrap();
    assert_eq!(retried.status(), 200);
    assert!(!retried.headers().contains_key("www-authenticate"));
    assert_eq!(retried.text().await.unwrap(), MANIFEST);
    assert_eq!(world.auth.count(), 2);
    assert_eq!(world.hub.count(), 3);

    let reused = world.proxy.get(next).send().await.unwrap();
    assert_eq!(reused.status(), 200);
    assert_eq!(world.auth.count(), 2);
    let pulls = world.hub.requests();
    assert_eq!(pulls.len(), 4);
    for (recorded, bearer) in pulls.iter().zip([
        "Bearer old-token",
        "Bearer old-token",
        "Bearer fresh-token",
        "Bearer fresh-token",
    ]) {
        assert_upstream_credentials(recorded, Some(bearer));
    }
    for exchange in world.auth.requests() {
        assert_eq!(
            query_values(&exchange, "scope"),
            ["repository:library/nginx:pull"]
        );
    }
}

#[tokio::test]
async fn hub_blob_absolute_redirect_is_followed_without_authorization() {
    const SIGNED_PATH: &str =
        "/storage/blob?X-Amz-Signature=abc&X-Amz-Credential=id%2fdate&opaque=a%2Bb&opaque=c";
    let location = format!("http://cdn.test{SIGNED_PATH}");
    let hub = canned(
        307,
        &[("location", &location), ("docker-content-digest", DIGEST)],
        "",
    );
    let blob = patterned_bytes(1000);
    let cdn = canned(
        200,
        &[
            ("content-type", "application/octet-stream"),
            ("cache-control", "public, max-age=31536000"),
        ],
        blob.clone(),
    );
    let world = World::start(
        &[],
        Mocks {
            hub,
            auth: token_router("hub-token"),
            cdn,
            ..Mocks::default()
        },
    )
    .await;

    let response =
        with_client_credentials(world.proxy.get("/v2/nginx/blobs/sha256:abc?ns=docker.io"))
            .send()
            .await
            .unwrap();

    assert_eq!(response.status(), 200);
    assert_eq!(header(&response, "location"), None);
    assert_eq!(header(&response, "cache-control"), Some("max-age=1500"));
    assert_eq!(
        header(&response, "content-type"),
        Some("application/octet-stream")
    );
    assert_eq!(header(&response, "content-length"), Some("1000"));
    assert_eq!(header(&response, "docker-content-digest"), Some(DIGEST));
    assert_eq!(header(&response, "access-control-allow-origin"), Some("*"));
    assert_eq!(response.bytes().await.unwrap().as_ref(), blob.as_slice());

    assert_eq!(world.hub.count(), 1);
    let upstream = world.hub.last();
    assert_eq!(
        upstream.path_and_query(),
        "/v2/library/nginx/blobs/sha256:abc"
    );
    assert_upstream_credentials(&upstream, Some("Bearer hub-token"));
    assert_eq!(world.cdn.count(), 1);
    let cdn_request = world.cdn.last();
    assert_eq!(cdn_request.method, reqwest::Method::GET);
    assert_eq!(cdn_request.path_and_query(), SIGNED_PATH);
    assert_upstream_credentials(&cdn_request, None);
    assert_eq!(cdn_request.header("host"), Some("cdn.test"));
    assert_eq!(cdn_request.header("user-agent"), Some("Docker-Client"));
}

#[tokio::test]
async fn hub_blob_relative_redirect_is_resolved_against_upstream_url() {
    let hub = mock_router(|req| match req.uri().path() {
        "/storage/blobs/abc" => reply(
            200,
            &[("content-type", "application/octet-stream")],
            "blob-bytes",
        ),
        _ => reply(
            307,
            &[
                ("location", "/storage/blobs/abc?token=1"),
                ("docker-content-digest", DIGEST),
            ],
            "",
        ),
    });
    let world = World::hub_only(hub).await;

    let response = world
        .proxy
        .get("/v2/nginx/blobs/sha256:abc")
        .send()
        .await
        .unwrap();

    assert_eq!(response.status(), 200);
    assert_eq!(header(&response, "location"), None);
    assert_eq!(header(&response, "cache-control"), Some("max-age=1500"));
    assert_eq!(header(&response, "docker-content-digest"), Some(DIGEST));
    assert_eq!(header(&response, "content-length"), Some("10"));
    assert_eq!(response.text().await.unwrap(), "blob-bytes");

    let requests = world.hub.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(
        requests[0].path_and_query(),
        "/v2/library/nginx/blobs/sha256:abc"
    );
    assert_eq!(requests[1].path_and_query(), "/storage/blobs/abc?token=1");
    assert_eq!(requests[1].header("authorization"), None);
}

#[tokio::test]
async fn redirect_adds_missing_docker_headers_but_keeps_final_ones() {
    let hub = canned(
        307,
        &[
            ("location", "http://cdn.test/blob"),
            ("docker-content-digest", DIGEST),
            ("docker-distribution-api-version", "registry/2.0"),
        ],
        "",
    );
    let cdn = canned(
        200,
        &[("docker-distribution-api-version", "cdn/1.0")],
        "payload",
    );
    let world = World::start(
        &[],
        Mocks {
            hub,
            auth: token_router("hub-token"),
            cdn,
            ..Mocks::default()
        },
    )
    .await;

    let response = world
        .proxy
        .get("/v2/nginx/blobs/sha256:abc")
        .send()
        .await
        .unwrap();

    assert_eq!(response.status(), 200);
    assert_eq!(header(&response, "docker-content-digest"), Some(DIGEST));
    assert_eq!(
        header(&response, "docker-distribution-api-version"),
        Some("cdn/1.0")
    );
}

#[tokio::test]
async fn redirect_chain_on_the_cdn_is_followed() {
    let hub = canned(307, &[("location", "http://cdn.test/first")], "");
    let cdn = mock_router(|req| match req.uri().path() {
        "/first" => reply(302, &[("location", "/second")], ""),
        _ => reply(200, &[], "final"),
    });
    let world = World::start(
        &[],
        Mocks {
            hub,
            auth: token_router("hub-token"),
            cdn,
            ..Mocks::default()
        },
    )
    .await;

    let response = world
        .proxy
        .get("/v2/nginx/blobs/sha256:abc")
        .send()
        .await
        .unwrap();

    assert_eq!(response.status(), 200);
    assert_eq!(response.text().await.unwrap(), "final");
    assert_eq!(paths(&world.cdn), ["/first", "/second"]);
}

#[tokio::test]
async fn redirect_on_other_paths_does_not_leak_client_authorization() {
    let hub = canned(302, &[("location", "http://cdn.test/catalog")], "");
    let cdn = canned(200, &[], "from-cdn");
    let world = World::start(
        &[],
        Mocks {
            hub,
            cdn,
            ..Mocks::default()
        },
    )
    .await;

    let response = with_client_credentials(world.proxy.get("/v2/_catalog"))
        .send()
        .await
        .unwrap();

    assert_eq!(response.status(), 200);
    assert_eq!(response.text().await.unwrap(), "from-cdn");
    assert_upstream_credentials(&world.hub.last(), None);
    assert_upstream_credentials(&world.cdn.last(), None);
    assert_eq!(world.auth.count(), 0);
}

#[tokio::test]
async fn client_token_endpoints_return_not_found_without_contacting_upstreams() {
    let world = World::start(
        &[],
        Mocks {
            hub: token_router("hub-token"),
            auth: token_router("auth-token"),
            quay: token_router("quay-token"),
            ..Mocks::default()
        },
    )
    .await;

    for target in [
        "/token",
        "/v2/token",
        "/service/token",
        "/token?service=registry.docker.io&scope=repository%3Abusybox%3Apull",
        "/v2/token?ns=quay.io&service=quay.io",
        "/service/token?ns=quay.io",
    ] {
        let response = world.proxy.get(target).send().await.unwrap();
        assert_eq!(response.status(), 404, "{target}");
    }
    assert_eq!(world.upstream_request_count(), 0);
}

#[tokio::test]
async fn hub_internal_token_request_uses_configured_auth_url() {
    let (hub_addr, hub) = spawn_mock(canned(200, &[], MANIFEST)).await;
    let (auth_addr, auth) = spawn_mock(token_router("custom-token")).await;
    let proxy = spawn_proxy(
        test_config(&[("AUTH_URL", "http://auth.example.test")]),
        &[(HUB_HOST, hub_addr), ("auth.example.test", auth_addr)],
    )
    .await;

    let response = proxy
        .get("/v2/busybox/manifests/latest")
        .send()
        .await
        .unwrap();

    assert_eq!(response.status(), 200);
    assert_eq!(auth.count(), 1);
    let token_request = auth.last();
    assert_eq!(token_request.uri.path(), "/token");
    assert_eq!(token_request.header("host"), Some("auth.example.test"));
    assert_eq!(
        query_values(&token_request, "scope"),
        ["repository:library/busybox:pull"]
    );
    assert_upstream_credentials(&hub.last(), Some("Bearer custom-token"));
}

#[tokio::test]
async fn token_in_repository_or_manifest_tag_is_valid() {
    let world = World::hub_only(canned(200, &[], MANIFEST)).await;
    for (path, repository, tag) in [
        ("/v2/tokenizer/manifests/latest", "tokenizer", "latest"),
        ("/v2/nginx/manifests/token", "nginx", "token"),
    ] {
        let response = world.proxy.get(path).send().await.unwrap();

        assert_eq!(response.status(), 200, "{path}");
        assert_eq!(response.text().await.unwrap(), MANIFEST);
        assert_eq!(
            world.hub.last().path_and_query(),
            format!("/v2/library/{repository}/manifests/{tag}")
        );
        assert_upstream_credentials(&world.hub.last(), Some("Bearer hub-token"));
        assert_eq!(
            query_values(&world.auth.last(), "scope"),
            [format!("repository:library/{repository}:pull")]
        );
    }
}

#[tokio::test]
async fn get_and_head_pings_are_answered_locally() {
    let world = World::start(
        &[("MODE", "route")],
        Mocks {
            hub: canned(401, &[("www-authenticate", HUB_CHALLENGE)], ""),
            quay: quay_registry(),
            ..Mocks::default()
        },
    )
    .await;

    for method in [Method::GET, Method::HEAD] {
        for target in [
            "/v2/",
            "/v2",
            "/v2/?ns=quay.io",
            "/v2?hubhost=quay.example.com",
        ] {
            let response = with_client_credentials(world.proxy.request(method.clone(), target))
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), 200, "{method} {target}");
            assert_eq!(
                header(&response, "docker-distribution-api-version"),
                Some("registry/2.0"),
                "{method} {target}"
            );
            assert!(!response.headers().contains_key("www-authenticate"));
            if method == Method::HEAD {
                assert!(response.bytes().await.unwrap().is_empty());
            }
        }
    }
    assert_eq!(world.upstream_request_count(), 0);
}

#[tokio::test]
async fn route_mode_host_prefix_authenticates_against_challenge_realm() {
    let world = World::start(
        &[("MODE", "route")],
        Mocks {
            quay: quay_registry(),
            ..Mocks::default()
        },
    )
    .await;

    let response = with_client_credentials(world.proxy.get("/v2/org/app/manifests/latest"))
        .header("Host", "quay.example.com")
        .send()
        .await
        .unwrap();

    assert_eq!(response.status(), 200);
    assert_eq!(header(&response, "docker-content-digest"), Some(DIGEST));
    assert_eq!(response.text().await.unwrap(), MANIFEST);

    assert_eq!(
        paths(&world.quay),
        ["/v2/", "/token", "/v2/org/app/manifests/latest"]
    );
    let requests = world.quay.requests();
    assert_upstream_credentials(&requests[0], None);
    assert_eq!(query_values(&requests[1], "service"), ["quay.io"]);
    assert_eq!(
        query_values(&requests[1], "scope"),
        ["repository:org/app:pull"]
    );
    assert!(
        requests[1]
            .uri
            .query()
            .unwrap()
            .contains("scope=repository%3Aorg%2Fapp%3Apull"),
        "scope should be form-encoded: {:?}",
        requests[1].uri.query()
    );
    assert_upstream_credentials(&requests[1], None);
    assert_upstream_credentials(&requests[2], Some("Bearer quay-token"));
    assert_eq!(world.hub.count(), 0);
}

#[tokio::test]
async fn ns_query_selects_non_hub_upstream_without_library_prefix() {
    let world = World::start(
        &[],
        Mocks {
            quay: quay_registry(),
            ..Mocks::default()
        },
    )
    .await;

    let response = world
        .proxy
        .get("/v2/app/manifests/latest?ns=quay.io")
        .send()
        .await
        .unwrap();

    assert_eq!(response.status(), 200);
    let requests = world.quay.requests();
    assert_eq!(requests.len(), 3);
    assert_eq!(query_values(&requests[1], "scope"), ["repository:app:pull"]);
    assert_eq!(requests[0].path_and_query(), "/v2/");
    assert_eq!(requests[2].path_and_query(), "/v2/app/manifests/latest");
    assert_eq!(
        requests[2].header("authorization"),
        Some("Bearer quay-token")
    );
    assert_eq!(world.auth.count(), 0);
}

#[tokio::test]
async fn non_hub_without_challenge_requests_content_without_authorization() {
    let quay = mock_router(|req| match req.uri().path() {
        "/v2/" => reply(200, &[], "{}"),
        _ => reply(200, &[("content-type", MANIFEST_TYPE)], MANIFEST),
    });
    let world = World::start(
        &[],
        Mocks {
            quay,
            ..Mocks::default()
        },
    )
    .await;

    let response = world
        .proxy
        .get("/v2/org/app/manifests/latest?ns=quay.io")
        .send()
        .await
        .unwrap();

    assert_eq!(response.status(), 200);
    assert_eq!(paths(&world.quay), ["/v2/", "/v2/org/app/manifests/latest"]);
    assert_eq!(world.quay.last().header("authorization"), None);
}

#[tokio::test]
async fn non_hub_uses_content_challenge_when_internal_probe_has_no_challenge() {
    let quay = mock_router(|req| match req.uri().path() {
        "/v2/" => reply(200, &[], "{}"),
        "/service/token" => reply(200, &[], r#"{"token":"quay-token","expires_in":3600}"#),
        _ if authorization(req) == Some("Bearer quay-token") => reply(200, &[], MANIFEST),
        _ => reply(
            401,
            &[(
                "www-authenticate",
                r#"Bearer realm="http://quay.io/service/token",service="quay-pull",scope="repository:org/app:pull""#,
            )],
            "",
        ),
    });
    let world = World::start(
        &[],
        Mocks {
            quay,
            ..Mocks::default()
        },
    )
    .await;
    let target = "/v2/org/app/manifests/latest?ns=quay.io";

    let response = with_client_credentials(world.proxy.get(target))
        .send()
        .await
        .unwrap();

    assert_eq!(response.status(), 200);
    assert_eq!(response.text().await.unwrap(), MANIFEST);
    assert_eq!(
        paths(&world.quay),
        [
            "/v2/",
            "/v2/org/app/manifests/latest",
            "/service/token",
            "/v2/org/app/manifests/latest"
        ]
    );
    let requests = world.quay.requests();
    for recorded in &requests[..3] {
        assert_upstream_credentials(recorded, None);
    }
    assert_eq!(query_values(&requests[2], "service"), ["quay-pull"]);
    assert_eq!(
        query_values(&requests[2], "scope"),
        ["repository:org/app:pull"]
    );
    assert_upstream_credentials(&requests[3], Some("Bearer quay-token"));

    let cached = world.proxy.get(target).send().await.unwrap();
    assert_eq!(cached.status(), 200);
    assert_upstream_credentials(&world.quay.last(), Some("Bearer quay-token"));
    assert_eq!(
        paths(&world.quay)
            .iter()
            .filter(|path| *path == "/service/token")
            .count(),
        1
    );
}

#[tokio::test]
async fn upstream_401_after_one_token_retry_becomes_generic_denial() {
    let quay = mock_router(|req| match req.uri().path() {
        "/token" => reply(200, &[], r#"{"token":"quay-token","expires_in":3600}"#),
        _ => reply(
            401,
            &[
                ("www-authenticate", QUAY_CHALLENGE),
                ("www-authenticate", r#"Basic realm="upstream-private""#),
            ],
            "upstream-only message",
        ),
    });
    let world = World::start(
        &[],
        Mocks {
            quay,
            ..Mocks::default()
        },
    )
    .await;

    let response = world
        .proxy
        .get("/v2/org/app/manifests/latest?ns=quay.io")
        .timeout(Duration::from_secs(5))
        .send()
        .await
        .unwrap();

    assert_eq!(response.status(), 403);
    assert!(!response.headers().contains_key("www-authenticate"));
    let body = response.text().await.unwrap();
    assert!(!body.contains("upstream-only message"), "{body}");
    assert!(!body.contains("quay.io"), "{body}");
    let body: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(body["errors"][0]["code"], "DENIED");
    let paths = paths(&world.quay);
    assert_eq!(
        paths.iter().filter(|path| *path == "/token").count(),
        2,
        "{paths:?}"
    );
    assert_eq!(
        paths
            .iter()
            .filter(|path| *path == "/v2/org/app/manifests/latest")
            .count(),
        2,
        "{paths:?}"
    );
}

#[tokio::test]
async fn upstream_401_without_obtainable_token_becomes_generic_denial() {
    let quay = mock_router(|req| match req.uri().path() {
        "/v2/" => reply(200, &[], "{}"),
        "/token" => reply(500, &[], "token service error"),
        _ => reply(
            401,
            &[("www-authenticate", QUAY_CHALLENGE)],
            "upstream-only message",
        ),
    });
    let world = World::start(
        &[],
        Mocks {
            quay,
            ..Mocks::default()
        },
    )
    .await;

    let response = world
        .proxy
        .get("/v2/org/app/manifests/latest?ns=quay.io")
        .send()
        .await
        .unwrap();

    assert_eq!(response.status(), 403);
    assert!(!response.headers().contains_key("www-authenticate"));
    let body = response.text().await.unwrap();
    assert!(!body.contains("upstream-only message"), "{body}");
    let body: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(body["errors"][0]["code"], "DENIED");
    assert_eq!(
        paths(&world.quay),
        ["/v2/", "/v2/org/app/manifests/latest", "/token"]
    );
}

#[tokio::test]
async fn unknown_ns_is_denied_without_contacting_any_upstream() {
    let world = World::start(&[], Mocks::default()).await;
    let targets = [
        "/v2/nginx/manifests/latest?ns=evil.example.com",
        "/v2/?ns=evil.example.com",
        "/v2?ns=evil.example.com",
        "/v2/_catalog?ns=127.0.0.1%3A9",
    ];

    for target in targets {
        let response = world.proxy.get(target).send().await.unwrap();
        assert_eq!(response.status(), 403, "{target}");
        assert!(header(&response, "content-type").is_some_and(|value| value.contains("json")));
        let body: Value = serde_json::from_slice(&response.bytes().await.unwrap()).unwrap();
        assert_eq!(
            body,
            serde_json::from_str::<Value>(DENIED_BODY).unwrap(),
            "{target}"
        );
    }
    assert_eq!(world.upstream_request_count(), 0);
}

#[tokio::test]
async fn ns_docker_io_routes_to_hub_even_when_upstream_is_another_registry() {
    let world = World::start(
        &[("UPSTREAM", "quay.io")],
        Mocks {
            hub: canned(200, &[], MANIFEST),
            auth: token_router("hub-token"),
            quay: quay_registry(),
            ..Mocks::default()
        },
    )
    .await;

    let response = world
        .proxy
        .get("/v2/nginx/manifests/latest?ns=docker.io")
        .send()
        .await
        .unwrap();

    assert_eq!(response.status(), 200);
    assert_eq!(
        world.hub.last().path_and_query(),
        "/v2/library/nginx/manifests/latest"
    );
    assert_eq!(
        world.hub.last().header("authorization"),
        Some("Bearer hub-token")
    );
    assert_eq!(world.quay.count(), 0);
}

#[tokio::test]
async fn single_mode_uses_configured_upstream() {
    let world = World::start(
        &[("UPSTREAM", "quay.io")],
        Mocks {
            quay: canned(200, &[], "catalog"),
            ..Mocks::default()
        },
    )
    .await;

    let response = world.proxy.get("/v2/_catalog").send().await.unwrap();

    assert_eq!(response.text().await.unwrap(), "catalog");
    assert_eq!(world.quay.last().header("host"), Some("quay.io"));
    assert_eq!(world.hub.count(), 0);
}

#[tokio::test]
async fn only_supported_query_pairs_reach_the_selected_upstream() {
    let world = World::start(
        &[("MODE", "route")],
        Mocks {
            quay: canned(200, &[], "ok"),
            ..Mocks::default()
        },
    )
    .await;
    let cases = [
        (
            "/v2/_catalog?hubhost=quay.example.com&n=10&n=20&last=org%2fapp",
            "/v2/_catalog?n=10&n=20&last=org%2fapp",
        ),
        (
            "/v2/org/app/tags/list?ns=quay.io&hubhost=docker.example.com&n=5&last=v1.0",
            "/v2/org/app/tags/list?n=5&last=v1.0",
        ),
        (
            "/v2/org/app/referrers/sha256:abc?artifactType=application%2Fvnd.example.sbom%2Bjson&ns=quay.io",
            "/v2/org/app/referrers/sha256:abc?artifactType=application%2Fvnd.example.sbom%2Bjson",
        ),
    ];

    for (target, expected) in cases {
        let response = world.proxy.get(target).send().await.unwrap();
        assert_eq!(response.status(), 200, "{target}");
        assert_eq!(world.quay.last().path_and_query(), expected, "{target}");
    }
    assert_eq!(world.hub.count(), 0);
    assert_eq!(world.auth.count(), 0);
}

#[tokio::test]
async fn unsupported_or_malformed_queries_are_rejected_locally() {
    let world = World::hub_only(canned(200, &[], "ok")).await;
    for target in [
        "/v2/?n=10",
        "/v2?ns=%GG",
        "/v2/nginx/manifests/latest?last=v1",
        "/v2/nginx/blobs/sha256:abc?signature=client-value",
        "/v2/nginx/tags/list?artifactType=application%2Fjson",
        "/v2/nginx/referrers/sha256:abc?n=10",
        "/v2/_catalog?n=1&unknown=value",
        "/v2/_catalog?n=1;last=org/app",
    ] {
        let response = world.proxy.get(target).send().await.unwrap();
        assert_eq!(response.status(), 400, "{target}");
    }
    assert_eq!(world.upstream_request_count(), 0);
}

#[tokio::test]
async fn pagination_links_keep_the_selected_upstream_on_the_proxy() {
    let quay = mock_router(|req| match (req.uri().path(), req.uri().query()) {
        ("/v2/", _) => reply(200, &[], "{}"),
        (_, Some(query)) if query.contains("last=") => reply(200, &[], "second page"),
        ("/v2/org/app/tags/list", _) => reply(
            200,
            &[(
                "link",
                r#"<http://quay.io/v2/org/app/tags/list?n=1&last=v1>; rel="next""#,
            )],
            "first page",
        ),
        ("/v2/_catalog", _) => reply(
            200,
            &[(
                "link",
                r#"</v2/_catalog?n=1&last=org%2Fapp&ns=docker.io>; rel="next""#,
            )],
            "first page",
        ),
        _ => reply(404, &[], ""),
    });
    let world = World::start(
        &[("MODE", "route")],
        Mocks {
            quay,
            ..Mocks::default()
        },
    )
    .await;

    for (path, routing, last) in [
        ("/v2/org/app/tags/list", "ns=quay.io", "v1"),
        ("/v2/_catalog", "hubhost=quay.example.com", "org/app"),
    ] {
        let response = world
            .proxy
            .get(&format!("{path}?n=1&{routing}"))
            .send()
            .await
            .unwrap();

        assert_eq!(response.status(), 200, "{path}");
        assert_eq!(world.quay.last().path_and_query(), format!("{path}?n=1"));
        let link = header(&response, "link").expect("next page link");
        let (target, params) = link.strip_prefix('<').unwrap().split_once('>').unwrap();
        assert!(
            params.split(';').any(|part| part.trim() == r#"rel="next""#),
            "{link}"
        );
        let (next_path, next_query) = target.split_once('?').unwrap();
        assert_eq!(next_path, path);
        let mut next_query: Vec<_> = form_urlencoded::parse(next_query.as_bytes())
            .into_owned()
            .collect();
        next_query.sort_unstable();
        assert_eq!(
            next_query,
            [("last", last), ("n", "1"), ("ns", "quay.io")]
                .map(|(key, value)| (key.to_owned(), value.to_owned())),
            "{link}"
        );
        let next = world.proxy.get(target).send().await.unwrap();
        assert_eq!(next.status(), 200, "{link}");
        assert_eq!(next.text().await.unwrap(), "second page");
        let upstream = world.quay.last();
        assert_eq!(upstream.uri.path(), path);
        assert_eq!(query_values(&upstream, "last"), [last]);
        assert_eq!(query_values(&upstream, "n"), ["1"]);
        assert_eq!(query_pairs(&upstream).len(), 2);
    }
    assert_eq!(world.hub.count(), 0);
    assert_eq!(world.auth.count(), 0);
}

#[tokio::test]
async fn compressed_body_and_headers_are_passed_through_unchanged() {
    let compressed: Vec<u8> = [&[0x1f, 0x8b, 0x08, 0x00][..], &patterned_bytes(300)].concat();
    let length = compressed.len().to_string();
    let hub = canned(
        200,
        &[
            ("content-encoding", "gzip"),
            ("content-type", "application/json"),
            ("content-length", &length),
        ],
        compressed.clone(),
    );
    let world = World::hub_only(hub).await;

    let response = world
        .proxy
        .get("/v2/_catalog")
        .header("Accept-Encoding", "gzip")
        .send()
        .await
        .unwrap();

    assert_eq!(header(&response, "content-encoding"), Some("gzip"));
    assert_eq!(header(&response, "content-length"), Some(length.as_str()));
    assert_eq!(
        response.bytes().await.unwrap().as_ref(),
        compressed.as_slice()
    );
    assert_eq!(world.hub.last().header("accept-encoding"), Some("gzip"));
}

#[tokio::test]
async fn upstream_request_headers_follow_the_base_header_rules() {
    let world = World::start(
        &[("AUTH_MODE", "noauth")],
        Mocks {
            hub: canned(200, &[], "ok"),
            ..Mocks::default()
        },
    )
    .await;

    let response = with_client_credentials(world.proxy.get("/v2/_catalog"))
        .header("User-Agent", "podman/5.0")
        .header("Accept", "application/json")
        .header("Accept-Language", "de")
        .header("Cache-Control", "no-cache")
        .header("Range", "bytes=0-10")
        .header("X-Forwarded-For", "203.0.113.9")
        .send()
        .await
        .unwrap();

    assert_eq!(response.status(), 200);
    let upstream = world.hub.last();
    assert_eq!(upstream.header("user-agent"), Some("podman/5.0"));
    assert_eq!(upstream.header("accept"), Some("application/json"));
    assert_eq!(upstream.header("accept-language"), Some("de"));
    assert_upstream_credentials(&upstream, None);
    assert_eq!(upstream.header("cache-control"), Some("max-age=0"));
    assert_eq!(upstream.header("range"), None);
    assert_eq!(upstream.header("x-forwarded-for"), None);
}

#[tokio::test]
async fn upstream_request_headers_use_defaults_when_client_sends_none() {
    let world = World::hub_only(canned(200, &[], "ok")).await;

    world.proxy.get("/v2/_catalog").send().await.unwrap();

    let upstream = world.hub.last();
    assert_eq!(upstream.header("user-agent"), Some("Docker-Client"));
    assert!(upstream.header("accept").is_some());
    assert_eq!(upstream.header("accept-language"), None);
    assert_eq!(upstream.header("accept-encoding"), None);
    assert_eq!(upstream.header("authorization"), None);
}

#[tokio::test]
async fn unsupported_registry_paths_return_not_found_without_contacting_upstreams() {
    let world = World::hub_only(canned(200, &[], "ok")).await;

    for target in [
        "/v2/blobs/uploads?x=1",
        "/v2/org/app/manifests/latest/extra",
        "/v2/org/app/tags/latest",
        "/other?ns=docker.io",
    ] {
        let response = world.proxy.get(target).send().await.unwrap();
        assert_eq!(response.status(), 404, "{target}");
    }
    assert_eq!(world.upstream_request_count(), 0);
}

#[tokio::test]
async fn request_body_is_not_forwarded_and_method_is_kept() {
    let hub = Router::new().fallback(any(|body: Bytes| async move { body.len().to_string() }));
    let world = World::hub_only(hub).await;

    let response = world
        .proxy
        .request(reqwest::Method::POST, "/v2/_catalog")
        .body("payload")
        .send()
        .await
        .unwrap();

    assert_eq!(world.hub.last().method, reqwest::Method::POST);
    assert_eq!(response.text().await.unwrap(), "0");
}

#[tokio::test]
async fn hop_by_hop_and_security_policy_headers_are_dropped() {
    let hub = mock_router(|_| {
        let mut response = reply(
            200,
            &[
                ("keep-alive", "timeout=5"),
                ("proxy-connection", "keep-alive"),
                ("te", "trailers"),
                ("trailer", "x-checksum"),
                ("upgrade", "h2c"),
                ("content-security-policy", "default-src 'none'"),
                ("content-security-policy-report-only", "default-src 'none'"),
                ("clear-site-data", "\"cache\""),
                ("x-custom", "kept"),
                ("vary", "Accept"),
            ],
            "body",
        );
        response
            .headers_mut()
            .append("vary", "Accept-Encoding".parse().unwrap());
        response
    });
    let world = World::hub_only(hub).await;

    let response = world.proxy.get("/v2/_catalog").send().await.unwrap();

    for dropped in [
        "keep-alive",
        "proxy-connection",
        "te",
        "trailer",
        "upgrade",
        "content-security-policy",
        "content-security-policy-report-only",
        "clear-site-data",
    ] {
        assert_eq!(header(&response, dropped), None, "{dropped}");
    }
    assert_eq!(header(&response, "x-custom"), Some("kept"));
    assert_eq!(response.headers().get_all("vary").iter().count(), 2);
    assert_eq!(response.text().await.unwrap(), "body");
}

#[tokio::test]
async fn head_request_keeps_content_length_and_has_empty_body() {
    let hub = mock_router(|_| {
        reply(
            200,
            &[("content-length", "100"), ("docker-content-digest", DIGEST)],
            "",
        )
    });
    let world = World::hub_only(hub).await;

    let response = world
        .proxy
        .request(reqwest::Method::HEAD, "/v2/nginx/manifests/latest")
        .send()
        .await
        .unwrap();

    assert_eq!(response.status(), 200);
    assert_eq!(header(&response, "content-length"), Some("100"));
    assert_eq!(header(&response, "docker-content-digest"), Some(DIGEST));
    assert!(response.bytes().await.unwrap().is_empty());
    let upstream = world.hub.last();
    assert_eq!(upstream.method, reqwest::Method::HEAD);
    assert_eq!(
        upstream.path_and_query(),
        "/v2/library/nginx/manifests/latest"
    );
    assert_eq!(upstream.header("authorization"), Some("Bearer hub-token"));
}

#[tokio::test]
async fn unreachable_upstream_returns_bad_gateway_json() {
    let proxy = spawn_proxy(test_config(&[]), &[(HUB_HOST, closed_addr())]).await;

    let response = proxy.get("/v2/_catalog").send().await.unwrap();

    assert_eq!(response.status(), 502);
    assert!(header(&response, "content-type").is_some_and(|value| value.contains("json")));
    let body: Value = serde_json::from_slice(&response.bytes().await.unwrap()).unwrap();
    assert_eq!(body["error"], "Bad Gateway");
    assert!(
        body["message"]
            .as_str()
            .is_some_and(|message| !message.is_empty())
    );
}

#[tokio::test]
async fn cors_preflight_is_answered_locally_even_with_malformed_query() {
    let world = World::hub_only(canned(200, &[], "ok")).await;

    let response = world
        .proxy
        .request(
            reqwest::Method::OPTIONS,
            "/v2/nginx/manifests/latest?ns=%GG",
        )
        .header("Origin", "https://app.example.com")
        .header("Access-Control-Request-Method", "GET")
        .header("Access-Control-Request-Headers", "authorization")
        .send()
        .await
        .unwrap();

    assert_eq!(response.status(), 204);
    assert_eq!(header(&response, "access-control-allow-origin"), Some("*"));
    assert_eq!(
        header(&response, "access-control-allow-methods"),
        Some("GET,POST,PUT,PATCH,TRACE,DELETE,HEAD,OPTIONS")
    );
    assert_eq!(header(&response, "access-control-max-age"), Some("1728000"));
    assert!(response.bytes().await.unwrap().is_empty());
    assert_eq!(world.upstream_request_count(), 0);
}

#[tokio::test]
async fn options_without_request_headers_is_forwarded_upstream() {
    let world = World::hub_only(canned(200, &[], "ok")).await;

    let response = world
        .proxy
        .request(reqwest::Method::OPTIONS, "/v2/_catalog")
        .send()
        .await
        .unwrap();

    assert_eq!(response.status(), 200);
    assert_eq!(world.hub.count(), 1);
    assert_eq!(world.hub.last().method, reqwest::Method::OPTIONS);
}

#[tokio::test]
async fn large_streamed_body_arrives_byte_identical() {
    let payload = patterned_bytes(8 * 1024 * 1024);
    let hub = canned(
        200,
        &[("content-type", "application/octet-stream")],
        payload.clone(),
    );
    let world = World::hub_only(hub).await;

    let response = world.proxy.get("/v2/_catalog").send().await.unwrap();

    assert_eq!(response.status(), 200);
    assert_eq!(
        header(&response, "content-length"),
        Some(payload.len().to_string().as_str())
    );
    let received = response.bytes().await.unwrap();
    assert_eq!(received.len(), payload.len());
    assert!(
        received.as_ref() == payload.as_slice(),
        "body differs from upstream payload"
    );
}

#[tokio::test]
async fn repeated_accept_headers_are_all_forwarded() {
    let world = World::start(
        &[("MODE", "route")],
        Mocks {
            quay: quay_registry(),
            ..Mocks::default()
        },
    )
    .await;
    let index_type = "application/vnd.oci.image.index.v1+json";

    let response = world
        .proxy
        .get("/v2/org/app/manifests/latest")
        .header("Host", "quay.example.com")
        .header("Accept", MANIFEST_TYPE)
        .header("Accept", index_type)
        .send()
        .await
        .unwrap();

    assert_eq!(response.status(), 200);
    let manifest_request = world
        .quay
        .requests()
        .into_iter()
        .find(|recorded| recorded.uri.path() == "/v2/org/app/manifests/latest")
        .expect("manifest request");
    let accept: Vec<_> = manifest_request
        .headers
        .get_all("accept")
        .iter()
        .map(|value| value.to_str().unwrap())
        .collect();
    assert_eq!(accept, [MANIFEST_TYPE, index_type]);
}

#[tokio::test]
async fn internal_token_requests_do_not_ask_for_compression() {
    let world = World::start(
        &[("MODE", "route")],
        Mocks {
            hub: canned(200, &[], MANIFEST),
            auth: token_router("hub-token"),
            quay: quay_registry(),
            ..Mocks::default()
        },
    )
    .await;

    for (path, host) in [
        ("/v2/nginx/manifests/latest", "docker.example.com"),
        ("/v2/org/app/manifests/latest", "quay.example.com"),
    ] {
        let response = world
            .proxy
            .get(path)
            .header("Host", host)
            .header("Accept-Encoding", "gzip")
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200, "{path}");
    }

    assert_eq!(world.auth.last().header("accept-encoding"), None);
    assert_eq!(world.hub.last().header("accept-encoding"), Some("gzip"));
    for recorded in world.quay.requests() {
        let expected = recorded
            .uri
            .path()
            .contains("/manifests/")
            .then_some("gzip");
        assert_eq!(
            recorded.header("accept-encoding"),
            expected,
            "{}",
            recorded.path_and_query()
        );
    }
}

#[tokio::test]
async fn non_canonical_paths_are_rejected_without_contacting_upstream() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let world = World::hub_only(canned(200, &[], "ok")).await;

    for path in [
        "/v2/library/nginx/manifests/../../../../v2/_catalog",
        "/v2/library/nginx/manifests/%2e%2e/x",
        "/v2/foo\\bar/manifests/latest",
    ] {
        let mut stream = tokio::net::TcpStream::connect(world.proxy.addr)
            .await
            .unwrap();
        let request =
            format!("GET {path} HTTP/1.1\r\nHost: mirror.test\r\nConnection: close\r\n\r\n");
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut raw = String::new();
        stream.read_to_string(&mut raw).await.unwrap();
        assert!(raw.starts_with("HTTP/1.1 400"), "{path}: {raw}");
        assert!(raw.contains(r#""code":"UNSUPPORTED""#), "{path}: {raw}");
    }
    assert_eq!(world.upstream_request_count(), 0);
}
