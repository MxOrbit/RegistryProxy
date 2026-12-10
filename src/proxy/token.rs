use std::{
    collections::HashMap,
    future::Future,
    sync::{Arc, Mutex},
    time::{Duration, Instant, SystemTime},
};

use axum::http::{
    HeaderMap, HeaderValue, Method, StatusCode,
    header::{ACCEPT_ENCODING, AUTHORIZATION, WWW_AUTHENTICATE},
};
use reqwest::Url;
use tokio::sync::watch;

use super::{Proxy, UpstreamError};

const DEFAULT_TOKEN_TTL: Duration = Duration::from_secs(60);
const MAX_CACHED_TOKENS: usize = 1024;
const MAX_CACHED_ENTRY_BYTES: usize = 32 * 1024;

#[derive(Default)]
pub(crate) struct TokenCache {
    inner: Mutex<TokenCacheInner>,
}

pub(super) struct PullToken {
    header: HeaderValue,
    endpoint: Url,
    expires_at: Option<Instant>,
}

impl PullToken {
    pub(super) fn header(&self) -> &HeaderValue {
        &self.header
    }

    fn is_fresh(&self, now: Instant) -> bool {
        self.expires_at.is_some_and(|expires_at| expires_at > now)
    }
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct PullScope {
    origin: String,
    repo: String,
    identity: Option<String>,
}

#[derive(Clone, PartialEq, Eq, Hash)]
enum FlightKey {
    Probe(PullScope),
    Exchange(PullScope, Url),
}

type PullResult = Result<Option<Arc<PullToken>>, UpstreamError>;
type FlightResult = watch::Receiver<Option<PullResult>>;

#[derive(Default)]
struct TokenCacheInner {
    // Each scope lists its issuers in order of the last successful exchange.
    entries: HashMap<PullScope, Vec<CachedToken>>,
    entry_count: usize,
    flights: HashMap<FlightKey, FlightResult>,
}

enum CachedToken {
    Token(Arc<PullToken>),
    // Keep the exchange URL after expiry or rejection so the next pull can reuse it.
    Endpoint(Url),
}

impl CachedToken {
    fn endpoint(&self) -> &Url {
        match self {
            Self::Token(token) => &token.endpoint,
            Self::Endpoint(endpoint) => endpoint,
        }
    }

    fn expiry(&self) -> Option<Instant> {
        match self {
            Self::Token(token) => token.expires_at,
            Self::Endpoint(_) => None,
        }
    }
}

impl TokenCacheInner {
    fn cached(&mut self, scope: &PullScope, endpoint: Option<&Url>) -> Option<Arc<PullToken>> {
        let entries = self.entries.get_mut(scope)?;
        let entry = match endpoint {
            Some(endpoint) => entries
                .iter_mut()
                .find(|entry| entry.endpoint() == endpoint),
            None => entries.last_mut(),
        }?;
        let CachedToken::Token(token) = entry else {
            return None;
        };
        if token.is_fresh(Instant::now()) {
            return Some(token.clone());
        }
        *entry = CachedToken::Endpoint(token.endpoint.clone());
        None
    }

    fn invalidate(&mut self, scope: &PullScope, rejected: &Arc<PullToken>) {
        if let Some(entries) = self.entries.get_mut(scope)
            && let Some(entry) = entries.iter_mut().find(
                |entry| matches!(entry, CachedToken::Token(token) if Arc::ptr_eq(token, rejected)),
            )
        {
            *entry = CachedToken::Endpoint(rejected.endpoint.clone());
        }
    }

    fn last_endpoint(&self, scope: &PullScope) -> Option<Url> {
        Some(self.entries.get(scope)?.last()?.endpoint().clone())
    }

