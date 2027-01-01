#[path = "cache/bridge.rs"]
mod bridge;
mod common;
#[path = "cache/manifest.rs"]
mod manifest;
#[path = "cache/requests.rs"]
mod requests;
#[path = "upstream_auth/tls.rs"]
mod tls;

use std::{
    fmt::Write as _,
    fs,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant, SystemTime},
};

use axum::{
    Router,
    body::{Body, Bytes},
    extract::Request,
    middleware::{self, Next},
    response::Response,
};
use common::{Recorder, TestProxy, spawn_mock, spawn_proxy, test_config};
use futures_util::StreamExt;
use registry_proxy::AppState;
use tokio::sync::{Barrier, watch};

const HUB_HOST: &str = "registry-1.docker.io";
const AUTH_URL: &str = "http://auth.docker.io";
const OCTET_STREAM: &str = "application/octet-stream";
const MANIFEST: &str = "application/vnd.oci.image.manifest.v1+json";
const INDEX: &str = "application/vnd.oci.image.index.v1+json";
const TAG_PATH: &str = "/v2/nginx/manifests/latest";
const IMAGE: &[u8] = br#"{
  "schemaVersion": 2, "mediaType": "application/vnd.oci.image.manifest.v1+json",
  "config": {"mediaType":"application/vnd.oci.image.config.v1+json","size":2,
             "digest":"sha256:44136fa355b3678a1146ad16f7e8649e94fb4fc21fe77e8310c060f61caaff8a"},
  "layers": []
}
"#;
const HOUR: Duration = Duration::from_secs(3600);
const MINUTE: Duration = Duration::from_secs(60);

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

fn token_router() -> Router {
    mock_router(|_| {
        reply(
            200,
            &[("content-type", "application/json")],
            r#"{"token":"t"}"#,
        )
    })
}

/// Serves `body` with status 200 for the Docker Hub upstream path of `hex`, 404 otherwise.
fn blob_router(hex: &str, body: Vec<u8>) -> Router {
    let path = upstream_blob_path(hex);
    mock_router(move |req| {
        if req.uri().path() != path {
            return reply(404, &[], "");
        }
        reply(
            200,
            &[
                ("content-type", OCTET_STREAM),
                ("content-length", &body.len().to_string()),
            ],
            body.clone(),
        )
    })
}

/// Serves `body` with status 200, sleeping `delay` before each `chunk`-sized piece.
fn slow_blob_router(body: Vec<u8>, chunk: usize, delay: Duration) -> Router {
    let body = Bytes::from(body);
    Router::new().fallback(move || {
        let body = body.clone();
        async move {
            let length = body.len();
            let pieces: Vec<Bytes> = (0..length)
                .step_by(chunk)
                .map(|start| body.slice(start..(start + chunk).min(length)))
                .collect();
            let stream = futures_util::stream::iter(pieces).then(move |piece| async move {
                tokio::time::sleep(delay).await;
                Ok::<_, std::io::Error>(piece)
            });
            reply(
                200,
                &[
                    ("content-type", OCTET_STREAM),
                    ("content-length", &length.to_string()),
                ],
                Body::from_stream(stream),
            )
        }
    })
}

fn gated_blob_response(
    body: Bytes,
    length: usize,
    head: usize,
    mut gate: watch::Receiver<bool>,
) -> Response {
    let first = body.slice(..head);
    let stream = futures_util::stream::once(async move { Ok::<_, std::io::Error>(first) }).chain(
        futures_util::stream::once(async move {
            gate.wait_for(|open| *open).await.unwrap();
            Ok(body.slice(head..))
        }),
    );
    reply(
        200,
        &[
            ("content-type", OCTET_STREAM),
            ("content-length", &length.to_string()),
        ],
        Body::from_stream(stream),
    )
}

fn gated_blob_router(body: Vec<u8>, head: usize, gate: watch::Receiver<bool>) -> Router {
    let body = Bytes::from(body);
    mock_router(move |_| gated_blob_response(body.clone(), body.len(), head, gate.clone()))
}

/// Holds every response of `router` until `gate` opens.
fn gated(router: Router, gate: watch::Receiver<bool>) -> Router {
    router.layer(middleware::from_fn(move |req: Request, next: Next| {
        let mut gate = gate.clone();
        async move {
            let _ = gate.wait_for(|open| *open).await;
            next.run(req).await
        }
    }))
}

struct CacheDir(PathBuf);

impl CacheDir {
    fn new(name: &str) -> CacheDir {
        let path = std::env::temp_dir().join(format!(
            "registry-proxy-cache-test-{}-{name}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&path);
        let _ = fs::remove_file(&path);
        fs::create_dir_all(&path).unwrap();
        CacheDir(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }

    fn env(&self) -> &str {
        self.0.to_str().unwrap()
    }

    fn blob(&self, hex: &str) -> PathBuf {
        self.0.join("sha256").join(hex)
    }

    fn manifest(&self, hex: &str) -> PathBuf {
        self.0.join("manifests/sha256").join(hex)
    }

    fn put_manifest(&self, content_type: &str, body: &[u8], age: Duration) -> PathBuf {
        let path = self.manifest(&sha256_hex(body));
        write_aged(&path, &manifest_file(content_type, body), age);
        path
    }

    /// Writes `content` to `sha256/<hex>` with an mtime of `age` ago.
    fn put_blob(&self, hex: &str, content: &[u8], age: Duration) -> PathBuf {
        let path = self.blob(hex);
        write_aged(&path, content, age);
        path
    }

    fn tmp_is_empty(&self) -> bool {
        fs::read_dir(self.0.join("tmp")).map_or(true, |mut entries| entries.next().is_none())
    }
}

impl Drop for CacheDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn write_aged(path: &Path, content: &[u8], age: Duration) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, content).unwrap();
    fs::File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(SystemTime::now() - age)
        .unwrap();
}

fn mtime(path: &Path) -> SystemTime {
    fs::metadata(path).unwrap().modified().unwrap()
}

struct World {
    proxy: TestProxy,
    hub: Recorder,
    auth: Recorder,
}

impl World {
    async fn start(dir: &CacheDir, vars: &[(&str, &str)], hub: Router) -> World {
        Self::start_with_auth(dir, vars, hub, token_router()).await
    }

