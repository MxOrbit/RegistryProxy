use std::{
    collections::BTreeMap,
    path::PathBuf,
    time::{Duration, Instant},
};

mod bridge;
mod ha;
mod upstream_auth;

pub(crate) use bridge::{BridgeConfig, BridgeEndpoint, BridgeGroup};
pub use ha::HaConfig;
use upstream_auth::UpstreamAuth;
pub(crate) use upstream_auth::UpstreamCredential;

pub const DOCKER_HUB: &str = "registry-1.docker.io";

#[derive(Debug)]
pub(crate) enum TargetError {
    InvalidHost,
    NoBridgeGroup,
    NotAllowed(String),
}

const DEFAULT_ROUTES: &[(&str, &str)] = &[
    ("quay", "quay.io"),
    ("gcr", "gcr.io"),
    ("k8s-gcr", "k8s.gcr.io"),
    ("k8s", "registry.k8s.io"),
    ("ghcr", "ghcr.io"),
    ("cloudsmith", "docker.cloudsmith.io"),
    ("nvcr", "nvcr.io"),
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Single,
    Route,
}

impl Mode {
    pub fn as_str(self) -> &'static str {
        match self {
            Mode::Single => "single",
            Mode::Route => "route",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AuthMode {
    NoAuth,
    Basic { user: String, pass: String },
}

impl AuthMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            AuthMode::NoAuth => "noauth",
            AuthMode::Basic { .. } => "basic",
        }
    }
}

#[derive(Clone, Debug)]
pub struct CacheConfig {
    pub dir: PathBuf,
    pub ha: Option<HaConfig>,
    pub temp_max_size: Option<u64>,
    pub temp_min_free: Option<u64>,
    pub threshold: Option<Threshold>,
    pub ttl: Option<Duration>,
    pub gc_interval: Duration,
}

impl CacheConfig {
    fn from_lookup(
        var: &impl Fn(&str) -> Option<String>,
        port: u16,
    ) -> Result<Option<Self>, String> {
        let mode = var("CACHE_MODE").map(|value| value.to_ascii_lowercase());
        let dir = var("CACHE_DIR");
        let use_ha = match mode.as_deref() {
            Some("none") => return Ok(None),
            None if dir.is_none() => return Ok(None),
            None | Some("local") => false,
            Some("ha") => true,
            Some(_) => return Err("invalid CACHE_MODE, expected none, local or ha".into()),
        };
        let dir = dir
            .filter(|value| !value.trim().is_empty())
            .ok_or("CACHE_DIR is required for local or ha cache mode")?;
        let threshold = var("CACHE_GC_THRESHOLD")
            .map(|raw| parse_threshold(&raw))
            .transpose()?;
        if use_ha {
            match threshold {
                Some(Threshold::Percent { .. }) => {
                    return Err("CACHE_GC_THRESHOLD percentages require local cache mode".into());
                }
                Some(Threshold::Bytes { high, .. }) if high > i64::MAX as u64 => {
                    return Err("CACHE_GC_THRESHOLD exceeds the HA byte range".into());
                }
                _ => {}
            }
        }
        let temp_size = |name: &str| {
            var(name)
                .map(|raw| parse_size(&raw).ok_or_else(|| format!("invalid {name} {raw:?}")))
                .transpose()
        };
        let interval = if use_ha {
            ha::parse_interval
        } else {
            parse_duration
        };
        Ok(Some(Self {
            dir: PathBuf::from(dir),
            ha: if use_ha {
                Some(HaConfig::from_lookup(var, port)?)
            } else {
                None
            },
            temp_max_size: temp_size("CACHE_TEMP_MAX_SIZE")?,
            temp_min_free: temp_size("CACHE_TEMP_MIN_FREE")?,
            threshold,
            ttl: var("CACHE_TTL")
                .map(|raw| interval("CACHE_TTL", &raw))
                .transpose()?,
            gc_interval: match var("CACHE_GC_INTERVAL") {
                Some(raw) => interval("CACHE_GC_INTERVAL", &raw)?,
                None => Duration::from_secs(300),
            },
        }))
    }
}

