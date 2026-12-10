mod common;
#[path = "upstream_auth/tls.rs"]
mod tls;

use std::{
    fs::{self, OpenOptions},
    net::{Ipv4Addr, SocketAddr},
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use axum::{
    Json, Router,
    extract::Request,
    http::{HeaderMap, HeaderValue, Method, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Redirect},
    routing::get,
};
use common::{Recorded, TestProxy, spawn_mock};
use registry_proxy::{AppState, Config, router};
use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use serde_json::{Value, json};
use tls::TlsListener;
use tokio::net::TcpListener;

const REGISTRY: &str = "registry.test";
const MIRROR: &str = "mirror.test";
const ISSUER: &str = "tokens.test";
const MANIFEST: &str = "/v2/team/image/manifests/latest";
const BASIC: &str = "Basic YWxpY2U6c2VjcmV0";
const MIRROR_BASIC: &str = "Basic Ym9iOnNlY3JldA==";
const BEARER: &str = "Bearer issued-token";
const BASIC_CHALLENGE: &str = r#"Basic realm="Registry""#;

#[tokio::test]
async fn basic_credentials_are_sent_only_after_challenge_to_the_selected_registry() {
    let registry = serve_tls(REGISTRY, |_| basic_registry(BASIC)).await;
    let mirror = serve_tls(MIRROR, |_| basic_registry(MIRROR_BASIC)).await;
    let mut auth = credentials(&registry.authority, &[]);
    auth[&mirror.authority] = json!({"username": "bob", "password": "secret"});
    let proxy = spawn_proxy(&registry.authority, Some(&mirror.authority), &auth).await;

    assert_pull(&proxy, MANIFEST, StatusCode::OK).await;
    assert_pull(
        &proxy,
        &format!("{MANIFEST}?ns={}", mirror.authority),
        StatusCode::OK,
    )
    .await;

    for (mock, auth) in [(&registry, BASIC), (&mirror, MIRROR_BASIC)] {
        mock.assert_requests(&[("/v2/", None), (MANIFEST, None), (MANIFEST, Some(auth))]);
    }
}

#[tokio::test]
async fn trusted_bearer_service_receives_basic_through_its_same_origin_redirect() {
    let issuer = serve_tls(ISSUER, |_| {
        Router::new()
            .route("/token", get(|| async { Redirect::temporary("/issued") }))
            .route(
                "/issued",
                get(|| async { Json(json!({"token": "issued-token"})) }),
            )
    })
    .await;
    let origin = format!("https://{}", issuer.authority);
    let registry = serve_tls(REGISTRY, |_| bearer_registry(&format!("{origin}/token"))).await;
    let auth = credentials(&registry.authority, &[origin]);
    let proxy = spawn_proxy(&registry.authority, None, &auth).await;

    assert_pull(&proxy, MANIFEST, StatusCode::OK).await;
    assert_pull(&proxy, MANIFEST, StatusCode::OK).await;

    registry.assert_requests(&[
        ("/v2/", None),
        (MANIFEST, Some(BEARER)),
        (MANIFEST, Some(BEARER)),
    ]);
    issuer.assert_requests(&[("/token", Some(BASIC)), ("/issued", Some(BASIC))]);
}

#[tokio::test]
async fn untrusted_and_plain_http_realms_are_rejected_before_contact() {
    // A different HTTPS port on the registry hostname is a different origin.
    let untrusted = serve_tls(REGISTRY, |_| {
        Router::new().fallback(|| async { StatusCode::OK })
    })
    .await;
    let (http_addr, http_requests) =
        spawn_mock(Router::new().fallback(|| async { StatusCode::OK })).await;
    let downgraded = format!("{REGISTRY}:{}", http_addr.port());

    for (realm, trusted_realms) in [
        (format!("https://{}/token", untrusted.authority), vec![]),
        (
            format!("http://{downgraded}/token"),
            vec![format!("https://{downgraded}")],
        ),
    ] {
        let registry = serve_tls(REGISTRY, |_| bearer_registry(&realm)).await;
        let auth = credentials(&registry.authority, &trusted_realms);
        let proxy = spawn_proxy(&registry.authority, None, &auth).await;

        assert_pull(&proxy, MANIFEST, StatusCode::FORBIDDEN).await;

        registry.assert_requests(&[("/v2/", None)]);
    }
    untrusted.assert_requests(&[]);
    assert_eq!(http_requests.count(), 0);
}

#[tokio::test]
async fn bearer_redirect_cannot_leave_its_origin_even_for_a_trusted_destination() {
    let destination = serve_tls(ISSUER, |_| {
        Router::new().route(
            "/token",
            get(|| async { Json(json!({"token": "issued-token"})) }),
        )
    })
    .await;
    let destination_origin = format!("https://{}", destination.authority);
    let registry = serve_tls(REGISTRY, |origin| {
        let target = format!("{destination_origin}/token");
        bearer_registry(&format!("{origin}/token")).route(
            "/token",
            get(move || async move { Redirect::temporary(&target) }),
        )
    })
    .await;
    let auth = credentials(&registry.authority, &[destination_origin]);
    let proxy = spawn_proxy(&registry.authority, None, &auth).await;

    assert_pull(&proxy, MANIFEST, StatusCode::BAD_GATEWAY).await;

    registry.assert_requests(&[("/v2/", None), ("/token", Some(BASIC))]);
    destination.assert_requests(&[]);
}

#[tokio::test]
async fn token_credential_rejection_is_forbidden_and_service_failure_is_bad_gateway() {
    for (token_status, proxy_status) in [
        (StatusCode::UNAUTHORIZED, StatusCode::FORBIDDEN),
        (StatusCode::FORBIDDEN, StatusCode::FORBIDDEN),
        (StatusCode::SERVICE_UNAVAILABLE, StatusCode::BAD_GATEWAY),
    ] {
        let registry = serve_tls(REGISTRY, |origin| {
            bearer_registry(&format!("{origin}/token"))
                .route("/token", get(move || async move { token_status }))
        })
        .await;
        let auth = credentials(&registry.authority, &[]);
        let proxy = spawn_proxy(&registry.authority, None, &auth).await;

        assert_pull(&proxy, MANIFEST, proxy_status).await;

        registry.assert_requests(&[("/v2/", None), ("/token", Some(BASIC))]);
    }

    let failing_listener = bind().await;
    let origin = format!(
        "https://{ISSUER}:{}",
        failing_listener.local_addr().unwrap().port()
    );
    // Close the connection during the handshake to exercise the transport error path.
    let disconnected = tokio::spawn(async move {
        drop(failing_listener.accept().await.unwrap());
    });
    let registry = serve_tls(REGISTRY, |_| bearer_registry(&format!("{origin}/token"))).await;
    let auth = credentials(&registry.authority, &[origin]);
    let proxy = spawn_proxy(&registry.authority, None, &auth).await;

    assert_pull(&proxy, MANIFEST, StatusCode::BAD_GATEWAY).await;

    assert!(
        disconnected.is_finished(),
        "the proxy never reached the token listener"
    );
    disconnected.await.unwrap();
    registry.assert_requests(&[("/v2/", None)]);
}

fn basic_registry(authorization: &'static str) -> Router {
    registry_manifest(BASIC_CHALLENGE, authorization)
        .route("/v2/", get(|| async { StatusCode::OK }))
}

fn bearer_registry(realm: &str) -> Router {
    let challenge = format!(r#"Bearer realm="{realm}",service="test-registry""#);
    let probe = HeaderValue::from_str(&challenge).unwrap();
    registry_manifest(&challenge, BEARER).route(
        "/v2/",
        get(move || async move {
            (
                StatusCode::UNAUTHORIZED,
                [(header::WWW_AUTHENTICATE, probe)],
            )
        }),
    )
}

fn registry_manifest(challenge: &str, authorization: &'static str) -> Router {
    let challenge = HeaderValue::from_str(challenge).unwrap();
    Router::new().route(
        MANIFEST,
        get(move |headers: HeaderMap| async move {
            if headers
                .get(header::AUTHORIZATION)
                .is_some_and(|value| value == authorization)
            {
                return StatusCode::OK.into_response();
            }
            (
                StatusCode::UNAUTHORIZED,
                [(header::WWW_AUTHENTICATE, challenge)],
            )
                .into_response()
        }),
    )
}

struct Mock {
    authority: String,
    requests: Arc<Mutex<Vec<Recorded>>>,
}

impl Mock {
    fn assert_requests(&self, expected: &[(&str, Option<&str>)]) {
        let requests = self.requests.lock().unwrap();
        let observed: Vec<_> = requests
            .iter()
            .map(|req| {
                assert_eq!(req.method, Method::GET);
                assert_eq!(req.header("proxy-authorization"), None);
                assert_eq!(req.header("cookie"), None);
                (req.uri.path(), req.header("authorization"))
            })
            .collect();
        assert_eq!(observed, expected, "requests at {}", self.authority);
    }
}

async fn bind() -> TcpListener {
    TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap()
}

async fn serve_tls(host: &str, app: impl FnOnce(&str) -> Router) -> Mock {
    let listener = bind().await;
    let authority = format!("{host}:{}", listener.local_addr().unwrap().port());
    let requests = Arc::new(Mutex::new(Vec::new()));
    let sink = requests.clone();
    let app = app(&format!("https://{authority}")).layer(middleware::from_fn(
        move |request: Request, next: Next| {
            let sink = sink.clone();
            async move {
                sink.lock().unwrap().push(Recorded {
                    method: request.method().clone(),
                    uri: request.uri().clone(),
                    headers: request.headers().clone(),
                });
                next.run(request).await
            }
        },
    ));
    tokio::spawn(async move { axum::serve(TlsListener::new(listener), app).await.unwrap() });
    Mock {
        authority,
        requests,
    }
}

fn credentials(upstream: &str, trusted_realms: &[String]) -> Value {
    let mut entry = json!({"username": "alice", "password": "secret"});
    if !trusted_realms.is_empty() {
        entry["trustedrealms"] = json!(trusted_realms);
    }
    json!({(upstream): entry})
}

struct AuthFile(PathBuf);

impl AuthFile {
    fn write(credentials: &Value) -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let path = std::env::temp_dir().join(format!(
            "registry-proxy-upstream-auth-{}-{}.json",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed),
        ));
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .unwrap();
        let auth_file = Self(path);
        serde_json::to_writer(file, credentials).unwrap();
        auth_file
    }
}

