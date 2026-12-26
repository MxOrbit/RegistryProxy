use std::sync::Arc;

use axum::{
    body::Body,
    http::{
        HeaderValue, Method, StatusCode,
        header::{
            ACCESS_CONTROL_ALLOW_ORIGIN, ACCESS_CONTROL_EXPOSE_HEADERS, CONTENT_ENCODING,
            CONTENT_LENGTH, CONTENT_TYPE, ETAG,
        },
    },
    response::Response,
};
use tracing::debug;

use super::{Proxy, UpstreamError};
use crate::cache::{self, Cache, CacheKey, Join, Lookup, Source};

impl Proxy<'_> {
    /// Serves a blob from the cache, joining or starting a single upstream download on a miss.
    pub(super) async fn cached_blob(
        &self,
        cache: &Arc<Cache>,
        hex: &str,
        path: &str,
    ) -> Result<Response, UpstreamError> {
        let key = CacheKey::blob(hex).expect("parsed blob digest");
        match cache.lookup(&key).await {
            Lookup::Hit(source) => {
                debug!(digest = hex, "cache hit");
                return Ok(self.blob_response(hex, source));
            }
            Lookup::Unusable => return self.uncached_blob(path).await,
            Lookup::Miss => debug!(digest = hex, "cache miss"),
        }
        if self.method != Method::GET || cache.is_paused() {
            return self.uncached_blob(path).await;
        }
        let filler = match cache.join(&key) {
            Join::Owner(filler) => filler,
            Join::Follower(progress) => {
                return match cache::follow(progress).await? {
                    Some(source) => Ok(self.blob_response(hex, source)),
                    None => self.uncached_blob(path).await,
                };
            }
        };
        // A fill may have published the blob between the lookup and the join.
        match cache.lookup(&key).await {
            Lookup::Hit(source) => {
                filler.complete(&source);
                return Ok(self.blob_response(hex, source));
            }
            Lookup::Unusable => {
                drop(filler);
                return self.uncached_blob(path).await;
            }
            Lookup::Miss => {}
        }
        let (status, headers, upstream) = self.fetch_content(path, None).await?;
        let length = headers
            .get(CONTENT_LENGTH)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.parse::<u64>().ok());
        let identity = headers
            .get_all(CONTENT_ENCODING)
            .iter()
            .all(|value| value.as_bytes().eq_ignore_ascii_case(b"identity"));
        if status == StatusCode::OK
            && identity
            && let Some(length) = length.filter(|value| i64::try_from(*value).is_ok())
        {
            return Ok(match filler.start(length, upstream).await? {
                Ok(source) => self.blob_response(hex, source),
                Err(upstream) => self.client_response(status, headers, upstream),
            });
        }
        drop(filler);
        Ok(self.client_response(status, headers, upstream))
    }

    async fn uncached_blob(&self, path: &str) -> Result<Response, UpstreamError> {
        let (status, headers, upstream) = self.fetch_content(path, None).await?;
        Ok(self.client_response(status, headers, upstream))
    }

    fn blob_response(&self, hex: &str, source: Source) -> Response {
        let length = source.len;
        let content_type = source.content_type.clone();
        let body = if self.method == Method::HEAD {
            Body::empty()
        } else {
            source.into_body()
        };
        let digest = format!("sha256:{hex}");
        let mut response = Response::new(body);
        let headers = response.headers_mut();
        headers.insert(CONTENT_LENGTH, HeaderValue::from(length));
        headers.insert(CONTENT_TYPE, content_type);
        headers.insert(
            ETAG,
            HeaderValue::from_str(&format!("\"{digest}\"")).unwrap(),
        );
        headers.insert(
            "docker-content-digest",
            HeaderValue::from_str(&digest).unwrap(),
        );
        headers.insert(ACCESS_CONTROL_ALLOW_ORIGIN, HeaderValue::from_static("*"));
        headers.insert(ACCESS_CONTROL_EXPOSE_HEADERS, HeaderValue::from_static("*"));
        response
    }
}