    fn insert(&mut self, scope: &PullScope, token: &Arc<PullToken>) {
        let key_bytes = scope.origin.len()
            + scope.repo.len()
            + scope.identity.as_ref().map_or(0, String::len)
            + token.endpoint.as_str().len();
        if key_bytes > MAX_CACHED_ENTRY_BYTES {
            return;
        }
        let entry = if token.is_fresh(Instant::now())
            && key_bytes + token.header.as_bytes().len() <= MAX_CACHED_ENTRY_BYTES
        {
            CachedToken::Token(token.clone())
        } else {
            CachedToken::Endpoint(token.endpoint.clone())
        };
        if let Some(entries) = self.entries.get_mut(scope)
            && let Some(index) = entries
                .iter()
                .position(|entry| entry.endpoint() == &token.endpoint)
        {
            entries.remove(index);
            entries.push(entry);
            return;
        }
        if self.entry_count == MAX_CACHED_TOKENS {
            let (old_scope, index) = self
                .entries
                .iter()
                .flat_map(|(scope, entries)| {
                    entries
                        .iter()
                        .enumerate()
                        .map(move |(index, entry)| (scope, index, entry.expiry()))
                })
                .min_by_key(|&(_, _, expires_at)| expires_at)
                .map(|(scope, index, _)| (scope.clone(), index))
                .expect("a full token cache has an eviction candidate");
            let entries = self.entries.get_mut(&old_scope).unwrap();
            entries.remove(index);
            if entries.is_empty() {
                self.entries.remove(&old_scope);
            }
            self.entry_count -= 1;
        }
        self.entries.entry(scope.clone()).or_default().push(entry);
        self.entry_count += 1;
    }
}

struct Flight<'a> {
    cache: &'a Mutex<TokenCacheInner>,
    key: &'a FlightKey,
    result: Option<watch::Sender<Option<PullResult>>>,
}

enum JoinedFlight<'a> {
    Owner(Flight<'a>),
    Follower(FlightResult),
}

impl Flight<'_> {
    fn complete(mut self, result: PullResult) -> PullResult {
        let mut cache = self.cache.lock().unwrap();
        if let (FlightKey::Exchange(scope, _), Ok(Some(token))) = (self.key, &result) {
            cache.insert(scope, token);
        }
        self.result
            .take()
            .unwrap()
            .send_replace(Some(result.clone()));
        cache.flights.remove(self.key);
        result
    }
}

impl Drop for Flight<'_> {
    fn drop(&mut self) {
        if self.result.is_some() {
            self.cache.lock().unwrap().flights.remove(self.key);
        }
    }
}

impl TokenCache {
    async fn fetch<Fut: Future<Output = PullResult>>(
        &self,
        key: FlightKey,
        rejected: Option<&Arc<PullToken>>,
        fetch: impl FnOnce() -> Fut,
    ) -> PullResult {
        let (scope, endpoint) = match &key {
            FlightKey::Probe(scope) => (scope, None),
            FlightKey::Exchange(scope, endpoint) => (scope, Some(endpoint)),
        };
        loop {
            let flight = {
                let mut cache = self.inner.lock().unwrap();
                if let Some(rejected) = rejected {
                    cache.invalidate(scope, rejected);
                }
                if let Some(token) = cache.cached(scope, endpoint) {
                    return Ok(Some(token));
                }
                match cache.flights.get(&key) {
                    Some(result) => JoinedFlight::Follower(result.clone()),
                    None => {
                        let (sender, receiver) = watch::channel(None);
                        cache.flights.insert(key.clone(), receiver);
                        JoinedFlight::Owner(Flight {
                            cache: &self.inner,
                            key: &key,
                            result: Some(sender),
                        })
                    }
                }
            };
            match flight {
                JoinedFlight::Follower(mut result) => {
                    if let Ok(result) = result.wait_for(Option::is_some).await {
                        return result.as_ref().unwrap().clone();
                    }
                    // The owner was cancelled. One of the waiters can retry the exchange.
                }
                JoinedFlight::Owner(leader) => return leader.complete(fetch().await),
            }
        }
    }
}