/// `CACHE_GC_THRESHOLD`: collection starts above `high` and removes blobs down to `low`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Threshold {
    /// Total size of the cached blobs, in bytes.
    Bytes { low: u64, high: u64 },
    /// Usage of the file system holding `CACHE_DIR`, in percent.
    Percent { low: f64, high: f64 },
}

#[derive(Clone, Debug)]
pub struct Config {
    pub port: u16,
    pub mode: Mode,
    pub upstream: String,
    pub routes: BTreeMap<String, String>,
    pub blocked_ua: Vec<String>,
    pub auth_url: String,
    pub auth: AuthMode,
    upstream_auth: UpstreamAuth,
    pub(crate) bridge: Option<BridgeConfig>,
    pub cache: Option<CacheConfig>,
    /// Scheme used to reach upstream registries. Always `https` in production;
    /// integration tests switch it to `http` to talk to local mock servers.
    pub upstream_scheme: String,
}

impl Config {
    pub fn from_env() -> Result<Self, String> {
        for name in [
            "BRIDGE_CONFIG",
            "BRIDGE_CONFIG_FILE",
            "BRIDGE_AUTH",
            "BRIDGE_AUTH_FILE",
        ] {
            if matches!(std::env::var(name), Err(std::env::VarError::NotUnicode(_))) {
                return Err(format!("{name} must be valid UTF-8"));
            }
        }
        Self::from_lookup(|name| std::env::var(name).ok())
    }

    /// Legacy variables treat empty values as unset. Explicit Bridge inputs
    /// must be valid even when the corresponding variable is empty.
    pub fn from_lookup(get: impl Fn(&str) -> Option<String>) -> Result<Self, String> {
        let var = |name: &str| get(name).filter(|value| !value.is_empty());

        let port = match var("PORT") {
            Some(raw) => raw
                .trim()
                .parse::<u16>()
                .map_err(|_| format!("invalid PORT {raw:?}"))?,
            None => 3000,
        };

        let mode = match var("MODE").map(|m| m.to_ascii_lowercase()).as_deref() {
            None | Some("single") => Mode::Single,
            Some("route") => Mode::Route,
            Some(other) => return Err(format!("invalid MODE {other:?}, expected single or route")),
        };

        let bridge = BridgeConfig::from_lookup(&get)?;
        let registry = |name: &str, value: String| {
            if bridge.is_some() {
                bridge::registry(&value)
                    .ok_or_else(|| format!("{name} must be a registry host with an optional port"))
            } else {
                validate_host(name, &value)?;
                Ok(value)
            }
        };
        let upstream = registry(
            "UPSTREAM",
            var("UPSTREAM").unwrap_or_else(|| DOCKER_HUB.to_string()),
        )?;

        let mut routes: BTreeMap<String, String> = DEFAULT_ROUTES
            .iter()
            .map(|(prefix, host)| (prefix.to_string(), host.to_string()))
            .collect();
        if let Some(raw) = var("ROUTES") {
            let value: serde_json::Value = serde_json::from_str(&raw)
                .map_err(|err| format!("failed to parse ROUTES: {err}"))?;
            let object = value
                .as_object()
                .ok_or_else(|| "ROUTES must be a JSON object".to_string())?;
            for (prefix, host) in object {
                let host = host
                    .as_str()
                    .ok_or_else(|| format!("ROUTES[{prefix:?}] must be a string"))?;
                let host = registry(&format!("ROUTES[{prefix:?}]"), host.to_owned())?;
                routes.insert(prefix.to_ascii_lowercase(), host);
            }
        }

        let blocked_ua = var("BLOCKED_UA")
            .unwrap_or_else(|| "netcraft".to_string())
            .split(|c: char| c.is_whitespace() || c == ',' || c == '|')
            .filter(|item| !item.is_empty())
            .map(|item| item.to_lowercase())
            .collect();

        let auth_url = var("AUTH_URL")
            .unwrap_or_else(|| "https://auth.docker.io".to_string())
            .trim_end_matches('/')
            .to_string();
        match reqwest::Url::parse(&auth_url) {
            Ok(url)
                if matches!(url.scheme(), "http" | "https")
                    && url.host_str().is_some()
                    && url.username().is_empty()
                    && url.password().is_none()
                    && url.query().is_none()
                    && url.fragment().is_none() => {}
            _ => {
                return Err(
                    "AUTH_URL must be an HTTP(S) URL without credentials, query or fragment"
                        .to_string(),
                );
            }
        }

        let auth = match var("AUTH_MODE").map(|m| m.to_ascii_lowercase()).as_deref() {
            None | Some("noauth") => AuthMode::NoAuth,
            Some("basic") => match (var("AUTH_USER"), var("AUTH_PASS")) {
                (Some(user), Some(pass)) => AuthMode::Basic { user, pass },
                _ => {
                    return Err("AUTH_MODE=basic but AUTH_USER or AUTH_PASS is not set".to_string());
                }
            },
            Some(other) => {
                return Err(format!(
                    "invalid AUTH_MODE {other:?}, expected noauth or basic"
                ));
            }
        };

        let upstream_auth = var("UPSTREAM_AUTH_FILE")
            .map(|path| UpstreamAuth::load(&path))
            .transpose()?
            .unwrap_or_default();

        let cache = CacheConfig::from_lookup(&var, port)?;

        Ok(Config {
            port,
            mode,
            upstream,
            routes,
            blocked_ua,
            auth_url,
            auth,
            upstream_auth,
            bridge,
            cache,
            upstream_scheme: "https".to_string(),
        })
    }

