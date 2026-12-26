use std::{sync::Arc, time::Duration};

use axum::{
    Router,
    extract::{Path, State},
    http::{
        Method, StatusCode,
        header::{CONTENT_ENCODING, CONTENT_LENGTH},
    },
    response::{IntoResponse, Response},
    routing::get,
};
use tokio::time::timeout;
use uuid::Uuid;

use crate::{
    cache::{self, Cache, CacheKey, Lookup, ha::Ha},
    config::valid_origin,
    proxy::object_headers,
};

const FIRST_RESPONSE: Duration = Duration::from_secs(5);

pub(crate) fn router(cache: Arc<Cache>) -> Router {
    Router::new()
        .route("/internal/blobs/{digest}/{id}", get(read))
        .with_state(cache)
}

async fn read(
    State(cache): State<Arc<Cache>>,
    Path((digest, id)): Path<(String, String)>,
    method: Method,
) -> Response {
    if method != Method::GET {
        return StatusCode::METHOD_NOT_ALLOWED.into_response();
    }
    let Some(key) = digest.strip_prefix("sha256:").and_then(CacheKey::blob) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let Some(progress) = Uuid::try_parse(&id)
        .ok()
        .and_then(|id| cache.internal(&key, id))
    else {
        return StatusCode::NOT_FOUND.into_response();
    };
    match timeout(FIRST_RESPONSE, cache::follow(progress)).await {
        Ok(Ok(Lookup::Hit(source))) => {
            let headers = object_headers(&key, source.len, source.content_type.clone());
            (headers, source.into_body()).into_response()
        }
        Ok(Err(_)) => StatusCode::BAD_GATEWAY.into_response(),
        _ => StatusCode::NOT_FOUND.into_response(),
    }
}

pub(crate) async fn fetch(
    ha: &Ha,
    key: &CacheKey,
    owner: &str,
    id: Uuid,
) -> Option<(u64, reqwest::Response)> {
    if !valid_origin(owner) {
        return None;
    }
    let digest = format!("sha256:{}", key.hex);
    let url = format!(
        "{}/internal/blobs/{digest}/{id}",
        owner.trim_end_matches('/')
    );
    let response = timeout(FIRST_RESPONSE, ha.peer.get(url).send())
        .await
        .ok()?
        .ok()?;
    let headers = response.headers();
    if response.status() != StatusCode::OK
        || headers.get("docker-content-digest")? != digest.as_str()
        || headers.contains_key(CONTENT_ENCODING)
    {
        return None;
    }
    let len = headers
        .get(CONTENT_LENGTH)?
        .to_str()
        .ok()?
        .parse::<u64>()
        .ok()?;
    if len > i64::MAX as u64
        || (len == 0
            && key.hex != cache::hex(ring::digest::digest(&ring::digest::SHA256, b"").as_ref()))
    {
        return None;
    }
    Some((len, response))
}