impl Proxy<'_> {
    /// Base headers for requests whose bodies the proxy reads itself. The client's
    /// `Accept-Encoding` is dropped because the proxy does not decompress.
    fn internal_headers(&self) -> HeaderMap {
        let mut headers = self.base_headers.clone();
        headers.remove(ACCEPT_ENCODING);
        headers
    }

    pub(super) async fn pull_token(&self, repo: &str) -> PullResult {
        let Some(scope) = self.pull_scope(repo) else {
            return Ok(None);
        };
        if self.hub {
            return self
                .exchange_pull_token(&scope, self.hub_endpoint(repo)?, None)
                .await;
        }
        self.state
            .tokens
            .fetch(FlightKey::Probe(scope.clone()), None, || async {
                let remembered = self
                    .state
                    .tokens
                    .inner
                    .lock()
                    .unwrap()
                    .last_endpoint(&scope);
                if let Some(endpoint) = remembered {
                    return self.exchange_pull_token(&scope, endpoint, None).await;
                }
                let url = Url::parse(&format!("{}/v2/", scope.origin))?;
                let probe = self
                    .send(
                        &self.state.client,
                        Method::GET,
                        url,
                        self.internal_headers(),
                    )
                    .await?;
                let endpoint = bearer_challenge(probe.headers())
                    .and_then(Challenge::from_header)
                    .and_then(|challenge| challenge.token_url(repo));
                drop(probe);
                match endpoint {
                    Some(endpoint) => self.exchange_pull_token(&scope, endpoint, None).await,
                    None => Ok(self.state.tokens.inner.lock().unwrap().cached(&scope, None)),
                }
            })
            .await
    }

    pub(super) async fn refresh_pull_token(
        &self,
        repo: &str,
        rejected: Option<&Arc<PullToken>>,
        challenge: Option<&HeaderValue>,
    ) -> PullResult {
        let Some(scope) = self.pull_scope(repo) else {
            return Ok(None);
        };
        let challenge = challenge
            .and_then(Challenge::from_header)
            .and_then(|challenge| challenge.token_url(repo));
        let endpoint = if self.hub {
            let endpoint = self.hub_endpoint(repo)?;
            if rejected.is_none() && challenge.is_none() {
                return Ok(self
                    .state
                    .tokens
                    .inner
                    .lock()
                    .unwrap()
                    .cached(&scope, Some(&endpoint)));
            }
            endpoint
        } else if let Some(endpoint) = challenge {
            endpoint
        } else if let Some(rejected) = rejected {
            rejected.endpoint.clone()
        } else {
            return Ok(self.state.tokens.inner.lock().unwrap().cached(&scope, None));
        };
        self.exchange_pull_token(&scope, endpoint, rejected).await
    }

    pub(super) fn invalidate_pull_token(&self, repo: &str, rejected: &Arc<PullToken>) {
        if let Some(scope) = self.pull_scope(repo) {
            self.state
                .tokens
                .inner
                .lock()
                .unwrap()
                .invalidate(&scope, rejected);
        }
    }

    fn pull_scope(&self, repo: &str) -> Option<PullScope> {
        // These characters delimit repositories, actions and additional scopes.
        if repo.is_empty()
            || repo
                .bytes()
                .any(|byte| byte == b':' || byte.is_ascii_whitespace())
        {
            return None;
        }
        Some(PullScope {
            origin: self.registry_origin(),
            repo: repo.to_owned(),
            identity: self
                .pull_credential()
                .map(|credential| credential.identity().to_owned()),
        })
    }

    fn hub_endpoint(&self, repo: &str) -> Result<Url, UpstreamError> {
        let mut url = Url::parse(&self.state.config.auth_url)?;
        url.path_segments_mut()
            .map_err(|()| UpstreamError::Failed("invalid Docker Hub auth URL".into()))?
            .pop_if_empty()
            .push("token");
        url.set_fragment(None);
        set_query_param(&mut url, "service", "registry.docker.io");
        set_query_param(&mut url, "scope", &format!("repository:{repo}:pull"));
        Ok(url)
    }

    async fn exchange_pull_token(
        &self,
        scope: &PullScope,
        endpoint: Url,
        rejected: Option<&Arc<PullToken>>,
    ) -> PullResult {
        self.state
            .tokens
            .fetch(
                FlightKey::Exchange(scope.clone(), endpoint.clone()),
                rejected,
                || async move {
                    match self.request_pull_token(endpoint).await {
                        Err(_) if !self.hub && self.pull_credential().is_none() => Ok(None),
                        result => result,
                    }
                },
            )
            .await
    }

    async fn request_pull_token(&self, endpoint: Url) -> PullResult {
        let credential = self.pull_credential();
        let mut headers = self.internal_headers();
        let client = if let Some(credential) = credential {
            let upstream = Url::parse(&self.registry_origin())?;
            let docker_hub_auth = self.hub
                && endpoint.host_str() == Some("auth.docker.io")
                && endpoint.port().is_none();
            if upstream.scheme() != "https"
                || endpoint.scheme() != "https"
                || !endpoint.username().is_empty()
                || endpoint.password().is_some()
                || !(endpoint.origin() == upstream.origin()
                    || docker_hub_auth
                    || credential.trusts_realm(&endpoint))
            {
                return Err(UpstreamError::AccessDenied(
                    "untrusted upstream token service",
                ));
            }
            headers.insert(AUTHORIZATION, credential.authorization().clone());
            &self.state.token_client
        } else {
            &self.state.client
        };
        let response = self
            .send(client, Method::GET, endpoint.clone(), headers)
            .await
            .map_err(|err| {
                if credential.is_some() {
                    err.without_url()
                } else {
                    err
                }
            })?;
        let success = response.status().is_success();
        if credential.is_some() && !success {
            return Err(match response.status() {
                StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => UpstreamError::AccessDenied(
                    "upstream token service rejected configured credentials",
                ),
                status => {
                    UpstreamError::Failed(format!("upstream token service returned {status}"))
                }
            });
        }
        if !self.hub && !success {
            return Ok(None);
        }
        // Hub's direct exchange reports malformed response bodies as upstream errors.
        let body = response.bytes().await.map_err(|err| {
            if credential.is_some() {
                err.without_url()
            } else {
                err
            }
        })?;
        let json = serde_json::from_slice(&body)?;
        let header = bearer_from_json(&json).filter(|_| success);
        if credential.is_some() && header.is_none() {
            return Err(UpstreamError::Failed(
                "upstream token service returned no usable token".into(),
            ));
        }
        Ok(header.map(|header| {
            Arc::new(PullToken {
                header,
                endpoint,
                expires_at: token_ttl(&json, SystemTime::now())
                    .and_then(|ttl| Instant::now().checked_add(ttl)),
            })
        }))
    }
}

