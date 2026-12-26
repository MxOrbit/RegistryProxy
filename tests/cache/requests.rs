use super::*;

fn seed_both(dir: &CacheDir) -> String {
    let hex = sha256_hex(IMAGE);
    dir.put_blob(&hex, IMAGE, Duration::ZERO);
    dir.put_manifest(MANIFEST, IMAGE, Duration::ZERO);
    hex
}

#[tokio::test]
async fn manifest_head_hits_only_a_compatible_digest_and_never_fills_on_miss() {
    let dir = CacheDir::new("manifest-head");
    let cached = sha256_hex(IMAGE);
    dir.put_manifest(MANIFEST, IMAGE, Duration::ZERO);
    let other = b"{\"schemaVersion\":2,\"manifests\":[]}";
    let missing = sha256_hex(other);
    let world = World::start(
        &dir,
        &[],
        mock_router(move |_| manifest_reply(INDEX, other)),
    )
    .await;
    let path = manifest_path(&cached);
    let response = world
        .proxy
        .request(reqwest::Method::HEAD, &path)
        .header("accept", MANIFEST)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    assert_object_headers(&response, &cached, IMAGE.len(), MANIFEST);
    assert!(response.bytes().await.unwrap().is_empty());
    assert_eq!(world.hub.count(), 0);
    assert_eq!(world.auth.count(), 0);

    for target in [
        manifest_path(&missing),
        path,
        TAG_PATH.into(),
        TAG_PATH.into(),
    ] {
        let before = world.hub.count();
        let response = world
            .proxy
            .request(reqwest::Method::HEAD, &target)
            .header("accept", INDEX)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200, "{target}");
        assert_eq!(header(&response, "content-type"), Some(INDEX));
        assert_eq!(
            header(&response, "content-length"),
            Some(other.len().to_string().as_str())
        );
        assert!(response.bytes().await.unwrap().is_empty());
        assert_eq!(world.hub.count(), before + 1);
        let upstream = world.hub.last();
        assert_eq!(upstream.method, reqwest::Method::HEAD);
        assert_eq!(upstream.uri.path(), target.replace("/v2/", "/v2/library/"));
        assert_eq!(upstream.header("accept"), Some(INDEX));
        assert!(!dir.manifest(&missing).exists());
        assert!(dir.tmp_is_empty());
    }
}

#[tokio::test]
async fn single_ranges_use_only_the_raw_blob_or_manifest_body() {
    let dir = CacheDir::new("range-hit");
    let hex = seed_both(&dir);
    let empty = sha256_hex(b"");
    dir.put_blob(&empty, b"", Duration::ZERO);
    let world = World::start(&dir, &[], mock_router(|_| reply(500, &[], ""))).await;
    let length = IMAGE.len();
    for (path, content_type) in [
        (blob_path(&hex), OCTET_STREAM),
        (manifest_path(&hex), MANIFEST),
    ] {
        for (range, start, end) in [
            ("bytes=0-0", 0, 1),
            ("bytes=4-12", 4, 13),
            ("bytes=15-", 15, length),
            ("bytes=-7", length - 7, length),
            ("bytes=0-", 0, length),
            ("bytes=-9999", 0, length),
            ("bytes=2-18446744073709551615", 2, length),
        ] {
            let response = world
                .proxy
                .get(&path)
                .header("range", range)
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), 206, "{path} {range}");
            let expected = format!("bytes {start}-{}/{length}", end - 1);
            assert_eq!(header(&response, "content-range"), Some(expected.as_str()));
            assert_eq!(
                header(&response, "content-length"),
                Some((end - start).to_string().as_str())
            );
            assert_eq!(header(&response, "content-type"), Some(content_type));
            assert_eq!(response.bytes().await.unwrap().as_ref(), &IMAGE[start..end]);
        }
        for range in [
            format!("bytes={length}-"),
            "bytes=9999-10000".into(),
            "bytes=-0".into(),
        ] {
            let response = world
                .proxy
                .get(&path)
                .header("range", &range)
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), 416, "{path} {range}");
            let expected = format!("bytes */{length}");
            assert_eq!(header(&response, "content-range"), Some(expected.as_str()));
        }
    }
    for range in ["bytes=0-", "bytes=-1"] {
        let response = world
            .proxy
            .get(&blob_path(&empty))
            .header("range", range)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 416, "{range}");
        assert_eq!(header(&response, "content-range"), Some("bytes */0"));
    }
    assert_eq!(world.hub.count(), 0);
    assert_eq!(world.auth.count(), 0);
}

