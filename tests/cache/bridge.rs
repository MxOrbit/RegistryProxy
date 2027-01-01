use super::*;
use futures_util::stream;
use serde_json::json;
use tokio::{net::TcpListener, sync::Notify};

async fn peer(app: Router) -> std::net::SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(tls::TlsListener::new(listener), app)
            .await
            .unwrap();
    });
    addr
}

#[derive(Clone, Copy, Debug)]
enum Case {
    Interrupted,
    Slow,
    WrongOffset,
    IgnoredRange,
    StalledBackup,
    ConflictingDigest,
}

async fn pull(case: Case) {
    let dir = CacheDir::new(&format!("bridge-{case:?}"));
    let data = Bytes::from((0..400_000).map(|i| (i % 251) as u8).collect::<Vec<_>>());
    let digest = sha256_hex(&data);
    let release = Arc::new(Notify::new());
    let backup_calls = Arc::new(AtomicUsize::new(0));
    let primary = peer(mock_router({
        let data = data.clone();
        let release = release.clone();
        move |req| {
            assert!(!req.headers().contains_key("range"));
            let first = data.slice(..8192);
            let rest = data.slice(8192..);
            let release = release.clone();
            let stream = stream::once(async move { Ok(first) }).chain(stream::once(async move {
                if matches!(case, Case::Interrupted) {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    return Err(std::io::Error::other("upstream disconnected"));
                }
                release.notified().await;
                Ok(rest)
            }));
            reply(
                200,
                &[
                    ("x-registryproxy-result", "origin"),
                    ("content-length", "400000"),
                ],
                Body::from_stream(stream),
            )
        }
    }))
    .await;
    let backup = peer(mock_router({
        let data = data.clone();
        let calls = backup_calls.clone();
        move |req| {
            calls.fetch_add(1, Ordering::Relaxed);
            assert_eq!(req.headers()["range"], "bytes=8192-");
            assert_eq!(req.headers()["x-registryproxy-bridge"], "1");
            assert_eq!(req.uri().query(), Some("ns=registry-1.docker.io"));
            let origin = ("x-registryproxy-result", "origin");
            match case {
                Case::IgnoredRange => {
                    release.notify_one();
                    reply(200, &[origin], data.clone())
                }
                Case::StalledBackup => {
                    release.notify_one();
                    reply(
                        206,
                        &[
                            origin,
                            ("content-range", "bytes 8192-399999/400000"),
                            ("content-length", "391808"),
                        ],
                        Body::from_stream(stream::pending::<std::io::Result<Bytes>>()),
                    )
                }
                Case::ConflictingDigest => {
                    release.notify_one();
                    reply(
                        206,
                        &[
                            origin,
                            ("content-range", "bytes 8192-399999/400000"),
                            ("docker-content-digest", &format!("sha256:{}", fake_hex(0))),
                        ],
                        vec![0; 391808],
                    )
                }
                Case::WrongOffset => {
                    release.notify_one();
                    reply(
                        206,
                        &[origin, ("content-range", "bytes 8191-399999/400000")],
                        data.slice(8191..),
                    )
                }
                _ => reply(
                    206,
                    &[origin, ("content-range", "bytes 8192-399999/400000")],
                    data.slice(8192..),
                ),
            }
        }
    }))
    .await;
    let config = json!({"groups": [{
        "minBlobBytesPerSecond": 262144, "blobFailover": true,
        "endpoints": [{"address": format!("registry.test:{}", primary.port())},
                      {"address": format!("mirror.test:{}", backup.port())}]
    }]});
    let settings = test_config(&[
        ("BRIDGE_CONFIG", &config.to_string()),
        ("CACHE_DIR", dir.env()),
    ]);
    let ca = reqwest::Certificate::from_pem(tls::TEST_CA).unwrap();
    let state = AppState::with_client_options(settings, |builder| {
        builder
            .tls_certs_only([ca.clone()])
            .resolve("registry.test", primary)
            .resolve("mirror.test", backup)
    })
    .unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!(
        "http://{}{}",
        listener.local_addr().unwrap(),
        blob_path(&digest)
    );
    tokio::spawn(async move {
        axum::serve(listener, registry_proxy::router(state))
            .await
            .unwrap()
    });
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(23))
        .build()
        .unwrap();
    let response = client.get(url).send().await.unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(response.content_length(), Some(data.len() as u64));
    assert_eq!(response.bytes().await.unwrap(), data);
    assert_eq!(backup_calls.load(Ordering::Relaxed), 1);
    eventually("resumed blob to publish", || dir.blob(&digest).is_file()).await;
    assert_eq!(fs::read(dir.blob(&digest)).unwrap(), data);
}

#[tokio::test]
async fn interrupted_blob_resumes_into_the_same_cache_fill() {
    pull(Case::Interrupted).await;
}

#[tokio::test]
async fn slow_blob_only_switches_to_a_matching_partial_response() {
    tokio::join!(
        pull(Case::Slow),
        pull(Case::WrongOffset),
        pull(Case::IgnoredRange),
        pull(Case::StalledBackup),
        pull(Case::ConflictingDigest)
    );
}