#[derive(Debug, PartialEq, Eq)]
struct Challenge {
    realm: String,
    service: Option<String>,
}

pub(super) fn bearer_challenge(headers: &HeaderMap) -> Option<&HeaderValue> {
    headers.get_all(WWW_AUTHENTICATE).iter().find(|header| {
        Challenge::from_header(header).is_some_and(|challenge| challenge.realm_url().is_some())
    })
}

pub(super) fn has_basic_challenge(headers: &HeaderMap) -> bool {
    headers
        .get_all(WWW_AUTHENTICATE)
        .iter()
        .filter_map(|header| header.to_str().ok())
        .any(|header| {
            challenge_parts(header)
                .filter_map(scheme_and_params)
                .any(|(scheme, _)| scheme.eq_ignore_ascii_case("basic"))
        })
}

fn challenge_parts(header: &str) -> impl Iterator<Item = &str> {
    let mut quoted = false;
    let mut escaped = false;
    header
        .split(move |ch: char| {
            if escaped {
                escaped = false;
            } else if quoted && ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                quoted = !quoted;
            }
            ch == ',' && !quoted
        })
        .map(str::trim)
}

fn scheme_and_params(part: &str) -> Option<(&str, &str)> {
    part.split_once(|ch: char| ch.is_ascii_whitespace())
        .filter(|(name, rest)| !name.contains('=') && !rest.trim_start().starts_with('='))
}