    async fn start_with_auth(
        dir: &CacheDir,
        vars: &[(&str, &str)],
        hub: Router,
        auth: Router,
    ) -> World {
        let (hub_addr, hub) = spawn_mock(hub).await;
        let (auth_addr, auth) = spawn_mock(auth).await;
        let mut all_vars = vec![("CACHE_DIR", dir.env()), ("AUTH_URL", AUTH_URL)];
        all_vars.extend_from_slice(vars);
        let proxy = spawn_proxy(
            test_config(&all_vars),
            &[(HUB_HOST, hub_addr), ("auth.docker.io", auth_addr)],
        )
        .await;
        World { proxy, hub, auth }
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    let mut hex = String::with_capacity(64);
    for byte in ring::digest::digest(&ring::digest::SHA256, bytes).as_ref() {
        write!(hex, "{byte:02x}").unwrap();
    }
    hex
}

/// A valid-looking 64-character lowercase hex name, e.g. `fake_hex(0x0a)` is `0a0a…0a`.
fn fake_hex(byte: u8) -> String {
    format!("{byte:02x}").repeat(32)
}

fn blob_path(hex: &str) -> String {
    format!("/v2/nginx/blobs/sha256:{hex}")
}

fn upstream_blob_path(hex: &str) -> String {
    format!("/v2/library/nginx/blobs/sha256:{hex}")
}

fn manifest_path(hex: &str) -> String {
    format!("/v2/nginx/manifests/sha256:{hex}")
}

fn manifest_file(content_type: &str, body: &[u8]) -> Vec<u8> {
    let metadata = serde_json::to_vec(&serde_json::json!({
        "content_type": content_type,
        "size_bytes": body.len(),
    }))
    .unwrap();
    let mut file = b"RPMF\x01".to_vec();
    file.extend_from_slice(&u32::try_from(metadata.len()).unwrap().to_be_bytes());
    file.extend_from_slice(&metadata);
    file.extend_from_slice(body);
    file
}

fn manifest_reply(content_type: &str, body: &'static [u8]) -> Response {
    let digest = format!("sha256:{}", sha256_hex(body));
    reply(
        200,
        &[
            ("content-type", content_type),
            ("docker-content-digest", &digest),
        ],
        body,
    )
}

fn patterned_bytes(length: usize) -> Vec<u8> {
    (0..length)
        .map(|index| u8::try_from(index % 251).unwrap())
        .collect()
}

fn header<'a>(response: &'a reqwest::Response, name: &str) -> Option<&'a str> {
    response
        .headers()
        .get(name)
        .and_then(|value| value.to_str().ok())
}

fn assert_blob_headers(response: &reqwest::Response, hex: &str, length: usize) {
    assert_object_headers(response, hex, length, OCTET_STREAM);
}

fn assert_object_headers(
    response: &reqwest::Response,
    hex: &str,
    length: usize,
    content_type: &str,
) {
    let digest = format!("sha256:{hex}");
    assert_eq!(
        header(response, "content-length"),
        Some(length.to_string().as_str())
    );
    assert_eq!(header(response, "content-type"), Some(content_type));
    assert_eq!(
        header(response, "docker-content-digest"),
        Some(digest.as_str())
    );
    assert_eq!(
        header(response, "etag"),
        Some(format!("\"{digest}\"").as_str())
    );
    assert_eq!(header(response, "access-control-allow-origin"), Some("*"));
}