    pub fn has_upstream_auth(&self) -> bool {
        !self.upstream_auth.is_empty()
    }

    pub(crate) fn upstream_credential(&self, upstream: &str) -> Option<&UpstreamCredential> {
        self.upstream_auth.credential(upstream)
    }

    /// Picks the upstream registry for a request.
    ///
    /// Order: `ns` query parameter, then (route mode only) the first label of the
    /// `hubhost` query parameter or the request host, then `UPSTREAM`.
    /// In Bridge mode even a configured route or fallback needs a matching group.
    pub fn resolve_upstream(
        &self,
        query: Option<&str>,
        host: Option<&str>,
    ) -> Result<String, String> {
        self.resolve_target(query, host, false)
            .map_err(|error| match error {
                TargetError::InvalidHost => "invalid registry host".into(),
                TargetError::NoBridgeGroup => "no matching bridge group".into(),
                TargetError::NotAllowed(ns) => ns,
            })
    }

    pub(crate) fn resolve_target(
        &self,
        query: Option<&str>,
        host: Option<&str>,
        peer: bool,
    ) -> Result<String, TargetError> {
        let mut ns = None;
        let mut hubhost = None;
        for (key, value) in form_urlencoded::parse(query.unwrap_or("").as_bytes()) {
            match key.as_ref() {
                "ns" if ns.is_none() => ns = Some(value.into_owned()),
                "hubhost" if hubhost.is_none() => hubhost = Some(value.into_owned()),
                _ => {}
            }
        }

        let target = if let Some(ns) = ns.filter(|value| !value.is_empty()) {
            if self.bridge.is_some() {
                bridge::registry(&ns).ok_or(TargetError::InvalidHost)?
            } else {
                let target = if ns.eq_ignore_ascii_case("docker.io") {
                    DOCKER_HUB.to_string()
                } else {
                    ns.to_ascii_lowercase()
                };
                if self.is_allowed_upstream(&target) {
                    return Ok(target);
                }
                if peer && let Some(host) = self.peer_registry(&target) {
                    return Ok(host);
                }
                return Err(TargetError::NotAllowed(ns));
            }
        } else if self.mode == Mode::Route {
            let hostname = match hubhost.filter(|value| !value.is_empty()) {
                Some(value) => value,
                None => hostname(host.unwrap_or("")).to_string(),
            };
            let prefix = hostname
                .split('.')
                .next()
                .unwrap_or("")
                .to_ascii_lowercase();
            self.routes.get(&prefix).unwrap_or(&self.upstream).clone()
        } else {
            self.upstream.clone()
        };

        if self.bridge.is_some() && self.bridge_groups(&target).next().is_none() {
            return Err(TargetError::NoBridgeGroup);
        }
        Ok(target)
    }