impl Challenge {
    fn from_header(header: &HeaderValue) -> Option<Self> {
        Self::parse(std::str::from_utf8(header.as_bytes()).ok()?)
    }

    fn parse(header: &str) -> Option<Self> {
        let mut params = None;
        for part in challenge_parts(header) {
            match scheme_and_params(part) {
                Some(_) if params.is_some() => break,
                Some((name, rest)) if name.eq_ignore_ascii_case("bearer") => {
                    params = Some(quoted_params(rest));
                }
                None => {
                    if let Some(params) = &mut params {
                        params.extend(quoted_params(part));
                    }
                }
                Some(_) => {}
            }
        }
        let mut params = params?;
        Some(Challenge {
            realm: params.remove("realm")?.to_string(),
            service: params.remove("service").map(str::to_string),
        })
    }

    fn realm_url(&self) -> Option<Url> {
        let (_, target) = self.realm.split_once("://")?;
        let authority = target.split(['/', '?', '#', '\\']).next()?;
        if authority.is_empty() || authority.contains('@') {
            return None;
        }
        let mut url = Url::parse(&self.realm).ok()?;
        if !matches!(url.scheme(), "http" | "https")
            || url.host_str().is_none()
            || !url.username().is_empty()
            || url.password().is_some()
        {
            return None;
        }
        url.set_fragment(None);
        Some(url)
    }

    fn token_url(&self, repo: &str) -> Option<Url> {
        let mut url = self.realm_url()?;
        if let Some(service) = &self.service {
            set_query_param(&mut url, "service", service);
        }
        set_query_param(&mut url, "scope", &format!("repository:{repo}:pull"));
        Some(url)
    }
}

/// Reads non-empty quoted challenge parameters.
fn quoted_params(text: &str) -> HashMap<&str, &str> {
    let bytes = text.as_bytes();
    let is_word = |byte: u8| byte.is_ascii_alphanumeric() || byte == b'_';
    let mut params = HashMap::new();
    let mut index = 0;
    while index < bytes.len() {
        if !is_word(bytes[index]) {
            index += 1;
            continue;
        }
        let key_start = index;
        while index < bytes.len() && is_word(bytes[index]) {
            index += 1;
        }
        let key = &text[key_start..index];
        let Some(after_key) = text[index..].strip_prefix("=\"") else {
            continue;
        };
        let value_start = index + 2;
        let Some(length) = after_key.find('"') else {
            break;
        };
        if length == 0 {
            index = value_start;
            continue;
        }
        params.insert(key, &text[value_start..value_start + length]);
        index = value_start + length + 1;
    }
    params
}

/// Replaces all occurrences of a form parameter while preserving the other query bytes.
fn set_query_param(url: &mut Url, name: &str, value: &str) {
    let pair = form_urlencoded::Serializer::new(String::new())
        .append_pair(name, value)
        .finish();
    let mut replaced = false;
    let mut pairs = Vec::new();
    if let Some(query) = url.query().filter(|query| !query.is_empty()) {
        for current in query.split('&') {
            if !form_urlencoded::parse(current.as_bytes())
                .next()
                .is_some_and(|(key, _)| key == name)
            {
                pairs.push(current);
            } else if !replaced {
                pairs.push(pair.as_str());
                replaced = true;
            }
        }
    }
    if !replaced {
        pairs.push(&pair);
    }
    url.set_query(Some(&pairs.join("&")));
}

/// Extracts `token`, else `access_token`, as a ready `Bearer` header value.
fn bearer_from_json(json: &serde_json::Value) -> Option<HeaderValue> {
    let mut header = ["token", "access_token"]
        .into_iter()
        .find_map(|key| json.get(key)?.as_str().filter(|token| !token.is_empty()))
        .and_then(|token| HeaderValue::try_from(format!("Bearer {token}")).ok())?;
    header.set_sensitive(true);
    Some(header)
}

