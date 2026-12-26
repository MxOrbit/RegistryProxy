use super::*;

const IMAGE_INDEX: &[u8] = br#"{
  "mediaType":"application/vnd.oci.image.index.v1+json",
  "schemaVersion":2,
  "manifests": []
}
"#;

async fn assert_published(dir: &CacheDir, content_type: &str, body: &[u8]) {
    let path = dir.manifest(&sha256_hex(body));
    eventually("manifest publication", || path.is_file()).await;
    let file = fs::read(path).unwrap();
    assert_eq!(&file[..5], b"RPMF\x01");
    let size = u32::from_be_bytes(file[5..9].try_into().unwrap()) as usize;
    assert!(size <= 8192);
    let metadata: serde_json::Value = serde_json::from_slice(&file[9..9 + size]).unwrap();
    assert_eq!(metadata["content_type"], content_type);
    assert_eq!(metadata["size_bytes"], body.len());
    assert_eq!(&file[9 + size..], body);
    eventually("manifest temporary file cleanup", || dir.tmp_is_empty()).await;
}

async fn assert_digest_hit(world: &World, content_type: &str, body: &[u8]) {
    let before = world.hub.count();
    let hex = sha256_hex(body);
    let response = world.proxy.get(&manifest_path(&hex)).send().await.unwrap();
    assert_eq!(response.status(), 200);
    assert_object_headers(&response, &hex, body.len(), content_type);
    assert_eq!(response.bytes().await.unwrap().as_ref(), body);
    assert_eq!(world.hub.count(), before);
}

#[tokio::test]
async fn digest_fill_preserves_original_bytes_alongside_a_legacy_blob() {
    let dir = CacheDir::new("same-digest");
    let hex = sha256_hex(IMAGE);
    let old_blob = dir.put_blob(&hex, IMAGE, Duration::ZERO);
    let hub = mock_router(|_| reply(200, &[("content-type", MANIFEST)], IMAGE));
    let world = World::start(&dir, &[], hub).await;

    let response = world.proxy.get(&manifest_path(&hex)).send().await.unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(header(&response, "content-type"), Some(MANIFEST));
    assert_eq!(response.bytes().await.unwrap().as_ref(), IMAGE);
    assert_eq!(world.hub.count(), 1);
    assert_eq!(
        world.hub.last().uri.path(),
        format!("/v2/library/nginx/manifests/sha256:{hex}")
    );
    assert_published(&dir, MANIFEST, IMAGE).await;
    assert_digest_hit(&world, MANIFEST, IMAGE).await;

    let response = world.proxy.get(&blob_path(&hex)).send().await.unwrap();
    assert_eq!(response.status(), 200);
    assert_blob_headers(&response, &hex, IMAGE.len());
    assert_eq!(response.bytes().await.unwrap().as_ref(), IMAGE);
    assert_eq!(fs::read(old_blob).unwrap(), IMAGE);
    assert_eq!(world.hub.count(), 1);
}

#[tokio::test]
async fn preexisting_manifest_is_read_and_touched_after_startup() {
    let dir = CacheDir::new("manifest-mtime");
    let path = dir.put_manifest(MANIFEST, IMAGE, 2 * HOUR);
    let before = mtime(&path);
    let world = World::start(&dir, &[], mock_router(|_| reply(404, &[], ""))).await;

    assert_digest_hit(&world, MANIFEST, IMAGE).await;
    eventually("manifest mtime refresh", || mtime(&path) > before).await;
    assert_eq!(world.auth.count(), 0);
}

#[tokio::test]
async fn startup_gc_counts_both_kinds_and_evicts_the_oldest_object() {
    let dir = CacheDir::new("manifest-gc");
    let manifest = dir.put_manifest(MANIFEST, IMAGE, 2 * HOUR);
    let blob = dir.put_blob(&sha256_hex(IMAGE), IMAGE, HOUR);
    let threshold = (IMAGE.len() * 2 - 1).to_string();
    let _world = World::start(
        &dir,
        &[("CACHE_GC_THRESHOLD", &threshold)],
        mock_router(|_| reply(404, &[], "")),
    )
    .await;

    eventually("oldest manifest eviction", || !manifest.exists()).await;
    assert_eq!(fs::read(blob).unwrap(), IMAGE);
}

