use std::sync::Arc;

use axum::{
    body::{Body, Bytes},
    http::{
        HeaderMap, HeaderValue, Method, StatusCode,
        header::{
            ACCEPT_RANGES, CONTENT_ENCODING, CONTENT_LENGTH, CONTENT_RANGE, CONTENT_TYPE, ETAG,
        },
    },
    response::Response,
};
use futures_util::StreamExt;
use ring::digest;
use tokio::sync::OwnedSemaphorePermit;
use tracing::debug;

use super::{
    Proxy, UpstreamError, blob_digest, repository,
    representation::{ByteRange, accepts},
};
use crate::cache::{self, Cache, CacheKey, Join, Kind, Lookup, Source};

const MAX_MANIFEST: usize = 8 * 1024 * 1024;
const DIGEST: &str = "docker-content-digest";

pub(super) enum Target {
    Digest(CacheKey),
    Tag,
}

impl Target {
    pub(super) fn parse(path: &str) -> Option<Self> {
        let repo = repository(path)?;
        if repo.split('/').any(str::is_empty) || repo.contains('%') {
            return None;
        }
        if let Some(hex) = blob_digest(path) {
            return CacheKey::blob(hex).map(Self::Digest);
        }
        let reference = path
            .strip_prefix("/v2/")?
            .strip_prefix(repo)?
            .strip_prefix("/manifests/")?;
        if let Some(hex) = reference.strip_prefix("sha256:") {
            return CacheKey::new(Kind::Manifest, hex).map(Self::Digest);
        }
        (reference.len() <= 128
            && reference.bytes().enumerate().all(|(index, byte)| {
                byte.is_ascii_alphanumeric()
                    || byte == b'_'
                    || (index > 0 && matches!(byte, b'.' | b'-'))
            }))
        .then_some(Self::Tag)
    }
}

fn identity(headers: &HeaderMap) -> bool {
    headers
        .get_all(CONTENT_ENCODING)
        .iter()
        .all(|value| value.as_bytes().eq_ignore_ascii_case(b"identity"))
}