    /// Iterate in declaration order using the canonical result of `resolve_upstream`.
    pub(crate) fn bridge_groups(&self, upstream: &str) -> impl Iterator<Item = &BridgeGroup> {
        let allowed = self.is_allowed_upstream(upstream);
        self.bridge
            .iter()
            .flat_map(|bridge| &bridge.groups)
            .filter(move |group| group.matches(upstream, allowed))
    }

    pub fn is_allowed_upstream(&self, host: &str) -> bool {
        host.eq_ignore_ascii_case(DOCKER_HUB)
            || host.eq_ignore_ascii_case(&self.upstream)
            || self
                .routes
                .values()
                .any(|route| route.eq_ignore_ascii_case(host))
    }

    /// A peer sends a canonical authority even if the configured allowlist
    /// still spells out :443 or uses an uncompressed IPv6 literal.
    fn peer_registry(&self, ns: &str) -> Option<String> {
        let target = bridge::registry(ns)?;
        std::iter::once(&self.upstream)
            .chain(self.routes.values())
            .find(|host| bridge::registry(host).as_ref() == Some(&target))
            .cloned()
    }
}

pub(crate) fn valid_origin(value: &str) -> bool {
    http_origin(value).is_some_and(|url| url.scheme() == "http")
}

fn http_origin(value: &str) -> Option<reqwest::Url> {
    let (scheme, authority) = value.split_once("://")?;
    if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
        return None;
    }
    let authority = authority.strip_suffix('/').unwrap_or(authority);
    if authority.is_empty()
        || authority.contains(['/', '\\', '@', '?', '#', '*', '%'])
        || authority.ends_with(':')
        || value
            .chars()
            .any(|ch| ch.is_whitespace() || ch.is_control())
    {
        return None;
    }
    let url = reqwest::Url::parse(value).ok()?;
    if url.port() == Some(0) {
        return None;
    }
    let host = url.host_str()?;
    if !host.starts_with('[') {
        let host = host.strip_suffix('.').unwrap_or(host);
        if host.len() > 253 || !host.split('.').all(valid_host_label) {
            return None;
        }
    }
    Some(url)
}

fn valid_host_label(label: &str) -> bool {
    !label.is_empty()
        && label.len() <= 63
        && !label.starts_with('-')
        && !label.ends_with('-')
        && label
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
}

fn validate_host(name: &str, value: &str) -> Result<(), String> {
    if value.contains(['/', '\\', '@', '?', '#'])
        || value.chars().any(char::is_whitespace)
        || reqwest::Url::parse(&format!("https://{value}")).is_err()
    {
        return Err(format!("{name} must be a registry host such as quay.io"));
    }
    Ok(())
}

/// `low:high` or a single value used for both; both sides are sizes or both are percentages.
fn parse_threshold(raw: &str) -> Result<Threshold, String> {
    let invalid = || format!("invalid CACHE_GC_THRESHOLD {raw:?}");
    let (low, high) = raw.split_once(':').unwrap_or((raw, raw));
    let threshold = match (low.strip_suffix('%'), high.strip_suffix('%')) {
        (Some(low), Some(high)) => Threshold::Percent {
            low: parse_percent(low).ok_or_else(invalid)?,
            high: parse_percent(high).ok_or_else(invalid)?,
        },
        (None, None) => Threshold::Bytes {
            low: parse_size(low).ok_or_else(invalid)?,
            high: parse_size(high).ok_or_else(invalid)?,
        },
        _ => return Err(invalid()),
    };
    let ordered = match threshold {
        Threshold::Bytes { low, high } => low <= high,
        Threshold::Percent { low, high } => low <= high,
    };
    if ordered {
        Ok(threshold)
    } else {
        Err(invalid())
    }
}