#[tokio::test]
async fn invalid_manifest_files_miss_and_unknown_versions_survive() {
    let mut future = manifest_file(MANIFEST, IMAGE);
    future[4] = 2;
    let mut oversized = manifest_file(MANIFEST, IMAGE);
    oversized[5..9].copy_from_slice(&u32::MAX.to_be_bytes());
    let mut truncated = manifest_file(MANIFEST, IMAGE);
    truncated.pop();
    let invalid_header = manifest_file("application/json\r\nx-extra: value", IMAGE);
    for (name, file) in [
        ("future", future),
        ("oversized", oversized),
        ("truncated", truncated),
        ("invalid-header", invalid_header),
    ] {
        let dir = CacheDir::new(&format!("manifest-{name}"));
        let hex = sha256_hex(IMAGE);
        let path = dir.manifest(&hex);
        write_aged(&path, &file, Duration::ZERO);
        let world = World::start(&dir, &[], mock_router(|_| reply(404, &[], "missing"))).await;
        let (status, _, body) = get_full(world.proxy.get(&manifest_path(&hex))).await;
        assert_eq!(status, 404, "{name}");
        assert_eq!(body, "missing", "{name}");
        assert_eq!(world.hub.count(), 1, "{name}");
        if name == "future" {
            assert_eq!(fs::read(path).unwrap(), file);
        }
    }
}

#[tokio::test]
async fn failed_manifest_rename_does_not_replace_the_target_or_break_delivery() {
    let dir = CacheDir::new("manifest-rename");
    let hex = sha256_hex(IMAGE);
    let target = dir.manifest(&hex);
    let (open, gate) = watch::channel(false);
    let hub = gated(mock_router(|_| manifest_reply(MANIFEST, IMAGE)), gate);
    let world = World::start(&dir, &[], hub).await;
    let request = tokio::spawn(get_full(world.proxy.get(&manifest_path(&hex))));
    eventually("manifest miss to reach upstream", || world.hub.count() == 1).await;
    fs::create_dir_all(&target).unwrap();
    open.send(true).unwrap();
    let (status, _, body) = request.await.unwrap();
    assert_eq!(status, 200);
    assert_eq!(body.as_ref(), IMAGE);
    assert!(target.is_dir());
    assert_eq!(world.hub.count(), 1);
    eventually("failed publication cleanup", || dir.tmp_is_empty()).await;
}

#[tokio::test]
async fn tag_is_resolved_each_time_and_both_generations_are_cached_by_digest() {
    let dir = CacheDir::new("manifest-tag");
    let calls = AtomicUsize::new(0);
    let hub = mock_router(move |req| {
        if req.uri().path() != "/v2/library/nginx/manifests/latest" {
            return reply(404, &[], "");
        }
        match calls.fetch_add(1, Ordering::Relaxed) {
            0 => manifest_reply(MANIFEST, IMAGE),
            1 => manifest_reply(INDEX, IMAGE_INDEX),
            _ => reply(500, &[], ""),
        }
    });
    let world = World::start(&dir, &[], hub).await;
    for (count, content_type, body) in [(1, MANIFEST, IMAGE), (2, INDEX, IMAGE_INDEX)] {
        let response = world.proxy.get(TAG_PATH).send().await.unwrap();
        let digest = format!("sha256:{}", sha256_hex(body));
        assert_eq!(response.status(), 200);
        assert_eq!(header(&response, "content-type"), Some(content_type));
        assert_eq!(
            header(&response, "docker-content-digest"),
            Some(digest.as_str())
        );
        assert_eq!(response.bytes().await.unwrap().as_ref(), body);
        assert_eq!(world.hub.count(), count);
        assert_published(&dir, content_type, body).await;
    }
    assert_digest_hit(&world, MANIFEST, IMAGE).await;
    assert_digest_hit(&world, INDEX, IMAGE_INDEX).await;
    assert_eq!(world.hub.count(), 2);
}

#[tokio::test]
async fn accept_uses_the_most_specific_range_and_forwards_uncertain_matches() {
    let dir = CacheDir::new("manifest-accept");
    let cached = dir.put_manifest(MANIFEST, IMAGE, Duration::ZERO);
    let original = fs::read(&cached).unwrap();
    let path = manifest_path(&sha256_hex(IMAGE));
    let world = World::start(&dir, &[], mock_router(|_| reply(406, &[], "negotiated"))).await;
    for accept in [
        MANIFEST.to_owned(),
        "*/*".to_owned(),
        "application/*".to_owned(),
        format!("{INDEX}, {MANIFEST}"),
        format!("application/*;q=0, {MANIFEST};q=0.5"),
    ] {
        let response = world
            .proxy
            .get(&path)
            .header("accept", &accept)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200, "{accept}");
        assert_eq!(response.bytes().await.unwrap().as_ref(), IMAGE);
        assert_eq!(world.hub.count(), 0, "{accept}");
    }
    for accept in [
        INDEX.to_owned(),
        "*/*;q=0".to_owned(),
        "*/*;q=1, application/*;q=0".to_owned(),
        format!("*/*, {MANIFEST};q=0"),
        format!("{MANIFEST};profile=custom"),
        format!("{MANIFEST};q=bogus"),
    ] {
        let before = world.hub.count();
        let response = world
            .proxy
            .get(&path)
            .header("accept", &accept)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 406, "{accept}");
        assert_eq!(response.bytes().await.unwrap(), "negotiated");
        assert_eq!(world.hub.count(), before + 1, "{accept}");
        assert_eq!(world.hub.last().header("accept"), Some(accept.as_str()));
    }
    assert_eq!(fs::read(cached).unwrap(), original);
    assert_digest_hit(&world, MANIFEST, IMAGE).await;
}