impl Drop for AuthFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

struct LoopbackDns;

impl Resolve for LoopbackDns {
    fn resolve(&self, name: Name) -> Resolving {
        let allowed = matches!(name.as_str(), REGISTRY | MIRROR | ISSUER);
        Box::pin(async move {
            if !allowed {
                return Err("unexpected hostname in loopback test".into());
            }
            let address = SocketAddr::from((Ipv4Addr::LOCALHOST, 0));
            Ok(Box::new(std::iter::once(address)) as Addrs)
        })
    }
}

async fn spawn_proxy(upstream: &str, mirror: Option<&str>, credentials: &Value) -> TestProxy {
    let auth_file = AuthFile::write(credentials);
    let config = Config::from_lookup(|name| match name {
        "UPSTREAM" => Some(upstream.to_owned()),
        "UPSTREAM_AUTH_FILE" => Some(auth_file.0.to_str().unwrap().to_owned()),
        "ROUTES" => mirror.map(|authority| json!({"mirror": authority}).to_string()),
        "AUTH_MODE" => Some("basic".to_owned()),
        "AUTH_USER" => Some("puller".to_owned()),
        "AUTH_PASS" => Some("client-password".to_owned()),
        _ => None,
    })
    .unwrap();
    assert!(
        config.has_upstream_auth(),
        "fixture credentials did not load"
    );
    let ca = reqwest::Certificate::from_pem(tls::TEST_CA).unwrap();
    let state = AppState::with_client_options(config, |builder| {
        builder
            .tls_certs_only([ca.clone()])
            .dns_resolver(Arc::new(LoopbackDns))
    })
    .unwrap();
    let listener = bind().await;
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, router(state)).await.unwrap() });
    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap();
    TestProxy {
        addr,
        url: format!("http://{addr}"),
        client,
    }
}

async fn assert_pull(proxy: &TestProxy, path: &str, expected: StatusCode) {
    let response: reqwest::Response = proxy
        .get(path)
        .basic_auth("puller", Some("client-password"))
        .header(
            header::PROXY_AUTHORIZATION,
            "Basic client-proxy-credentials",
        )
        .header(header::COOKIE, "session=client-session")
        .send()
        .await
        .unwrap();
    assert_eq!(
        response.status(),
        expected,
        "{path}: {}",
        response.text().await.unwrap()
    );
}
