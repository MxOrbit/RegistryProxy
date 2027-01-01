use std::{ops::Range, sync::Arc};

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
use crate::cache::{
    self, Cache, CacheKey, Join, Kind, Lookup, Source,
    ha::{Object, ReadError, Remote},
};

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

pub(super) fn identity(headers: &HeaderMap) -> bool {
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
            return self.bypass(path, "head_range").await;
        }
        if self.method == Method::GET && cache.ha().is_some_and(|ha| ha.read_paused()) {
            return self.bypass(path, "storage").await;
        }
        if let Target::Digest(key) = &target {
            for attempt in 0..2 {
                match cache.lookup(key).await {
                    Lookup::Hit(source) => {
                        if self.compatible(key, &source.content_type) {
                            debug!(kind=?key.kind,digest=key.hex,"cache hit");
                            return Ok(self.hit(key, source, range));
                        }
                        return self.bypass(path, "accept").await;
                    }
                    Lookup::Remote(Remote::Object(object)) => {
                        match self.shared(cache, &object, range).await {
                            Ok(response) => return Ok(response),
                            Err(ReadError::Missing) if attempt == 0 => continue,
                            Err(_) => return self.bypass(path, "storage").await,
                        }
                    }
                    Lookup::Miss => {
                        debug!(kind=?key.kind,digest=key.hex,"cache miss");
                        break;
                    }
                    _ => return self.bypass(path, "lookup").await,
                }
            }
        }
        if self.method != Method::GET || range.is_some() || cache.is_paused() {
            return self.bypass(path, "not_eligible").await;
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
        let mut retry = true;
        let filler = loop {
            let next = match cache.join(&key) {
                Join::Bypass => return self.bypass(path, "capacity").await,
                Join::Owner(mut filler) => match filler.prepare().await {
                    Lookup::Miss => break filler,
                    other => other,
                },
                Join::Follower(progress) => {
                    debug!(digest = key.hex, "cache join");
                    cache::follow(progress)
                        .await
                        .map_err(|_| UpstreamError::Transport("blob integrity check failed"))?
                }
            };
            match next {
                Lookup::Hit(source) => return Ok(self.hit(&key, source, None)),
                Lookup::Remote(Remote::Object(object)) => {
                    match self.shared(cache, &object, None).await {
                        Ok(response) => return Ok(response),
                        Err(ReadError::Unavailable) => return self.bypass(path, "storage").await,
                        Err(ReadError::Missing) => {}
                    }
                }
                Lookup::Remote(Remote::Peer { owner, id }) if retry => {
                    let ha = cache.ha().expect("shared cache");
                    if let Some((len, response)) =
                        crate::internal::fetch(ha, &key, &owner, id).await
                    {
                        debug!(object_id=%id,bytes=len,kind="blob","cache peer join");
                        let headers = object_headers(
                            &key,
                            len,
                            HeaderValue::from_static("application/octet-stream"),
                        );
                        return Ok(self.client_response(StatusCode::OK, headers, response));
                    }
                }
                Lookup::Retry => {}
                _ => return self.bypass(path, "coordination").await,
            }
            if !retry {
                return self.bypass(path, "peer_unavailable").await;
            }
            retry = false;
        };
        let (status, headers, upstream) = self.fetch_content(path, None).await?;
        if status == StatusCode::OK
            && identity(&headers)
            && let Some(length) =
                declared_length(&headers).filter(|value| i64::try_from(*value).is_ok())
        {
            return Ok(
                match filler
                    .start(length, upstream)
                    .await
                    .map_err(|_| UpstreamError::Transport("invalid empty blob"))?
                {
                    Ok(source) => self.hit(&key, source, None),
                    Err(upstream) => self.client_response(status, headers, upstream),
                },
            );
        }
        Ok(self.client_response(status, headers, upstream))
    }

    async fn bypass(&self, path: &str, reason: &'static str) -> Result<Response, UpstreamError> {
        debug!(reason, "cache bypass");
        let (status, headers, upstream) = self.fetch_content(path, None).await?;
        Ok(self.client_response(status, headers, upstream))
    }

    fn compatible(&self, key: &CacheKey, content_type: &HeaderValue) -> bool {
        key.kind == Kind::Blob
            || content_type
                .to_str()
                .is_ok_and(|value| accepts(&self.base_headers, value))
    }

    fn hit(&self, key: &CacheKey, source: Source, range: Option<ByteRange>) -> Response {
        let (status, headers, read) =
            self.response_parts(key, source.len, &source.content_type, range);
        let body = match read {
            Some(interval) if range.is_some() => source.into_range(interval),
            Some(_) => source.into_body(),
            None => Body::empty(),
        };
        self.respond(status, headers, body)
    }

    async fn shared(
        &self,
        cache: &Cache,
        object: &Object,
        range: Option<ByteRange>,
    ) -> Result<Response, ReadError> {
        if !self.compatible(&object.key, &object.content_type) {
            return Err(ReadError::Unavailable);
        }
        let (status, headers, read) =
            self.response_parts(&object.key, object.len, &object.content_type, range);
        let body = if let Some(interval) = read {
            cache
                .ha()
                .expect("shared cache")
                .get(object, range.map(|_| interval))
                .await?
        } else {
            Body::empty()
        };
        debug!(object_id=%object.id,kind=object.key.kind.as_str(),"cache hit");
        Ok(self.respond(status, headers, body))
    }

    fn response_parts(
        &self,
        key: &CacheKey,
        total: u64,
        content_type: &HeaderValue,
        range: Option<ByteRange>,
    ) -> (StatusCode, HeaderMap, Option<Range<u64>>) {
        let mut headers = object_headers(key, total, content_type.clone());
        if self.method == Method::HEAD {
            return (StatusCode::OK, headers, None);
        }
        let Some(range) = range else {
            return (StatusCode::OK, headers, Some(0..total));
        };
        if let Some(interval) = range.resolve(total) {
            let value = format!("bytes {}-{}/{total}", interval.start, interval.end - 1);
            headers.insert(CONTENT_RANGE, value.parse().unwrap());
            headers.insert(CONTENT_LENGTH, (interval.end - interval.start).into());
            (StatusCode::PARTIAL_CONTENT, headers, Some(interval))
        } else {
            headers.insert(CONTENT_RANGE, format!("bytes */{total}").parse().unwrap());
            headers.insert(CONTENT_LENGTH, 0u64.into());
            (StatusCode::RANGE_NOT_SATISFIABLE, headers, None)
        }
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
            return Err(UpstreamError::Transport("conflicting manifest digest"));
        }
        let Some(key) = requested.or(advertised) else {
            return Ok(self.client_response(status, headers, upstream));
        };
        let Ok(permit) = cache.manifests.clone().try_acquire_owned() else {
            return Ok(self.client_response(status, headers, upstream));
        };
        let mut buffer = ManifestBuffer {
            bytes: Vec::with_capacity(length.map_or(8192, |len| len as usize)),
            _permit: permit,
        };
        while let Some(chunk) = upstream
            .chunk()
            .await
            .map_err(|_| UpstreamError::Transport("manifest read failed"))?
        {
            if chunk.len() > MAX_MANIFEST - buffer.bytes.len() {
                let prefix = futures_util::stream::iter([Ok(Bytes::from_owner(buffer)), Ok(chunk)]);
                let body = Body::from_stream(prefix.chain(upstream.bytes_stream()));
                return Ok(self.respond(status, headers, body));
            }
            if buffer.bytes.len() + chunk.len() > buffer.bytes.capacity() {
                let desired = (buffer.bytes.len() + chunk.len()).next_power_of_two();
                buffer.bytes.reserve_exact(desired - buffer.bytes.len());
            }
            buffer.bytes.extend_from_slice(&chunk);
        }
        let body = Bytes::from_owner(buffer);
        if length.is_some_and(|len| len != body.len() as u64)
            || cache::hex(digest::digest(&digest::SHA256, &body).as_ref()) != key.hex
        {
            return Err(UpstreamError::Transport("manifest integrity check failed"));
        }
        cache.store_manifest(key, content_type.to_owned(), body.clone());
        Ok(self.respond(status, headers, Body::from(body)))
    }
}

pub(super) fn declared_length(headers: &HeaderMap) -> Option<u64> {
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