fn token_ttl(json: &serde_json::Value, now: SystemTime) -> Option<Duration> {
    let ttl = match json.get("expires_in") {
        Some(value) => Duration::from_secs(value.as_u64()?),
        None => DEFAULT_TOKEN_TTL,
    };
    let Some(issued_at) = json.get("issued_at") else {
        return Some(ttl);
    };
    let issued_at = chrono::DateTime::parse_from_rfc3339(issued_at.as_str()?).ok()?;
    let age = now.duration_since(issued_at.into()).unwrap_or_default();
    Some(ttl.saturating_sub(age))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn challenge(header: &str) -> Option<Challenge> {
        Challenge::parse(header)
    }

    #[test]
    fn parses_bearer_challenges() {
        assert_eq!(
            challenge(
                r#"Bearer realm="https://ghcr.io/token",service="ghcr.io",scope="repository:user/image:pull""#
            ),
            Some(Challenge {
                realm: "https://ghcr.io/token".into(),
                service: Some("ghcr.io".into()),
            })
        );
        assert_eq!(
            challenge("Basic realm=\"x\", bearer\trealm=\"https://auth.test/t\", service=\"\""),
            Some(Challenge {
                realm: "https://auth.test/t".into(),
                service: None,
            })
        );
    }

    #[test]
    fn rejects_challenges_without_bearer_or_realm() {
        assert_eq!(challenge(r#"Basic realm="Registry""#), None);
        assert_eq!(challenge(r#"Bearer,realm="https://auth.test""#), None);
        assert_eq!(challenge(r#"Bearer service="registry""#), None);
        assert_eq!(challenge(r#"Bearer realm=unquoted"#), None);
        assert_eq!(challenge(r#"Bearer realm="unterminated"#), None);
        assert_eq!(challenge(""), None);
    }

    #[test]
    fn builds_token_urls_with_form_encoding() {
        let parsed = challenge(r#"Bearer realm="https://auth.test/token?scope=old&sig=%2f%20&flag&%73cope=dup",service="registry.test",scope="repository:other:pull,push""#).unwrap();
        assert_eq!(
            parsed.token_url("user/image").unwrap().as_str(),
            "https://auth.test/token?scope=repository%3Auser%2Fimage%3Apull&sig=%2f%20&flag&service=registry.test"
        );
        let parsed =
            challenge(r#"Bearer realm="https://auth.test/token?service=realm-service""#).unwrap();
        assert_eq!(
            parsed.token_url("image").unwrap().as_str(),
            "https://auth.test/token?service=realm-service&scope=repository%3Aimage%3Apull"
        );
    }

    #[test]
    fn selects_usable_bearer_challenge_from_multiple_headers() {
        let mut headers = HeaderMap::new();
        for realm in [
            "/relative",
            "https:///token",
            "https:/token",
            "https://@auth.test/token",
            "https://user@auth.test/token",
            "https://:pass@auth.test/token",
            "ftp://auth.test/token",
        ] {
            let header = HeaderValue::from_str(&format!(r#"Bearer realm="{realm}""#)).unwrap();
            assert!(
                Challenge::from_header(&header)
                    .unwrap()
                    .token_url("image")
                    .is_none()
            );
            headers.append(WWW_AUTHENTICATE, header);
        }
        headers.append(
            WWW_AUTHENTICATE,
            HeaderValue::from_static(r#"Basic realm="Bearer fake""#),
        );
        assert!(bearer_challenge(&headers).is_none());
        let valid = HeaderValue::from_static(
            r#"Bearer realm="https://auth.test/token", Basic realm="other""#,
        );
        headers.append(WWW_AUTHENTICATE, valid.clone());
        assert_eq!(bearer_challenge(&headers), Some(&valid));
    }

    #[test]
    fn reads_tokens_from_json() {
        use serde_json::json;

        assert_eq!(
            bearer_from_json(&json!({"token": "abc", "access_token": "def"})).unwrap(),
            "Bearer abc"
        );
        assert_eq!(
            bearer_from_json(&json!({"token": "", "access_token": "def"})).unwrap(),
            "Bearer def"
        );
        assert_eq!(bearer_from_json(&json!({"other": 1})), None);
        assert_eq!(bearer_from_json(&json!([])), None);
        assert_eq!(bearer_from_json(&json!({"token": "bad\nvalue"})), None);
    }

    #[test]
    fn derives_ttl_from_optional_expiry_metadata() {
        use serde_json::json;

        let now = SystemTime::UNIX_EPOCH + Duration::from_millis(1_735_689_610_250);
        assert_eq!(token_ttl(&json!({}), now), Some(Duration::from_secs(60)));
        assert_eq!(
            token_ttl(&json!({"expires_in": 0}), now),
            Some(Duration::ZERO)
        );
        assert_eq!(token_ttl(&json!({"expires_in": -1}), now), None);
        assert_eq!(token_ttl(&json!({"issued_at": "bad timestamp"}), now), None);
        assert_eq!(
            token_ttl(
                &json!({"expires_in": 40, "issued_at": "2025-01-01T01:00:00.500+01:00"}),
                now
            ),
            Some(Duration::from_millis(30_250))
        );
        assert_eq!(
            token_ttl(
                &json!({"expires_in": 10, "issued_at": "2025-01-01T00:00:00Z"}),
                now
            ),
            Some(Duration::ZERO)
        );
        assert_eq!(
            token_ttl(&json!({"issued_at": "2025-01-01T00:00:20Z"}), now),
            Some(Duration::from_secs(60))
        );
    }

    fn cache_scope() -> PullScope {
        PullScope {
            origin: "https://registry.test".into(),
            repo: "user/image".into(),
            identity: None,
        }
    }

    fn cache_token(endpoint: &str, ttl: Duration) -> Arc<PullToken> {
        Arc::new(PullToken {
            endpoint: Url::parse(endpoint).unwrap(),
            header: HeaderValue::from_static("Bearer same-token"),
            expires_at: Instant::now().checked_add(ttl),
        })
    }

    #[test]
    fn isolates_tokens_by_upstream_scope_and_issuer_and_invalidates_by_generation() {
        let scope = cache_scope();
        let mut cache = TokenCacheInner::default();
        let token = cache_token(
            "https://auth.test/token?service=original",
            DEFAULT_TOKEN_TTL,
        );
        let other = cache_token("https://auth.test/token?service=other", DEFAULT_TOKEN_TTL);
        let fresh = cache_token(token.endpoint.as_str(), DEFAULT_TOKEN_TTL);
        cache.insert(&scope, &token);
        cache.insert(&scope, &other);
        let upstream = PullScope {
            origin: "https://another.test".into(),
            ..scope.clone()
        };
        let repo = PullScope {
            repo: "other-image".into(),
            ..scope.clone()
        };
        let authenticated = PullScope {
            identity: Some("mirror-account".into()),
            ..scope.clone()
        };
        assert!(cache.cached(&upstream, Some(&token.endpoint)).is_none());
        assert!(cache.cached(&repo, Some(&token.endpoint)).is_none());
        assert!(
            cache
                .cached(&authenticated, Some(&token.endpoint))
                .is_none()
        );

        cache.invalidate(&scope, &token);
        cache.insert(&scope, &fresh);
        cache.invalidate(&scope, &token);
        assert!(Arc::ptr_eq(
            &cache.cached(&scope, Some(&token.endpoint)).unwrap(),
            &fresh
        ));
        assert!(Arc::ptr_eq(
            &cache.cached(&scope, Some(&other.endpoint)).unwrap(),
            &other
        ));

        cache.invalidate(&scope, &fresh);
        assert!(cache.cached(&scope, None).is_none());
        assert_eq!(cache.last_endpoint(&scope), Some(fresh.endpoint.clone()));
    }

    #[test]
    fn bounds_cache_and_keeps_expired_endpoint_without_token() {
        let mut cache = TokenCacheInner::default();
        let scope = cache_scope();
        let expired = cache_token("https://auth.test/token?nonce=old", Duration::ZERO);
        cache.insert(&scope, &expired);
        assert!(cache.cached(&scope, None).is_none());
        assert_eq!(cache.last_endpoint(&scope), Some(expired.endpoint.clone()));
        let token = cache_token("https://auth.test/token", DEFAULT_TOKEN_TTL);
        for index in 0..MAX_CACHED_TOKENS {
            let scope = PullScope {
                repo: format!("image{index}"),
                ..scope.clone()
            };
            cache.insert(&scope, &token);
        }
        assert_eq!(cache.entry_count, MAX_CACHED_TOKENS);
        assert_eq!(cache.entries.len(), MAX_CACHED_TOKENS);
        assert!(cache.last_endpoint(&scope).is_none());
    }

    async fn poll_pending(mut future: std::pin::Pin<&mut impl Future>) {
        std::future::poll_fn(|cx| {
            assert!(future.as_mut().poll(cx).is_pending());
            std::task::Poll::Ready(())
        })
        .await;
    }

    #[tokio::test]
    async fn shares_exchange_failure_and_allows_later_success() {
        let cache = TokenCache::default();
        let scope = cache_scope();
        let fresh = cache_token("https://auth.test/token", DEFAULT_TOKEN_TTL);
        let key = FlightKey::Exchange(scope.clone(), fresh.endpoint.clone());
        let (release, gate) = tokio::sync::oneshot::channel();
        let mut leader = Box::pin(cache.fetch(key.clone(), None, || async {
            gate.await.unwrap();
            Err(UpstreamError::Failed("issuer failure".into()))
        }));
        let mut follower = Box::pin(cache.fetch(key.clone(), None, || async {
            panic!("follower attempted a duplicate exchange");
        }));
        poll_pending(leader.as_mut()).await;
        poll_pending(follower.as_mut()).await;
        release.send(()).unwrap();
        let (leader, follower) = tokio::join!(leader, follower);
        for result in [leader, follower] {
            assert!(
                matches!(result, Err(UpstreamError::Failed(message)) if message == "issuer failure")
            );
        }
        let result = cache
            .fetch(key, None, || async { Ok(Some(fresh.clone())) })
            .await
            .unwrap()
            .unwrap();
        assert!(Arc::ptr_eq(&fresh, &result));
    }

    #[tokio::test]
    async fn cancelled_refresh_hands_off_and_late_rejection_reuses_fresh_token() {
        let cache = TokenCache::default();
        let scope = cache_scope();
        let rejected = cache_token("https://auth.test/token", DEFAULT_TOKEN_TTL);
        let fresh = cache_token(rejected.endpoint.as_str(), DEFAULT_TOKEN_TTL);
        let key = FlightKey::Exchange(scope.clone(), rejected.endpoint.clone());
        cache.inner.lock().unwrap().insert(&scope, &rejected);
        let mut leader = Box::pin(cache.fetch(key.clone(), Some(&rejected), std::future::pending));
        let mut follower = Box::pin(cache.fetch(key.clone(), Some(&rejected), || async {
            Ok(Some(fresh.clone()))
        }));
        poll_pending(leader.as_mut()).await;
        poll_pending(follower.as_mut()).await;
        drop(leader);
        assert!(Arc::ptr_eq(&follower.await.unwrap().unwrap(), &fresh));
        let reused = cache
            .fetch(key, Some(&rejected), || async {
                panic!("late rejection removed a newer generation");
            })
            .await
            .unwrap()
            .unwrap();
        assert!(Arc::ptr_eq(&reused, &fresh));
    }
}