fn parse_percent(raw: &str) -> Option<f64> {
    raw.parse::<f64>()
        .ok()
        .filter(|value| (0.0..=100.0).contains(value))
}

/// A positive byte count, optionally with a `Ki`, `Mi`, `Gi` or `Ti` suffix.
fn parse_size(raw: &str) -> Option<u64> {
    let split = raw.find(|c: char| !c.is_ascii_digit()).unwrap_or(raw.len());
    let (digits, unit) = raw.split_at(split);
    let shift = match unit {
        "" => 0,
        "Ki" => 10,
        "Mi" => 20,
        "Gi" => 30,
        "Ti" => 40,
        _ => return None,
    };
    digits
        .parse::<u64>()
        .ok()?
        .checked_mul(1 << shift)
        .filter(|&size| size > 0)
}

/// A positive integer followed by one of `s`, `m`, `h` or `d`.
fn parse_duration(name: &str, raw: &str) -> Result<Duration, String> {
    let invalid = || format!("invalid {name} {raw:?}, expected e.g. 30s, 5m, 12h or 7d");
    let unit_secs = match raw.bytes().last() {
        Some(b's') => 1,
        Some(b'm') => 60,
        Some(b'h') => 3600,
        Some(b'd') => 86400,
        _ => return Err(invalid()),
    };
    let digits = &raw[..raw.len() - 1];
    if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(invalid());
    }
    digits
        .parse::<u64>()
        .ok()
        .and_then(|count| count.checked_mul(unit_secs))
        .filter(|&secs| secs > 0)
        .map(Duration::from_secs)
        .filter(|duration| Instant::now().checked_add(*duration).is_some())
        .ok_or_else(invalid)
}