#[tokio::test]
async fn multipart_malformed_and_conditional_ranges_are_sent_to_the_registry() {
    let dir = CacheDir::new("range-conditions");
    let hex = seed_both(&dir);
    let hub = mock_router(|_| reply(206, &[("content-range", "bytes 0-3/9")], "from"));
    let world = World::start(&dir, &[], hub).await;
    for path in [blob_path(&hex), manifest_path(&hex)] {
        for (range, condition) in [
            ("bytes=0-1,4-5", None),
            ("bytes=invalid", None),
            ("items=0-3", None),
            ("bytes=0-3", Some(("if-range", "\"old\""))),
            ("bytes=0-3", Some(("if-none-match", "\"other\""))),
        ] {
            let before = world.hub.count();
            let mut request = world.proxy.get(&path).header("range", range);
            if let Some((name, value)) = condition {
                request = request.header(name, value);
            }
            let response = request.send().await.unwrap();
            assert_eq!(response.status(), 206, "{path} {range}");
            assert_eq!(header(&response, "content-range"), Some("bytes 0-3/9"));
            assert_eq!(response.bytes().await.unwrap(), "from");
            assert_eq!(world.hub.count(), before + 1);
            let upstream = world.hub.last();
            assert_eq!(upstream.uri.path(), path.replace("/v2/", "/v2/library/"));
            assert_eq!(upstream.header("range"), Some(range));
            if let Some((name, value)) = condition {
                assert_eq!(upstream.header(name), Some(value));
            }
        }
    }
}

#[tokio::test]
async fn manifest_range_miss_tag_and_incompatible_accept_bypass_even_on_upstream_200() {
    let dir = CacheDir::new("manifest-range-miss");
    let hex = sha256_hex(IMAGE);
    let path = manifest_path(&hex);
    let hub = mock_router(|_| manifest_reply(MANIFEST, IMAGE));
    let world = World::start(&dir, &[], hub).await;
    for target in [path.as_str(), TAG_PATH] {
        let before = world.hub.count();
        let request = world.proxy.get(target).header("range", "bytes=0-2");
        let (status, _, body) = get_full(request).await;
        assert_eq!(status, 200);
        assert_eq!(body.as_ref(), IMAGE);
        assert_eq!(world.hub.count(), before + 1);
        let upstream = world.hub.last();
        assert_eq!(upstream.header("range"), Some("bytes=0-2"));
        assert_eq!(upstream.uri.path(), target.replace("/v2/", "/v2/library/"));
        assert!(!dir.manifest(&hex).exists());
        assert!(dir.tmp_is_empty());
    }

    dir.put_manifest(MANIFEST, IMAGE, Duration::ZERO);
    let request = world
        .proxy
        .get(&path)
        .header("range", "bytes=0-2")
        .header("accept", INDEX);
    let (status, _, body) = get_full(request).await;
    assert_eq!(status, 200);
    assert_eq!(body.as_ref(), IMAGE);
    assert_eq!(world.hub.count(), 3);
    assert_eq!(world.hub.last().header("range"), Some("bytes=0-2"));
    assert_eq!(world.hub.last().header("accept"), Some(INDEX));
}