impl Proxy<'_> {
    pub(super) async fn cached(
        &self,
        cache: &Arc<Cache>,
        target: Target,
        range: Option<ByteRange>,
        path: &str,
    ) -> Result<Response, UpstreamError> {
        if self.method == Method::HEAD && range.is_some() {
            return self.bypass(path).await;
        }
        if let Target::Digest(key) = &target {
            match cache.lookup(key).await {
                Lookup::Hit(source) => {
                    if key.kind == Kind::Manifest
                        && !source
                            .content_type
                            .to_str()
                            .is_ok_and(|value| accepts(&self.base_headers, value))
                    {
                        return self.bypass(path).await;
                    }
                    debug!(kind=?key.kind,digest=key.hex,"cache hit");
                    return Ok(self.hit(key, source, range));
                }
                Lookup::Unusable => return self.bypass(path).await,
                Lookup::Miss => debug!(kind=?key.kind,digest=key.hex,"cache miss"),
            }
        }
        if self.method != Method::GET || range.is_some() || cache.is_paused() {
            return self.bypass(path).await;
        }
        match target {
            Target::Digest(key) if key.kind == Kind::Blob => self.cold_blob(cache, key, path).await,
            Target::Digest(key) => self.manifest(cache, Some(key), path).await,
            Target::Tag => self.manifest(cache, None, path).await,
        }
    }

    async fn cold_blob(
        &self,
        cache: &Arc<Cache>,
        key: CacheKey,
        path: &str,
    ) -> Result<Response, UpstreamError> {
        let filler = match cache.join(&key) {
            Join::Owner(filler) => filler,
            Join::Follower(progress) => {
                debug!(digest = key.hex, "cache join");
                return match cache::follow(progress).await? {
                    Some(source) => Ok(self.hit(&key, source, None)),
                    None => self.bypass(path).await,
                };
            }
        };
        match cache.lookup(&key).await {
            Lookup::Hit(source) => {
                filler.complete(&source);
                return Ok(self.hit(&key, source, None));
            }
            Lookup::Unusable => {
                drop(filler);
                return self.bypass(path).await;
            }
            Lookup::Miss => {}
        }
        let (status, headers, upstream) = self.fetch_content(path, None).await?;
        if status == StatusCode::OK
            && identity(&headers)
            && let Some(length) =
                declared_length(&headers).filter(|value| i64::try_from(*value).is_ok())
        {
            return Ok(match filler.start(length, upstream).await? {
                Ok(source) => self.hit(&key, source, None),
                Err(upstream) => self.client_response(status, headers, upstream),
            });
        }
        Ok(self.client_response(status, headers, upstream))
    }

    async fn bypass(&self, path: &str) -> Result<Response, UpstreamError> {
        debug!("cache bypass");
        let (status, headers, upstream) = self.fetch_content(path, None).await?;
        Ok(self.client_response(status, headers, upstream))
    }

    fn hit(&self, key: &CacheKey, source: Source, range: Option<ByteRange>) -> Response {
        let total = source.len;
        let mut headers = object_headers(key, total, source.content_type.clone());
        let (status, body) = if self.method == Method::HEAD {
            (StatusCode::OK, Body::empty())
        } else if let Some(range) = range {
            if let Some(interval) = range.resolve(total) {
                let value = format!("bytes {}-{}/{total}", interval.start, interval.end - 1);
                headers.insert(CONTENT_RANGE, value.parse().unwrap());
                headers.insert(CONTENT_LENGTH, (interval.end - interval.start).into());
                (StatusCode::PARTIAL_CONTENT, source.into_range(interval))
            } else {
                headers.insert(CONTENT_RANGE, format!("bytes */{total}").parse().unwrap());
                headers.insert(CONTENT_LENGTH, 0u64.into());
                (StatusCode::RANGE_NOT_SATISFIABLE, Body::empty())
            }
        } else {
            (StatusCode::OK, source.into_body())
        };
        self.respond(status, headers, body)
    }

    async fn manifest(
        &self,
        cache: &Arc<Cache>,
        requested: Option<CacheKey>,
        path: &str,
    ) -> Result<Response, UpstreamError> {
        let (status, headers, mut upstream) = self.fetch_content(path, None).await?;
        let length = declared_length(&headers);
        let Some(content_type) = headers
            .get(CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
        else {
            return Ok(self.client_response(status, headers, upstream));
        };
        if status != StatusCode::OK
            || !identity(&headers)
            || headers.contains_key(CONTENT_RANGE)
            || length.is_some_and(|len| len > MAX_MANIFEST as u64)
            || !content_type
                .to_ascii_lowercase()
                .starts_with("application/")
            || !accepts(&self.base_headers, content_type)
        {
            return Ok(self.client_response(status, headers, upstream));
        }
        let advertised = headers
            .get(DIGEST)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.strip_prefix("sha256:"))
            .and_then(|hex| CacheKey::new(Kind::Manifest, hex));
        if (headers.contains_key(DIGEST) && advertised.is_none())
            || headers.get_all(DIGEST).iter().count() > 1
        {
            return Ok(self.client_response(status, headers, upstream));
        }
        if let (Some(expected), Some(actual)) = (&requested, &advertised)
            && expected != actual
        {
            return Err(UpstreamError::Failed("conflicting manifest digest".into()));
        }
        let Some(key) = requested.or(advertised) else {
            return Ok(self.client_response(status, headers, upstream));
        };
        let Ok(permit) = cache.manifests.clone().try_acquire_owned() else {
            return Ok(self.client_response(status, headers, upstream));
        };
        let mut buffer = ManifestBuffer {
            bytes: Vec::with_capacity(length.unwrap_or(0) as usize),
            _permit: permit,
        };
        while let Some(chunk) = upstream
            .chunk()
            .await
            .map_err(|error| error.without_url())?
        {
            if chunk.len() > MAX_MANIFEST - buffer.bytes.len() {
                let prefix = futures_util::stream::iter([Ok(Bytes::from_owner(buffer)), Ok(chunk)]);
                let body = Body::from_stream(prefix.chain(upstream.bytes_stream()));
                return Ok(self.respond(status, headers, body));
            }
            buffer.bytes.extend_from_slice(&chunk);
        }
        let body = Bytes::from_owner(buffer);
        if length.is_some_and(|len| len != body.len() as u64)
            || cache::hex(digest::digest(&digest::SHA256, &body).as_ref()) != key.hex
        {
            return Err(UpstreamError::Failed(
                "manifest integrity check failed".into(),
            ));
        }
        cache.store_manifest(key, content_type.to_owned(), body.clone());
        Ok(self.respond(status, headers, Body::from(body)))
    }
}

fn declared_length(headers: &HeaderMap) -> Option<u64> {
    headers.get(CONTENT_LENGTH)?.to_str().ok()?.parse().ok()
}

pub(crate) fn object_headers(key: &CacheKey, length: u64, content_type: HeaderValue) -> HeaderMap {
    let digest = format!("sha256:{}", key.hex);
    let mut headers = HeaderMap::new();
    headers.insert(CONTENT_LENGTH, length.into());
    headers.insert(CONTENT_TYPE, content_type);
    headers.insert(ETAG, format!("\"{digest}\"").parse().unwrap());
    headers.insert(DIGEST, digest.parse().unwrap());
    headers.insert(ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    headers
}

struct ManifestBuffer {
    bytes: Vec<u8>,
    _permit: OwnedSemaphorePermit,
}

impl AsRef<[u8]> for ManifestBuffer {
    fn as_ref(&self) -> &[u8] {
        &self.bytes
    }
}