/// Strips the port from a Host header value, keeping bracketed IPv6 literals intact.
fn hostname(host: &str) -> &str {
    match host.rfind(':') {
        Some(index) if !host[index..].contains(']') => &host[..index],
        _ => host,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(super) fn config(vars: &[(&str, &str)]) -> Result<Config, String> {
        Config::from_lookup(|name| {
            vars.iter()
                .find(|(key, _)| *key == name)
                .map(|(_, value)| value.to_string())
        })
    }

    #[test]
    fn uses_default_configuration() {
        let config = config(&[]).unwrap();
        assert_eq!(config.port, 3000);
        assert_eq!(config.mode, Mode::Single);
        assert_eq!(config.upstream, DOCKER_HUB);
        assert_eq!(config.auth_url, "https://auth.docker.io");
        assert_eq!(config.auth, AuthMode::NoAuth);
        assert_eq!(config.blocked_ua, vec!["netcraft"]);
        assert_eq!(config.routes.len(), DEFAULT_ROUTES.len());
        assert_eq!(config.upstream_scheme, "https");
        assert!(config.cache.is_none());
        assert!(config.bridge.is_none());
        assert!(!config.has_upstream_auth());
    }

    #[test]
    fn loads_upstream_auth_when_config_is_built() {
        let path = std::env::temp_dir().join(format!(
            "registryproxy-upstream-auth-{}-{}.json",
            std::process::id(),
            std::time::SystemTime::UNIX_EPOCH
                .elapsed()
                .unwrap()
                .as_nanos(),
        ));
        std::fs::write(
            &path,
            r#"{"REGISTRY.EXAMPLE:443":{"username":"test-user","password":"test-secret"}}"#,
        )
        .unwrap();
        let loaded = config(&[("UPSTREAM_AUTH_FILE", path.to_str().unwrap())]);
        std::fs::remove_file(&path).unwrap();

        let loaded = loaded.unwrap().clone();
        assert_eq!(loaded.auth, AuthMode::NoAuth);
        assert!(loaded.has_upstream_auth());
        let credential = loaded.upstream_credential("registry.example").unwrap();
        assert_eq!(credential.identity(), "test-user");
        assert!(credential.authorization().is_sensitive());
        assert!(!format!("{loaded:?}").contains("test-user"));
        assert!(!format!("{loaded:?}").contains("test-secret"));
        let err = config(&[("UPSTREAM_AUTH_FILE", path.to_str().unwrap())]).unwrap_err();
        assert!(err.starts_with("failed to read UPSTREAM_AUTH_FILE"));
        assert!(!err.contains(path.to_str().unwrap()));
    }

    #[test]
    fn parses_cache_settings() {
        let cache = config(&[("CACHE_DIR", "/var/cache/registry")])
            .unwrap()
            .cache
            .unwrap();
        assert_eq!(cache.dir, PathBuf::from("/var/cache/registry"));
        assert!(cache.ha.is_none());
        assert_eq!(cache.temp_max_size, None);
        assert_eq!(cache.temp_min_free, None);
        assert_eq!(cache.threshold, None);
        assert_eq!(cache.ttl, None);
        assert_eq!(cache.gc_interval, Duration::from_secs(300));

        let cache = config(&[
            ("CACHE_DIR", "/cache"),
            ("CACHE_GC_THRESHOLD", "80Gi:100Gi"),
            ("CACHE_TTL", "7d"),
            ("CACHE_GC_INTERVAL", "30s"),
        ])
        .unwrap()
        .cache
        .unwrap();
        assert_eq!(
            cache.threshold,
            Some(Threshold::Bytes {
                low: 80 << 30,
                high: 100 << 30
            })
        );
        assert_eq!(cache.ttl, Some(Duration::from_secs(7 * 86400)));
        assert_eq!(cache.gc_interval, Duration::from_secs(30));

        assert!(config(&[("CACHE_TTL", "bogus")]).unwrap().cache.is_none());
    }

    #[test]
    fn cache_mode_selects_only_the_requested_settings() {
        let disabled = config(&[
            ("CACHE_MODE", "none"),
            ("CACHE_DIR", "/cache"),
            ("CACHE_GC_THRESHOLD", "bogus"),
            ("CACHE_TEMP_MAX_SIZE", "bad"),
            ("INTERNAL_PORT", "0"),
        ])
        .unwrap();
        assert!(disabled.cache.is_none());
        for mode in ["", "local"] {
            let cache = config(&[
                ("CACHE_MODE", mode),
                ("CACHE_DIR", "/cache"),
                ("CACHE_GC_THRESHOLD", "80%:90%"),
                ("CACHE_RECONCILE_INTERVAL", "bad"),
                ("DATABASE_URL", "bad"),
                ("INTERNAL_PORT", "3000"),
            ])
            .unwrap()
            .cache
            .unwrap();
            assert!(cache.ha.is_none());
            assert!(matches!(cache.threshold, Some(Threshold::Percent { .. })));
        }
        for mode in ["local", "ha"] {
            let error = config(&[("CACHE_MODE", mode)]).unwrap_err();
            assert!(error.contains("CACHE_DIR"));
        }
        assert!(
            config(&[("CACHE_MODE", "shared")])
                .unwrap_err()
                .contains("CACHE_MODE")
        );
    }

    #[test]
    fn legacy_public_port_parsing_is_preserved_outside_ha() {
        for mode in ["", "none", "local"] {
            for (raw, expected) in [("0", 0), (" +80 ", 80), ("65535", 65535)] {
                let parsed =
                    config(&[("PORT", raw), ("CACHE_MODE", mode), ("CACHE_DIR", "/cache")])
                        .unwrap();
                assert_eq!(parsed.port, expected);
            }
        }
        assert_eq!(config(&[("PORT", "0")]).unwrap().port, 0);
    }

    #[test]
    fn parses_temp_limits_independently() {
        for (max, min, max_bytes, min_bytes) in [
            ("10Gi", "2Gi", Some(10 << 30), Some(2 << 30)),
            ("1024", "", Some(1024), None),
            ("", "1Mi", None, Some(1 << 20)),
        ] {
            let cache = config(&[
                ("CACHE_DIR", "/cache"),
                ("CACHE_TEMP_MAX_SIZE", max),
                ("CACHE_TEMP_MIN_FREE", min),
            ])
            .unwrap()
            .cache
            .unwrap();
            assert_eq!(cache.temp_max_size, max_bytes);
            assert_eq!(cache.temp_min_free, min_bytes);
        }
    }

    #[test]
    fn rejects_invalid_temp_limits_when_cache_is_enabled() {
        for name in ["CACHE_TEMP_MAX_SIZE", "CACHE_TEMP_MIN_FREE"] {
            for raw in [
                "0",
                "-1",
                "10%",
                "1GiB",
                "1:2",
                "18446744073709551616",
                "16777216Ti",
            ] {
                let error = config(&[("CACHE_DIR", "/cache"), (name, raw)]).unwrap_err();
                assert!(error.contains(name), "{error}");
            }
            assert!(config(&[(name, "bogus")]).unwrap().cache.is_none());
        }
    }

    #[test]
    fn parses_gc_thresholds() {
        for (raw, expected) in [
            (
                "1000",
                Threshold::Bytes {
                    low: 1000,
                    high: 1000,
                },
            ),
            (
                "2Ki:1Mi",
                Threshold::Bytes {
                    low: 2048,
                    high: 1 << 20,
                },
            ),
            (
                "1Ti",
                Threshold::Bytes {
                    low: 1 << 40,
                    high: 1 << 40,
                },
            ),
            (
                "90%:95%",
                Threshold::Percent {
                    low: 90.0,
                    high: 95.0,
                },
            ),
            (
                "92.5%",
                Threshold::Percent {
                    low: 92.5,
                    high: 92.5,
                },
            ),
            (
                "0%:100%",
                Threshold::Percent {
                    low: 0.0,
                    high: 100.0,
                },
            ),
        ] {
            assert_eq!(parse_threshold(raw), Ok(expected), "{raw}");
        }
        for raw in [
            "",
            "0",
            "0:10",
            "10:0",
            "2Gi:1Gi",
            "16777216Ti",
            "1:18446744073709551616",
            "95%:90%",
            "90%:100Gi",
            "100Gi:95%",
            "101%",
            "-1%",
            "nan%",
            "10G",
            "10gi",
            "1.5Gi",
            "+10",
            " 10",
            "10:",
            ":10",
            "1:2:3",
            "abc",
            "1000:abc",
        ] {
            assert!(parse_threshold(raw).is_err(), "{raw}");
        }
    }

    #[test]
    fn parses_durations() {
        for (raw, secs) in [("30s", 30), ("5m", 300), ("12h", 43200), ("7d", 604_800)] {
            assert_eq!(
                parse_duration("X", raw),
                Ok(Duration::from_secs(secs)),
                "{raw}"
            );
        }
        for raw in [
            "", "s", "h", "0s", "0d", "10", "1w", "abc", "1h30m", "1.5h", "+5m", "-5m", "5 m",
            "5M", "5日",
        ] {
            assert!(parse_duration("X", raw).is_err(), "{raw}");
        }
        assert!(parse_duration("X", "99999999999999999999d").is_err());
        for vars in [
            &[("CACHE_DIR", "/c"), ("CACHE_TTL", "0s")][..],
            &[("CACHE_DIR", "/c"), ("CACHE_GC_INTERVAL", "1h30m")],
            &[("CACHE_DIR", "/c"), ("CACHE_GC_THRESHOLD", "95%:90%")],
        ] {
            assert!(config(vars).is_err(), "expected error for {vars:?}");
        }
    }

    #[test]
    fn empty_values_fall_back_to_defaults() {
        let config = config(&[("PORT", ""), ("BLOCKED_UA", ""), ("MODE", "")]).unwrap();
        assert_eq!(config.port, 3000);
        assert_eq!(config.blocked_ua, vec!["netcraft"]);
        assert_eq!(config.mode, Mode::Single);
    }

    #[test]
    fn parses_lists_routes_and_auth() {
        let config = config(&[
            ("BLOCKED_UA", "Foo, bar|baz  qux"),
            (
                "ROUTES",
                r#"{"Mirror":"mirror.example.com","quay":"quay.example.com"}"#,
            ),
            ("AUTH_MODE", "BASIC"),
            ("AUTH_USER", "user"),
            ("AUTH_PASS", "pa ss"),
            ("AUTH_URL", "https://auth.example.com/"),
        ])
        .unwrap();
        assert_eq!(config.blocked_ua, vec!["foo", "bar", "baz", "qux"]);
        assert_eq!(config.routes["mirror"], "mirror.example.com");
        assert_eq!(config.routes["quay"], "quay.example.com");
        assert_eq!(config.routes["ghcr"], "ghcr.io");
        assert_eq!(
            config.auth,
            AuthMode::Basic {
                user: "user".into(),
                pass: "pa ss".into()
            }
        );
        assert_eq!(config.auth_url, "https://auth.example.com");
    }

    #[test]
    fn rejects_invalid_values() {
        for vars in [
            &[("PORT", "abc")][..],
            &[("MODE", "mirror")],
            &[("AUTH_MODE", "token")],
            &[("AUTH_MODE", "basic"), ("AUTH_USER", "user")],
            &[("ROUTES", "not json")],
            &[("ROUTES", r#"["quay.io"]"#)],
            &[("ROUTES", r#"{"quay":1}"#)],
            &[("UPSTREAM", "https://quay.io")],
            &[("UPSTREAM", "user:pass@registry.test")],
            &[("AUTH_URL", "auth.docker.io")],
            &[("AUTH_URL", "https://user:pass@auth.test")],
        ] {
            assert!(config(vars).is_err(), "expected error for {vars:?}");
        }
    }

    #[test]
    fn resolves_upstream_from_ns_with_allowlist() {
        let config = config(&[]).unwrap();
        assert_eq!(
            config.resolve_upstream(Some("ns=docker.io"), None),
            Ok(DOCKER_HUB.into())
        );
        assert_eq!(
            config.resolve_upstream(Some("ns=Quay.io"), None),
            Ok("quay.io".into())
        );
        assert_eq!(
            config.resolve_upstream(Some("ns=evil.example.com"), None),
            Err("evil.example.com".into())
        );
        assert_eq!(
            config.resolve_upstream(Some("ns="), None),
            Ok(DOCKER_HUB.into())
        );
    }

    #[test]
    fn resolves_upstream_by_prefix_only_in_route_mode() {
        let single = config(&[("UPSTREAM", "ghcr.io")]).unwrap();
        assert_eq!(
            single.resolve_upstream(None, Some("quay.example.com")),
            Ok("ghcr.io".into())
        );

        let route = config(&[("MODE", "route")]).unwrap();
        assert_eq!(
            route.resolve_upstream(None, Some("quay.example.com:8443")),
            Ok("quay.io".into())
        );
        assert_eq!(
            route.resolve_upstream(None, Some("k8s-gcr.example.com")),
            Ok("k8s.gcr.io".into())
        );
        assert_eq!(
            route.resolve_upstream(None, Some("docker.example.com")),
            Ok(DOCKER_HUB.into())
        );
        assert_eq!(
            route.resolve_upstream(Some("hubhost=ghcr.example.com"), Some("docker.example.com")),
            Ok("ghcr.io".into())
        );
        assert_eq!(
            route.resolve_upstream(None, Some("[::1]:3000")),
            Ok(DOCKER_HUB.into())
        );
        assert_eq!(route.resolve_upstream(None, None), Ok(DOCKER_HUB.into()));
    }
}