#[tokio::test]
async fn range_during_a_fill_goes_upstream_without_waiting_for_publication() {
    let dir = CacheDir::new("range-in-flight");
    let blob = Bytes::from(patterned_bytes(64 * 1024));
    let hex = sha256_hex(&blob);
    let path = blob_path(&hex);
    let (open, gate) = watch::channel(false);
    let upstream = blob.clone();
    let hub = mock_router(move |req| {
        if req.headers().contains_key("range") {
            return reply(
                206,
                &[("content-range", "bytes 0-2/65536")],
                upstream.slice(..3),
            );
        }
        gated_blob_response(upstream.clone(), upstream.len(), 8192, gate.clone())
    });
    let world = World::start(&dir, &[], hub).await;
    let full = world.proxy.get(&path).send().await.unwrap();
    assert_eq!(full.status(), 200);
    let request = world.proxy.get(&path).header("range", "bytes=0-2");
    let (status, _, body) = tokio::time::timeout(Duration::from_secs(5), get_full(request))
        .await
        .expect("range waited for the fill");
    assert_eq!(status, 206);
    assert_eq!(body, blob.slice(..3));
    assert_eq!(world.hub.count(), 2);
    assert_eq!(world.hub.last().header("range"), Some("bytes=0-2"));
    assert!(!dir.blob(&hex).exists());
    open.send(true).unwrap();
    assert_eq!(full.bytes().await.unwrap(), blob);
    eventually("original blob publication", || dir.blob(&hex).is_file()).await;
}

#[tokio::test]
async fn basic_auth_precedes_cached_get_head_and_range_for_both_object_kinds() {
    let dir = CacheDir::new("cached-auth");
    let hex = seed_both(&dir);
    let vars = [
        ("AUTH_MODE", "basic"),
        ("AUTH_USER", "user"),
        ("AUTH_PASS", "pass"),
    ];
    let world = World::start(&dir, &vars, mock_router(|_| reply(500, &[], ""))).await;
    for path in [blob_path(&hex), manifest_path(&hex)] {
        for request in [
            world.proxy.get(&path),
            world.proxy.request(reqwest::Method::HEAD, &path),
            world
                .proxy
                .get(&path)
                .header("range", "bytes=0-1")
                .basic_auth("user", Some("wrong")),
        ] {
            let response = request.send().await.unwrap();
            assert_eq!(response.status(), 401, "{path}");
            assert!(header(&response, "www-authenticate").is_some());
            assert_eq!(header(&response, "docker-content-digest"), None);
        }
        let (status, _, body) =
            get_full(world.proxy.get(&path).basic_auth("user", Some("pass"))).await;
        assert_eq!(status, 200);
        assert_eq!(body.as_ref(), IMAGE);
    }
    assert_eq!(world.hub.count(), 0);
    assert_eq!(world.auth.count(), 0);
}

#[tokio::test]
async fn routing_selectors_are_consumed_but_business_queries_never_hit_objects() {
    let dir = CacheDir::new("manifest-query");
    let hex = seed_both(&dir);
    let world = World::start(&dir, &[], mock_router(|_| reply(200, &[], "referrers"))).await;
    let path = manifest_path(&hex);
    let (status, _, body) = get_full(world.proxy.get(&format!("{path}?ns=docker.io"))).await;
    assert_eq!(status, 200);
    assert_eq!(body.as_ref(), IMAGE);
    for target in [path, blob_path(&hex), TAG_PATH.to_owned()] {
        for query in ["ns=docker.io&sig=abc", "ns=docker.io;sig=abc", "ns=%GG"] {
            let (status, _, _) = get_full(world.proxy.get(&format!("{target}?{query}"))).await;
            assert_eq!(status, 400, "{target}?{query}");
        }
    }
    assert_eq!(world.hub.count(), 0);
    assert_eq!(world.auth.count(), 0);

    let path = format!("/v2/nginx/referrers/sha256:{hex}");
    let query = "artifactType=application%2Fexample";
    let target = format!("{path}?ns=docker.io&{query}");
    let (status, _, body) = get_full(world.proxy.get(&target)).await;
    assert_eq!(status, 200);
    assert_eq!(body, "referrers");
    assert_eq!(world.hub.count(), 1);
    assert_eq!(
        world.hub.last().path_and_query(),
        format!("/v2/library/nginx/referrers/sha256:{hex}?{query}")
    );
}