async fn eventually(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

async fn get_full(request: reqwest::RequestBuilder) -> (u16, Option<String>, Bytes) {
    let response = request.send().await.unwrap();
    let status = response.status().as_u16();
    let length = header(&response, "content-length").map(str::to_string);
    (status, length, response.bytes().await.unwrap())
}

#[tokio::test]
async fn get_hit_is_served_from_disk_without_upstream_requests() {
    let dir = CacheDir::new("get-hit");
    let blob = patterned_bytes(5000);
    let hex = sha256_hex(&blob);
    dir.put_blob(&hex, &blob, Duration::ZERO);
    let world = World::start(&dir, &[], blob_router(&hex, b"upstream".to_vec())).await;

    for path in [
        blob_path(&hex),
        format!("/v2/myorg/tools/blobs/sha256:{hex}"),
    ] {
        let response = world.proxy.get(&path).send().await.unwrap();
        assert_eq!(response.status(), 200, "{path}");
        assert_blob_headers(&response, &hex, blob.len());
        assert_eq!(response.bytes().await.unwrap().as_ref(), blob.as_slice());
    }

    assert_eq!(world.hub.count(), 0);
    assert_eq!(world.auth.count(), 0);
}

#[tokio::test]
async fn head_hit_returns_blob_headers_with_empty_body() {
    let dir = CacheDir::new("head-hit");
    let blob = patterned_bytes(3210);
    let hex = sha256_hex(&blob);
    dir.put_blob(&hex, &blob, Duration::ZERO);
    let world = World::start(&dir, &[], blob_router(&hex, blob.clone())).await;

    let response = world
        .proxy
        .request(reqwest::Method::HEAD, &blob_path(&hex))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    assert_blob_headers(&response, &hex, blob.len());
    assert!(response.bytes().await.unwrap().is_empty());

    assert_eq!(world.hub.count(), 0);
    assert_eq!(world.auth.count(), 0);
}

#[tokio::test]
async fn get_miss_streams_upstream_body_and_publishes_verified_blob() {
    let dir = CacheDir::new("get-miss");
    let blob = patterned_bytes(70_000);
    let hex = sha256_hex(&blob);
    let world = World::start(&dir, &[], blob_router(&hex, blob.clone())).await;

    let response = world.proxy.get(&blob_path(&hex)).send().await.unwrap();
    assert_eq!(response.status(), 200);
    assert_blob_headers(&response, &hex, blob.len());
    assert_eq!(response.bytes().await.unwrap().as_ref(), blob.as_slice());

    assert_eq!(world.hub.count(), 1);
    assert_eq!(world.hub.last().uri.path(), upstream_blob_path(&hex));
    assert_eq!(world.auth.count(), 1);

    let cached = dir.blob(&hex);
    eventually("blob to be published", || cached.is_file()).await;
    assert_eq!(fs::read(&cached).unwrap(), blob);
    eventually("tmp to be empty", || dir.tmp_is_empty()).await;

    let response = world.proxy.get(&blob_path(&hex)).send().await.unwrap();
    assert_eq!(response.status(), 200);
    assert_blob_headers(&response, &hex, blob.len());
    assert_eq!(response.bytes().await.unwrap().as_ref(), blob.as_slice());
    assert_eq!(world.hub.count(), 1);
    assert_eq!(world.auth.count(), 1);
}

#[tokio::test]
async fn head_miss_is_passed_through_and_not_cached() {
    let dir = CacheDir::new("head-miss");
    let blob = patterned_bytes(4096);
    let hex = sha256_hex(&blob);
    let world = World::start(&dir, &[], blob_router(&hex, blob.clone())).await;

    for expected_count in 1..=2 {
        let response = world
            .proxy
            .request(reqwest::Method::HEAD, &blob_path(&hex))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        assert_eq!(
            header(&response, "content-length"),
            Some(blob.len().to_string().as_str())
        );
        assert!(response.bytes().await.unwrap().is_empty());

        assert_eq!(world.hub.count(), expected_count);
        let upstream = world.hub.last();
        assert_eq!(upstream.method, reqwest::Method::HEAD);
        assert_eq!(upstream.uri.path(), upstream_blob_path(&hex));
        assert!(!dir.blob(&hex).exists());
    }
}

#[tokio::test]
async fn range_request_miss_is_not_cached() {
    let dir = CacheDir::new("range-miss");
    let blob = patterned_bytes(6000);
    let hex = sha256_hex(&blob);
    let world = World::start(&dir, &[], blob_router(&hex, blob.clone())).await;

    let response = world
        .proxy
        .get(&blob_path(&hex))
        .header("Range", "bytes=0-")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(response.bytes().await.unwrap().as_ref(), blob.as_slice());
    assert_eq!(world.hub.count(), 1);
    assert_eq!(world.hub.last().header("range"), Some("bytes=0-"));
    assert_eq!(world.hub.last().uri.path(), upstream_blob_path(&hex));
    eventually("tmp to be empty", || dir.tmp_is_empty()).await;
    assert!(!dir.blob(&hex).exists());

    let response = world.proxy.get(&blob_path(&hex)).send().await.unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(response.bytes().await.unwrap().as_ref(), blob.as_slice());
    assert_eq!(world.hub.count(), 2);
}

#[tokio::test]
async fn non_canonical_blob_paths_do_not_use_the_cache() {
    let dir = CacheDir::new("non-canonical");
    let hex = fake_hex(0x5a);
    let cached = dir.put_blob(&hex, b"cached", Duration::ZERO);
    let upper = hex.to_uppercase();
    let world = World::start(&dir, &[], mock_router(|_| reply(200, &[], "upstream"))).await;

    for (path, upstream_path) in [
        (
            format!("/v2/nginx/blobs/sha256:{upper}"),
            format!("/v2/library/nginx/blobs/sha256:{upper}"),
        ),
        (
            format!("/v2/nginx/manifests/sha256:{hex}"),
            format!("/v2/library/nginx/manifests/sha256:{hex}"),
        ),
    ] {
        let before = world.hub.count();
        let response = world.proxy.get(&path).send().await.unwrap();
        assert_eq!(response.status(), 200, "{path}");
        assert_eq!(response.text().await.unwrap(), "upstream", "{path}");
        assert_eq!(world.hub.count(), before + 1, "{path}");
        assert_eq!(world.hub.last().uri.path(), upstream_path);
    }
    assert_eq!(fs::read(&cached).unwrap(), b"cached");
    assert!(!dir.manifest(&hex).exists());
}

async fn assert_fill_and_hit(world: &World, dir: &CacheDir, blob: &[u8]) {
    let hex = sha256_hex(blob);
    let path = blob_path(&hex);
    let before = world.hub.count();
    for _ in 0..2 {
        let response = world.proxy.get(&path).send().await.unwrap();
        assert_eq!(response.status(), 200);
        assert_blob_headers(&response, &hex, blob.len());
        assert_eq!(response.bytes().await.unwrap().as_ref(), blob);
        assert_eq!(world.hub.count(), before + 1);
        eventually("verified blob to be published", || dir.blob(&hex).is_file()).await;
    }
    assert_eq!(fs::read(dir.blob(&hex)).unwrap(), blob);
    eventually("temporary file cleanup", || dir.tmp_is_empty()).await;
}

async fn assert_interrupted(mut response: reqwest::Response, mut received: usize, length: usize) {
    loop {
        match response.chunk().await {
            Ok(Some(chunk)) => {
                received += chunk.len();
                assert!(received < length, "delivered the full unverified blob");
            }
            Ok(None) => panic!("clean EOF after {received} of {length} bytes"),
            Err(error) => {
                assert!(!error.is_timeout(), "timed out waiting for stream failure");
                assert!(received < length);
                return;
            }
        }
    }
}

async fn assert_failed_fill_recovers(name: &str, blob: Vec<u8>, invalid: Vec<u8>) {
    let dir = CacheDir::new(name);
    let hex = sha256_hex(&blob);
    let length = blob.len();
    let (open, gate) = watch::channel(false);
    let invalid = Bytes::from(invalid);
    let valid = Bytes::copy_from_slice(&blob);
    let served = AtomicUsize::new(0);
    let router = mock_router(move |_| {
        if served.fetch_add(1, Ordering::Relaxed) == 0 {
            gated_blob_response(invalid.clone(), length, 16 * 1024, gate.clone())
        } else {
            reply(200, &[("content-type", OCTET_STREAM)], valid.clone())
        }
    });
    let limit = length.to_string();
    let world = World::start(&dir, &[("CACHE_TEMP_MAX_SIZE", &limit)], router).await;

    let mut readers = Vec::new();
    for _ in 0..2 {
        let mut response = world.proxy.get(&blob_path(&hex)).send().await.unwrap();
        assert_eq!(response.status(), 200);
        assert_blob_headers(&response, &hex, length);
        let prefix = response.chunk().await.unwrap().expect("initial blob data");
        assert!(!prefix.is_empty());
        assert_eq!(prefix.as_ref(), &blob[..prefix.len()]);
        readers.push((response, prefix.len()));
    }
    assert_eq!(world.hub.count(), 1);
    open.send(true).unwrap();
    for (response, received) in readers {
        assert_interrupted(response, received, length).await;
    }
    eventually("failed fill cleanup", || dir.tmp_is_empty()).await;
    assert!(!dir.blob(&hex).exists());
    assert_eq!(world.hub.count(), 1);
    assert_fill_and_hit(&world, &dir, &blob).await;
}

#[tokio::test]
async fn digest_mismatch_interrupts_all_readers_and_allows_retry() {
    let blob = patterned_bytes(64 * 1024);
    let mut invalid = blob.clone();
    *invalid.last_mut().unwrap() ^= 1;
    assert_failed_fill_recovers("mismatch", blob, invalid).await;
}

#[tokio::test]
async fn truncated_upstream_body_fails_the_client_and_is_not_cached() {
    let blob = patterned_bytes(64 * 1024);
    let truncated = blob[..blob.len() / 2].to_vec();
    assert_failed_fill_recovers("truncated", blob, truncated).await;
}

#[tokio::test]
async fn empty_blob_with_wrong_digest_returns_bad_gateway_before_success_headers() {
    let dir = CacheDir::new("empty-mismatch");
    let hex = sha256_hex(b"nonempty");
    let world = World::start(&dir, &[], blob_router(&hex, Vec::new())).await;

    let response = world.proxy.get(&blob_path(&hex)).send().await.unwrap();
    assert_eq!(response.status(), 502);
    assert_eq!(world.hub.count(), 1);
    assert!(!dir.blob(&hex).exists());
    assert!(dir.tmp_is_empty());
}

#[tokio::test]
async fn verified_empty_blob_is_published_and_reused() {
    let dir = CacheDir::new("empty-verified");
    let world = World::start(&dir, &[], blob_router(&sha256_hex(b""), Vec::new())).await;
    assert_fill_and_hit(&world, &dir, b"").await;
}

async fn assert_passthrough(world: &World, dir: &CacheDir, blob: &[u8], length: Option<u64>) {
    let hex = sha256_hex(blob);
    let before = world.hub.count();
    let response = world.proxy.get(&blob_path(&hex)).send().await.unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(response.content_length(), length);
    assert_eq!(header(&response, "docker-content-digest"), None);
    assert_eq!(response.bytes().await.unwrap().as_ref(), blob);
    assert_eq!(world.hub.count(), before + 1);
    assert_eq!(world.hub.last().uri.path(), upstream_blob_path(&hex));
    assert!(!dir.blob(&hex).exists());
}

#[tokio::test]
async fn unknown_length_stream_is_passed_through_without_refetching_or_caching() {
    let dir = CacheDir::new("unknown-length");
    let blob = b"first chunk and last chunk";
    let router = mock_router(|_| {
        let parts = [
            Bytes::from_static(b"first chunk"),
            Bytes::from_static(b" and last chunk"),
        ];
        let stream = futures_util::stream::iter(parts.into_iter().map(Ok::<_, std::io::Error>));
        reply(
            200,
            &[("content-type", OCTET_STREAM)],
            Body::from_stream(stream),
        )
    });
    let world = World::start(&dir, &[], router).await;
    for _ in 0..2 {
        assert_passthrough(&world, &dir, blob, None).await;
        assert!(dir.tmp_is_empty());
    }
}

#[tokio::test]
async fn temp_size_and_free_space_limits_independently_bypass_the_cache() {
    let blob = patterned_bytes(1025);
    let hex = sha256_hex(&blob);
    for (setting, limit) in [
        ("CACHE_TEMP_MAX_SIZE", "1Ki"),
        ("CACHE_TEMP_MIN_FREE", "1048576Ti"),
    ] {
        let dir = CacheDir::new(setting);
        let world = World::start(&dir, &[(setting, limit)], blob_router(&hex, blob.clone())).await;
        for _ in 0..2 {
            assert_passthrough(&world, &dir, &blob, Some(blob.len() as u64)).await;
            assert!(dir.tmp_is_empty());
        }
    }
}

#[tokio::test]
async fn in_flight_download_reserves_its_full_length_until_publication() {
    let dir = CacheDir::new("temp-reservation");
    let first = patterned_bytes(64 * 1024);
    let second = patterned_bytes(32 * 1024);
    let first_hex = sha256_hex(&first);
    let first_path = upstream_blob_path(&first_hex);
    let second_path = upstream_blob_path(&sha256_hex(&second));
    let held = Bytes::copy_from_slice(&first);
    let other = Bytes::copy_from_slice(&second);
    let (open, gate) = watch::channel(false);
    let router = mock_router(move |req| {
        if req.uri().path() == first_path {
            gated_blob_response(held.clone(), held.len(), 16 * 1024, gate.clone())
        } else if req.uri().path() == second_path {
            reply(200, &[("content-type", OCTET_STREAM)], other.clone())
        } else {
            reply(404, &[], "")
        }
    });
    let world = World::start(&dir, &[("CACHE_TEMP_MAX_SIZE", "64Ki")], router).await;

    let mut reader = world
        .proxy
        .get(&blob_path(&first_hex))
        .send()
        .await
        .unwrap();
    assert_eq!(reader.status(), 200);
    assert_blob_headers(&reader, &first_hex, first.len());
    let mut received = reader.chunk().await.unwrap().unwrap().to_vec();
    assert!(!received.is_empty());
    assert_passthrough(&world, &dir, &second, Some(second.len() as u64)).await;
    assert_eq!(fs::read_dir(dir.path().join("tmp")).unwrap().count(), 1);
    open.send(true).unwrap();
    received.extend_from_slice(&reader.bytes().await.unwrap());
    assert_eq!(received, first);
    eventually("first fill to publish", || dir.blob(&first_hex).is_file()).await;
    assert_eq!(world.hub.count(), 2);
    assert_fill_and_hit(&world, &dir, &second).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn upstream_error_status_reaches_leader_and_follower() {
    let dir = CacheDir::new("upstream-404");
    let hex = fake_hex(0x44);
    let (open, gate) = watch::channel(false);
    let not_found = mock_router(|_| {
        reply(
            404,
            &[("content-type", "application/json")],
            r#"{"errors":[{"code":"BLOB_UNKNOWN","message":"blob unknown to registry"}]}"#,
        )
    });
    let world = World::start(&dir, &[], gated(not_found, gate)).await;

    let leader = tokio::spawn(get_full(world.proxy.get(&blob_path(&hex))));
    eventually("leader to reach upstream", || world.hub.count() == 1).await;
    let follower = tokio::spawn(get_full(world.proxy.get(&blob_path(&hex))));
    // A follower that skipped the fill would reach the (still closed) upstream as well.
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(world.hub.count(), 1);
    assert!(!follower.is_finished());
    open.send(true).unwrap();

    assert_eq!(leader.await.unwrap().0, 404);
    assert_eq!(follower.await.unwrap().0, 404);
    assert_eq!(world.hub.count(), 2);
    assert!(
        world
            .hub
            .requests()
            .iter()
            .all(|recorded| recorded.uri.path() == upstream_blob_path(&hex))
    );
    assert!(!dir.blob(&hex).exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_gets_during_slow_download_share_one_upstream_request() {
    let dir = CacheDir::new("concurrent-slow");
    let blob = patterned_bytes(256 * 1024);
    let hex = sha256_hex(&blob);
    let world = World::start(
        &dir,
        &[],
        slow_blob_router(blob.clone(), 16 * 1024, Duration::from_millis(50)),
    )
    .await;

    let first = world.proxy.get(&blob_path(&hex)).send().await.unwrap();
    assert_eq!(first.status(), 200);
    assert_blob_headers(&first, &hex, blob.len());
    let followers: Vec<_> = (0..3)
        .map(|_| tokio::spawn(get_full(world.proxy.get(&blob_path(&hex)))))
        .collect();

    assert_eq!(first.bytes().await.unwrap().as_ref(), blob.as_slice());
    for follower in followers {
        let (status, length, body) = follower.await.unwrap();
        assert_eq!(status, 200);
        assert_eq!(length, Some(blob.len().to_string()));
        assert_eq!(body.as_ref(), blob.as_slice());
    }
    assert_eq!(world.hub.count(), 1);

    let cached = dir.blob(&hex);
    eventually("blob to be published", || cached.is_file()).await;
    assert_eq!(fs::read(&cached).unwrap(), blob);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn simultaneous_misses_share_one_upstream_request() {
    const CLIENTS: usize = 100;
    let dir = CacheDir::new("concurrent-start");
    let blob = patterned_bytes(128 * 1024);
    let hex = sha256_hex(&blob);
    let (open, gate) = watch::channel(false);
    let world = World::start(&dir, &[], gated_blob_router(blob.clone(), 16 * 1024, gate)).await;

    let start = Arc::new(Barrier::new(CLIENTS));
    let clients: Vec<_> = (0..CLIENTS)
        .map(|_| {
            let start = start.clone();
            let request = world.proxy.get(&blob_path(&hex));
            tokio::spawn(async move {
                start.wait().await;
                request.send().await.unwrap()
            })
        })
        .collect();
    let mut responses = Vec::with_capacity(CLIENTS);
    for client in clients {
        let response = client.await.unwrap();
        assert_eq!(response.status(), 200);
        assert_blob_headers(&response, &hex, blob.len());
        responses.push(response);
    }
    assert_eq!(world.hub.count(), 1);
    open.send(true).unwrap();
    for response in responses {
        assert_eq!(response.bytes().await.unwrap().as_ref(), blob.as_slice());
    }
    assert_eq!(world.hub.count(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn first_client_disconnect_does_not_stop_shared_download() {
    let dir = CacheDir::new("disconnect");
    let blob = patterned_bytes(2 * 1024 * 1024);
    let hex = sha256_hex(&blob);
    let (open, gate) = watch::channel(false);
    let world = World::start(&dir, &[], gated_blob_router(blob.clone(), 64 * 1024, gate)).await;

    let mut first = world.proxy.get(&blob_path(&hex)).send().await.unwrap();
    assert_eq!(first.status(), 200);
    let piece = first.chunk().await.unwrap().expect("first body chunk");
    assert!(!piece.is_empty());
    // The upstream holds the rest of the body, so these headers can only come from the fill.
    let second = world.proxy.get(&blob_path(&hex)).send().await.unwrap();
    assert_eq!(second.status(), 200);
    assert_eq!(world.hub.count(), 1);
    drop(first);
    open.send(true).unwrap();

    assert_blob_headers(&second, &hex, blob.len());
    assert_eq!(second.bytes().await.unwrap().as_ref(), blob.as_slice());
    assert_eq!(world.hub.count(), 1);

    let cached = dir.blob(&hex);
    eventually("blob to be published", || cached.is_file()).await;
    assert_eq!(fs::read(&cached).unwrap(), blob);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn download_finishes_and_is_reused_after_every_client_disconnects() {
    let dir = CacheDir::new("all-disconnect");
    let blob = patterned_bytes(256 * 1024);
    let hex = sha256_hex(&blob);
    let (open, gate) = watch::channel(false);
    let world = World::start(&dir, &[], gated_blob_router(blob.clone(), 16 * 1024, gate)).await;

    let mut first = world.proxy.get(&blob_path(&hex)).send().await.unwrap();
    let mut second = world.proxy.get(&blob_path(&hex)).send().await.unwrap();
    for client in [&mut first, &mut second] {
        assert_eq!(client.status(), 200);
        assert!(client.chunk().await.unwrap().is_some());
    }
    assert_eq!(world.hub.count(), 1);
    assert!(!dir.tmp_is_empty());
    drop(first);
    drop(second);
    open.send(true).unwrap();

    eventually("publication without clients", || dir.blob(&hex).is_file()).await;
    assert_eq!(fs::read(dir.blob(&hex)).unwrap(), blob);
    assert!(dir.tmp_is_empty());
    let (status, _, body) = get_full(world.proxy.get(&blob_path(&hex))).await;
    assert_eq!(status, 200);
    assert_eq!(body.as_ref(), blob.as_slice());
    assert_eq!(world.hub.count(), 1);
}

#[tokio::test]
async fn unsupported_blob_queries_are_rejected_before_cache_or_upstream() {
    let dir = CacheDir::new("query");
    let cached_blob = patterned_bytes(3000);
    let cached_hex = sha256_hex(&cached_blob);
    dir.put_blob(&cached_hex, &cached_blob, Duration::ZERO);
    let upstream = b"upstream blob".to_vec();
    let upstream_hex = sha256_hex(&upstream);
    let world = World::start(&dir, &[], blob_router(&upstream_hex, upstream.clone())).await;

    let response = world
        .proxy
        .get(&format!("{}?ns=docker.io", blob_path(&cached_hex)))
        .send()
        .await
        .unwrap();
    assert_eq!(
        response.bytes().await.unwrap().as_ref(),
        cached_blob.as_slice()
    );
    assert_eq!(world.hub.count(), 0);

    for hex in [&cached_hex, &upstream_hex] {
        let response = world
            .proxy
            .get(&format!("{}?sig=abc", blob_path(hex)))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 400);
    }
    assert_eq!(world.hub.count(), 0);
    assert_eq!(world.auth.count(), 0);
    assert!(dir.tmp_is_empty());
    assert!(!dir.blob(&upstream_hex).exists());
}

#[tokio::test]
async fn temp_file_creation_failure_reuses_the_original_upstream_response() {
    let dir = CacheDir::new("temp-create-failure");
    let blob = patterned_bytes(8192);
    let hex = sha256_hex(&blob);
    let world = World::start(&dir, &[], blob_router(&hex, blob.clone())).await;
    let tmp = dir.path().join("tmp");
    fs::remove_dir(&tmp).unwrap();
    fs::write(&tmp, b"blocked").unwrap();

    assert_passthrough(&world, &dir, &blob, Some(blob.len() as u64)).await;
    assert_eq!(world.hub.last().method, reqwest::Method::GET);
    assert_eq!(world.auth.count(), 1);
    assert_eq!(fs::read(tmp).unwrap(), b"blocked");
}

#[tokio::test]
async fn cache_read_failure_after_headers_interrupts_the_stream_without_refetching() {
    let dir = CacheDir::new("cache-read-failure");
    let hex = fake_hex(0x65);
    let world = World::start(&dir, &[], blob_router(&hex, b"replacement".to_vec())).await;
    let length = 64 * 1024 * 1024;
    let file = fs::File::create(dir.blob(&hex)).unwrap();
    file.set_len(length as u64).unwrap();

    let mut response = world.proxy.get(&blob_path(&hex)).send().await.unwrap();
    assert_eq!(response.status(), 200);
    assert_blob_headers(&response, &hex, length);
    let first = response.chunk().await.unwrap().expect("cached prefix");
    assert!(!first.is_empty());
    file.set_len(0).unwrap();
    assert_interrupted(response, first.len(), length).await;
    assert_eq!(world.hub.count(), 0);
    assert_eq!(world.auth.count(), 0);
}

#[tokio::test]
async fn follower_bypass_uses_its_own_repository_token_and_request_headers() {
    let dir = CacheDir::new("bypass-credentials");
    let hex = fake_hex(0x66);
    let auth = mock_router(|req| {
        let query = req.uri().query().unwrap_or_default();
        let scope = form_urlencoded::parse(query.as_bytes())
            .find(|(name, _)| name == "scope")
            .map(|(_, value)| value);
        let body = match scope.as_deref() {
            Some("repository:library/nginx:pull") => r#"{"token":"nginx-token"}"#,
            Some("repository:other/tools:pull") => r#"{"token":"tools-token"}"#,
            _ => return reply(403, &[], ""),
        };
        reply(200, &[("content-type", "application/json")], body)
    });
    let (open, gate) = watch::channel(false);
    let hub = gated(mock_router(|_| reply(404, &[], "missing")), gate);
    let world = World::start_with_auth(&dir, &[], hub, auth).await;
    let request = |path: &str, client: &str| {
        world
            .proxy
            .get(path)
            .header("user-agent", client)
            .header("authorization", format!("Bearer {client}"))
            .header("proxy-authorization", format!("Basic {client}"))
            .header("cookie", format!("session={client}"))
    };
    let leader = tokio::spawn(get_full(request(&blob_path(&hex), "client-a")));
    eventually("leader to reach upstream", || world.hub.count() == 1).await;
    let other_path = format!("/v2/other/tools/blobs/sha256:{hex}");
    let mut follower = tokio::spawn(get_full(request(&other_path, "client-b")));
    assert!(
        tokio::time::timeout(Duration::from_millis(200), &mut follower)
            .await
            .is_err()
    );
    assert_eq!(world.hub.count(), 1);
    open.send(true).unwrap();
    assert_eq!(leader.await.unwrap().0, 404);
    assert_eq!(follower.await.unwrap().0, 404);

    let requests = world.hub.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].uri.path(), upstream_blob_path(&hex));
    assert_eq!(requests[1].uri.path(), other_path);
    for (recorded, client, token) in [
        (&requests[0], "client-a", "Bearer nginx-token"),
        (&requests[1], "client-b", "Bearer tools-token"),
    ] {
        assert_eq!(recorded.method, reqwest::Method::GET);
        assert_eq!(recorded.header("user-agent"), Some(client));
        assert_eq!(recorded.header("authorization"), Some(token));
        assert_eq!(recorded.headers.get_all("authorization").iter().count(), 1);
    }
    let exchanges = world.auth.requests();
    assert_eq!(exchanges.len(), 2);
    for exchange in &exchanges {
        assert_eq!(exchange.header("authorization"), None);
    }
    for recorded in requests.iter().chain(&exchanges) {
        assert_eq!(recorded.header("proxy-authorization"), None);
        assert_eq!(recorded.header("cookie"), None);
    }
    assert!(!dir.blob(&hex).exists());
    assert!(dir.tmp_is_empty());
}

#[tokio::test]
async fn directory_at_blob_path_is_passed_through() {
    let dir = CacheDir::new("blob-dir");
    let blob = patterned_bytes(2000);
    let hex = sha256_hex(&blob);
    fs::create_dir_all(dir.blob(&hex)).unwrap();
    let world = World::start(&dir, &[], blob_router(&hex, blob.clone())).await;

    let response = world
        .proxy
        .request(reqwest::Method::HEAD, &blob_path(&hex))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(world.hub.count(), 1);
    assert_eq!(world.hub.last().method, reqwest::Method::HEAD);

    let (status, _, body) = get_full(world.proxy.get(&blob_path(&hex))).await;
    assert_eq!(status, 200);
    assert_eq!(body.as_ref(), blob.as_slice());
    assert_eq!(world.hub.count(), 2);
    assert!(dir.blob(&hex).is_dir());
    assert!(dir.tmp_is_empty());
}

#[tokio::test]
async fn startup_clears_tmp_and_leaves_foreign_entries_alone() {
    let dir = CacheDir::new("startup");
    let leftovers = [
        dir.path().join("tmp").join("partial"),
        dir.path().join("tmp").join(fake_hex(0x09)),
    ];
    for leftover in &leftovers {
        write_aged(leftover, b"partial", Duration::ZERO);
    }
    let sha256 = dir.path().join("sha256");
    let foreign_files = [
        sha256.join("not-a-digest"),
        sha256.join("abc"),
        sha256.join("CD".repeat(32)),
    ];
    for foreign in &foreign_files {
        write_aged(foreign, b"foreign", 2 * HOUR);
    }
    let subdir_file = sha256.join(fake_hex(0x07)).join("inner");
    write_aged(&subdir_file, b"inner", 2 * HOUR);
    let expired = dir.put_blob(&fake_hex(0x01), b"expired", 2 * HOUR);
    let blob = patterned_bytes(1234);
    let hex = sha256_hex(&blob);
    dir.put_blob(&hex, &blob, Duration::ZERO);

    let world = World::start(&dir, &[("CACHE_TTL", "1h")], blob_router(&hex, Vec::new())).await;

    eventually("startup cleanup and GC", || {
        !expired.exists() && leftovers.iter().all(|leftover| !leftover.exists())
    })
    .await;
    for foreign in &foreign_files {
        assert_eq!(fs::read(foreign).unwrap(), b"foreign", "{foreign:?}");
    }
    assert!(sha256.join(fake_hex(0x07)).is_dir());
    assert_eq!(fs::read(&subdir_file).unwrap(), b"inner");

    let response = world.proxy.get(&blob_path(&hex)).send().await.unwrap();
    assert_eq!(response.status(), 200);
    assert_blob_headers(&response, &hex, blob.len());
    assert_eq!(response.bytes().await.unwrap().as_ref(), blob.as_slice());
    assert_eq!(world.hub.count(), 0);
}

#[tokio::test]
async fn cache_dir_pointing_to_a_regular_file_is_rejected() {
    let dir = CacheDir::new("regular-file");
    let file = dir.path().join("file");
    fs::write(&file, b"not a directory").unwrap();

    let config = test_config(&[("CACHE_DIR", file.to_str().unwrap())]);
    let result: Result<AppState, String> = AppState::new(config);
    let Err(message) = result else {
        panic!("AppState::new accepted a regular file as CACHE_DIR");
    };
    assert!(!message.is_empty());
    assert_eq!(fs::read(&file).unwrap(), b"not a directory");
}

#[tokio::test]
async fn gc_threshold_evicts_least_recently_used_blobs() {
    let dir = CacheDir::new("gc-threshold");
    let content = vec![0_u8; 1000];
    let oldest = dir.put_blob(&fake_hex(0x01), &content, 3 * HOUR);
    let middle = dir.put_blob(&fake_hex(0x02), &content, 2 * HOUR);
    let newest = dir.put_blob(&fake_hex(0x03), &content, HOUR);

    let _world = World::start(
        &dir,
        &[("CACHE_GC_THRESHOLD", "1000:2500")],
        blob_router(&fake_hex(0x03), Vec::new()),
    )
    .await;

    eventually("two oldest blobs to be evicted", || {
        !oldest.exists() && !middle.exists()
    })
    .await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(newest.is_file());
}

#[tokio::test]
async fn gc_ttl_deletes_only_expired_blobs() {
    let dir = CacheDir::new("gc-ttl");
    let expired = dir.put_blob(&fake_hex(0x01), b"old", 2 * HOUR);
    let recent = dir.put_blob(&fake_hex(0x02), b"recent", 10 * MINUTE);

    let _world = World::start(
        &dir,
        &[("CACHE_TTL", "1h")],
        blob_router(&fake_hex(0x02), Vec::new()),
    )
    .await;

    eventually("expired blob to be deleted", || !expired.exists()).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(fs::read(&recent).unwrap(), b"recent");
}

#[tokio::test]
async fn gc_runs_again_after_interval() {
    let dir = CacheDir::new("gc-interval");
    let first = dir.put_blob(&fake_hex(0x01), b"old", 2 * HOUR);

    let _world = World::start(
        &dir,
        &[("CACHE_TTL", "1h"), ("CACHE_GC_INTERVAL", "1s")],
        blob_router(&fake_hex(0x01), Vec::new()),
    )
    .await;

    eventually("startup GC", || !first.exists()).await;
    let second = dir.put_blob(&fake_hex(0x02), b"old", 2 * HOUR);
    eventually("periodic GC", || !second.exists()).await;
}

/// GETs a blob aged `fresh_age` and then one aged `stale_age`; only the stale one may be touched.
async fn assert_hit_refresh(
    name: &str,
    vars: &[(&str, &str)],
    stale_age: Duration,
    fresh_age: Duration,
) {
    let dir = CacheDir::new(name);
    let stale_hex = fake_hex(0x0e);
    let fresh_hex = fake_hex(0x0f);
    let stale = dir.put_blob(&stale_hex, b"stale", stale_age);
    let fresh = dir.put_blob(&fresh_hex, b"fresh", fresh_age);
    let fresh_before = mtime(&fresh);
    let world = World::start(&dir, vars, blob_router(&stale_hex, Vec::new())).await;

    let requested_at = SystemTime::now() - Duration::from_secs(2);
    for (hex, content) in [(&fresh_hex, "fresh"), (&stale_hex, "stale")] {
        let response = world.proxy.get(&blob_path(hex)).send().await.unwrap();
        assert_eq!(response.status(), 200);
        assert_eq!(response.text().await.unwrap(), content);
    }
    assert_eq!(world.hub.count(), 0);

    eventually("stale blob mtime to be refreshed", || {
        mtime(&stale) >= requested_at
    })
    .await;
    assert!(mtime(&stale) <= SystemTime::now() + Duration::from_secs(2));
    assert_eq!(mtime(&fresh), fresh_before);
}

#[tokio::test]
async fn hit_refreshes_mtime_after_one_hour_without_ttl() {
    assert_hit_refresh("refresh-default", &[], 2 * HOUR, 30 * MINUTE).await;
}

#[tokio::test]
async fn hit_refresh_throttle_is_a_tenth_of_ttl() {
    assert_hit_refresh(
        "refresh-ttl",
        &[("CACHE_TTL", "1h")],
        10 * MINUTE,
        3 * MINUTE,
    )
    .await;
}