#[tokio::test]
async fn mismatched_requested_or_advertised_digest_returns_502_without_publication() {
    let actual = sha256_hex(IMAGE);
    let wrong = sha256_hex(IMAGE_INDEX);
    for (name, path, advertised) in [
        ("requested", manifest_path(&wrong), &actual),
        ("advertised", manifest_path(&actual), &wrong),
        ("tag", TAG_PATH.to_owned(), &wrong),
    ] {
        let dir = CacheDir::new(&format!("manifest-mismatch-{name}"));
        let digest = format!("sha256:{advertised}");
        let hub = mock_router(move |_| {
            reply(
                200,
                &[
                    ("content-type", MANIFEST),
                    ("docker-content-digest", &digest),
                ],
                IMAGE,
            )
        });
        let world = World::start(&dir, &[], hub).await;
        let response = world.proxy.get(&path).send().await.unwrap();
        assert_eq!(response.status(), 502, "{name}");
        assert_ne!(response.bytes().await.unwrap().as_ref(), IMAGE);
        assert_eq!(world.hub.count(), 1);
        assert!(!dir.manifest(&actual).exists());
        assert!(!dir.manifest(&wrong).exists());
        assert!(dir.tmp_is_empty());
    }
}

#[tokio::test]
async fn tag_without_digest_and_encoded_manifests_are_only_forwarded() {
    let hex = sha256_hex(IMAGE);
    for (name, path) in [
        ("missing-digest", TAG_PATH.to_owned()),
        ("encoded", manifest_path(&hex)),
    ] {
        let dir = CacheDir::new(&format!("manifest-{name}"));
        let hub = mock_router(move |_| {
            if name == "encoded" {
                reply(
                    200,
                    &[("content-type", MANIFEST), ("content-encoding", "gzip")],
                    IMAGE,
                )
            } else {
                reply(200, &[("content-type", MANIFEST)], IMAGE)
            }
        });
        let world = World::start(&dir, &[], hub).await;
        for count in 1..=2 {
            let response = world.proxy.get(&path).send().await.unwrap();
            assert_eq!(response.status(), 200);
            assert_eq!(header(&response, "docker-content-digest"), None);
            if name == "encoded" {
                assert_eq!(header(&response, "content-encoding"), Some("gzip"));
            }
            assert_eq!(response.bytes().await.unwrap().as_ref(), IMAGE);
            assert_eq!(world.hub.count(), count);
            assert!(!dir.manifest(&hex).exists());
            assert!(dir.tmp_is_empty());
        }
    }
}

#[tokio::test]
async fn oversized_manifests_preserve_prefix_and_tail_for_known_and_unknown_lengths() {
    const LIMIT: usize = 8 * 1024 * 1024;
    let mut data = IMAGE.to_vec();
    data.resize(LIMIT - 3, b' ');
    data.extend_from_slice(b"\r\n\t\n  \t\r\n");
    let bytes = Bytes::from(data);
    let hex = sha256_hex(&bytes);
    for known in [true, false] {
        let dir = CacheDir::new(&format!("manifest-oversize-{known}"));
        let upstream = bytes.clone();
        let digest = format!("sha256:{hex}");
        let hub = mock_router(move |_| {
            let headers = [
                ("content-type", MANIFEST),
                ("docker-content-digest", digest.as_str()),
            ];
            if known {
                return reply(200, &headers, upstream.clone());
            }
            let pieces = [
                upstream.slice(..LIMIT - 3),
                upstream.slice(LIMIT - 3..LIMIT + 1),
                upstream.slice(LIMIT + 1..),
            ];
            let stream =
                futures_util::stream::iter(pieces.into_iter().map(Ok::<_, std::io::Error>));
            reply(200, &headers, Body::from_stream(stream))
        });
        let world = World::start(&dir, &[], hub).await;
        for count in 1..=2 {
            let response = world.proxy.get(&manifest_path(&hex)).send().await.unwrap();
            assert_eq!(response.status(), 200);
            let body = response.bytes().await.unwrap();
            assert_eq!(body.len(), bytes.len());
            assert!(body == bytes, "wrong bytes with known length = {known}");
            assert_eq!(world.hub.count(), count);
            assert!(!dir.manifest(&hex).exists());
            assert!(dir.tmp_is_empty());
        }
    }
}
