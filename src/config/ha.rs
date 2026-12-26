use std::{fmt, time::Duration};

use reqwest::Url;
use sqlx::postgres::PgConnectOptions;

use super::{http_origin, parse_duration, valid_origin};

#[derive(Clone)]
pub struct HaConfig {
    pub database_url: String,
    pub bucket: String,
    pub region: String,
    pub endpoint: Option<String>,
    pub prefix: String,
    pub path_style: bool,
    pub internal_port: u16,
    pub advertise_addr: String,
    pub reconcile_interval: Duration,
}

impl fmt::Debug for HaConfig {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("HaConfig")
            .field("database_url", &"[redacted]")
            .field("endpoint", &self.endpoint.as_ref().map(|_| "[redacted]"))
            .field("path_style", &self.path_style)
            .field("internal_port", &self.internal_port)
            .field("advertise_addr", &"[redacted]")
            .field("reconcile_interval", &self.reconcile_interval)
            .finish_non_exhaustive()
    }
}

impl HaConfig {
    pub(super) fn from_lookup(
        var: &impl Fn(&str) -> Option<String>,
        port: u16,
    ) -> Result<Self, String> {
        let required = |name: &str| {
            var(name)
                .filter(|value| !value.trim().is_empty())
                .ok_or_else(|| format!("{name} is required for CACHE_MODE=ha"))
        };
        if port == 0 {
            return Err("PORT must be nonzero for CACHE_MODE=ha".into());
        }
        let internal_port = match var("INTERNAL_PORT") {
            None => 8081,
            Some(raw) => raw
                .parse::<u16>()
                .ok()
                .filter(|&port| port != 0 && raw.bytes().all(|byte| byte.is_ascii_digit()))
                .ok_or("invalid INTERNAL_PORT, expected a port from 1 to 65535")?,
        };
        if internal_port == port {
            return Err("INTERNAL_PORT must differ from PORT".into());
        }
        let advertise_addr = required("ADVERTISE_ADDR")?;
        if !valid_origin(&advertise_addr) {
            return Err("ADVERTISE_ADDR must be an HTTP origin such as http://peer:8081".into());
        }

        let database_url = required("DATABASE_URL")?;
        if !valid_database_url(&database_url) {
            return Err("invalid DATABASE_URL, expected a PostgreSQL connection URL".into());
        }
        let bucket = required("S3_BUCKET")?;
        let region = required("S3_REGION")?;
        for (name, value) in [("S3_BUCKET", &bucket), ("S3_REGION", &region)] {
            if !value
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_'))
                || matches!(value.as_str(), "." | "..")
            {
                return Err(format!("invalid {name}"));
            }
        }
        let endpoint = var("S3_ENDPOINT");
        if endpoint
            .as_deref()
            .is_some_and(|url| http_origin(url).is_none())
        {
            return Err("S3_ENDPOINT must be an HTTP(S) origin without credentials".into());
        }
        let mut prefix = var("S3_PREFIX").unwrap_or_else(|| "registryproxy/v1/".into());
        let path = prefix.strip_suffix('/').unwrap_or(&prefix);
        if path.contains('\\')
            || path.chars().any(char::is_control)
            || path
                .split('/')
                .any(|part| matches!(part.trim(), "" | "." | ".."))
        {
            return Err("invalid S3_PREFIX, expected a relative object prefix".into());
        }
        if !prefix.ends_with('/') {
            prefix.push('/');
        }
        let path_style = match var("S3_PATH_STYLE").as_deref() {
            None | Some("false") => false,
            Some("true") => true,
            _ => return Err("invalid S3_PATH_STYLE, expected true or false".into()),
        };
        let reconcile_interval = match var("CACHE_RECONCILE_INTERVAL") {
            Some(raw) => parse_interval("CACHE_RECONCILE_INTERVAL", &raw)?,
            None => Duration::from_secs(86400),
        };
        Ok(Self {
            database_url,
            bucket,
            region,
            endpoint,
            prefix,
            path_style,
            internal_port,
            advertise_addr: advertise_addr.trim_end_matches('/').to_owned(),
            reconcile_interval,
        })
    }
}

pub(super) fn parse_interval(name: &str, raw: &str) -> Result<Duration, String> {
    let duration = parse_duration(name, raw)?;
    if duration.as_micros() > i64::MAX as u128 {
        return Err(format!("{name} exceeds the PostgreSQL interval range"));
    }
    Ok(duration)
}

fn valid_database_url(value: &str) -> bool {
    if !(value.starts_with("postgres://") || value.starts_with("postgresql://"))
        || value
            .chars()
            .any(|ch| ch.is_whitespace() || ch.is_control())
    {
        return false;
    }
    let Ok(url) = Url::parse(value) else {
        return false;
    };
    url.host_str().is_some()
        && url.port() != Some(0)
        && url.fragment().is_none()
        && value.parse::<PgConnectOptions>().is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Config, Threshold};

    fn config(overrides: &[(&str, &str)]) -> Result<Config, String> {
        let defaults = [
            ("CACHE_MODE", "ha"),
            ("CACHE_DIR", "/cache"),
            ("DATABASE_URL", "postgres://postgres.test:5432/cache"),
            ("S3_BUCKET", "registryproxy"),
            ("S3_REGION", "us-east-1"),
            ("ADVERTISE_ADDR", "http://rp-0.peers:8081/"),
        ];
        Config::from_lookup(|name| {
            overrides
                .iter()
                .chain(&defaults)
                .find(|(key, _)| *key == name)
                .map(|(_, value)| value.to_string())
        })
    }

    #[test]
    fn parses_ha_defaults_and_overrides() {
        let cache = config(&[]).unwrap().cache.unwrap();
        assert_eq!(cache.gc_interval, Duration::from_secs(300));
        assert_eq!(cache.threshold, None);
        assert_eq!(cache.ttl, None);
        let ha = cache.ha.unwrap();
        assert_eq!(ha.bucket, "registryproxy");
        assert_eq!(ha.region, "us-east-1");
        assert_eq!(ha.endpoint, None);
        assert_eq!(ha.prefix, "registryproxy/v1/");
        assert!(!ha.path_style);
        assert_eq!(ha.internal_port, 8081);
        assert_eq!(ha.advertise_addr, "http://rp-0.peers:8081");
        assert_eq!(ha.reconcile_interval, Duration::from_secs(86400));

        let database_url = "postgresql://pool.test:6432/cache?sslmode=disable";
        let endpoint = "http://storage.test:9000";
        let cache = config(&[
            ("DATABASE_URL", database_url),
            ("S3_ENDPOINT", endpoint),
            ("S3_PREFIX", "custom/cache"),
            ("S3_PATH_STYLE", "true"),
            ("INTERNAL_PORT", "65535"),
            ("ADVERTISE_ADDR", "http://[::1]:65535"),
            ("CACHE_GC_THRESHOLD", "400Gi:500Gi"),
            ("CACHE_TTL", "30d"),
            ("CACHE_RECONCILE_INTERVAL", "30m"),
            ("CACHE_TEMP_MIN_FREE", "2Gi"),
        ])
        .unwrap()
        .cache
        .unwrap();
        assert_eq!(cache.temp_max_size, None);
        assert_eq!(cache.temp_min_free, Some(2 << 30));
        assert_eq!(cache.ttl, Some(Duration::from_secs(30 * 86400)));
        assert_eq!(
            cache.threshold,
            Some(Threshold::Bytes {
                low: 400 << 30,
                high: 500 << 30,
            })
        );
        let ha = cache.ha.unwrap();
        assert_eq!(ha.database_url, database_url);
        assert_eq!(ha.endpoint.as_deref(), Some(endpoint));
        assert_eq!(ha.prefix, "custom/cache/");
        assert!(ha.path_style);
        assert_eq!(ha.internal_port, 65535);
        assert_eq!(ha.advertise_addr, "http://[::1]:65535");
        assert_eq!(ha.reconcile_interval, Duration::from_secs(1800));
    }

    #[test]
    fn rejects_missing_or_invalid_ha_settings() {
        for name in [
            "CACHE_DIR",
            "DATABASE_URL",
            "S3_BUCKET",
            "S3_REGION",
            "ADVERTISE_ADDR",
        ] {
            for value in ["", "  "] {
                let error = config(&[(name, value)]).unwrap_err();
                assert!(error.contains(name), "{error}");
            }
        }
        for (name, value) in [
            ("PORT", "0"),
            ("PORT", "8081"),
            ("PORT", "65536"),
            ("INTERNAL_PORT", "3000"),
            ("INTERNAL_PORT", "0"),
            ("INTERNAL_PORT", "65536"),
            ("INTERNAL_PORT", "+8081"),
            ("INTERNAL_PORT", " 8081"),
            ("DATABASE_URL", "postgres:///cache"),
            ("DATABASE_URL", "postgres://db:0/cache"),
            ("DATABASE_URL", "postgres://db:65536/cache"),
            ("DATABASE_URL", "postgres://db/cache?sslmode=bogus"),
            ("S3_BUCKET", "bucket/key"),
            ("S3_REGION", "bad region"),
            ("S3_ENDPOINT", "s3://bucket"),
            ("S3_PREFIX", "/"),
            ("S3_PREFIX", "cache/../shared"),
            ("S3_PATH_STYLE", "yes"),
            ("CACHE_RECONCILE_INTERVAL", "0s"),
            ("CACHE_RECONCILE_INTERVAL", "1w"),
            ("CACHE_RECONCILE_INTERVAL", "9223372036855s"),
            ("CACHE_RECONCILE_INTERVAL", "18446744073709551615s"),
            ("CACHE_GC_INTERVAL", "9223372036855s"),
            ("CACHE_GC_INTERVAL", "18446744073709551615m"),
            ("CACHE_TTL", "9223372036855s"),
            ("CACHE_TTL", "18446744073709551615d"),
            ("CACHE_GC_THRESHOLD", "80%"),
            ("CACHE_GC_THRESHOLD", "80%:90%"),
            ("CACHE_GC_THRESHOLD", "1Gi:90%"),
            ("CACHE_GC_THRESHOLD", "2Gi:1Gi"),
            ("CACHE_GC_THRESHOLD", "1:9223372036854775808"),
            ("CACHE_GC_THRESHOLD", "16777216Ti"),
        ] {
            let error = config(&[(name, value)]).unwrap_err();
            assert!(error.contains(name), "{error}");
        }
        assert!(config(&[("CACHE_GC_THRESHOLD", "9223372036854775807")]).is_ok());
    }

    #[test]
    fn validates_raw_peer_origins_before_url_normalization() {
        for value in ["http://peer", "http://peer:8081/", "http://[::1]:8081"] {
            assert!(valid_origin(value), "{value}");
        }
        for value in [
            "peer:8081",
            "https://peer:8081",
            "http://",
            "http:///peer",
            "http:bad://peer",
            "http://@peer",
            "http://user@peer",
            "http://peer:",
            "http://peer:0",
            "http://peer:65536",
            "http://peer//",
            "http://peer/path",
            "http://peer/..",
            "http://peer/%2e",
            "http://peer\\path",
            "http://peer?",
            "http://peer#fragment",
            "http://pe\ter",
            " http://peer",
        ] {
            assert!(!valid_origin(value), "{value}");
            let error = config(&[("ADVERTISE_ADDR", value)]).unwrap_err();
            assert!(error.contains("ADVERTISE_ADDR"), "{error}");
        }
    }

    #[test]
    fn debug_and_errors_do_not_disclose_urls() {
        let parsed = config(&[
            ("DATABASE_URL", "postgres://user:secret@private-db/cache"),
            ("S3_ENDPOINT", "https://private-endpoint"),
            ("ADVERTISE_ADDR", "http://private-peer:8081"),
        ])
        .unwrap();
        let debug = format!("{:?}", parsed.clone());
        for hidden in ["secret", "private-db", "private-endpoint", "private-peer"] {
            assert!(!debug.contains(hidden));
        }
        for (name, value) in [
            ("DATABASE_URL", "mysql://user:secret@db/cache"),
            ("DATABASE_URL", "postgres://db/cache?sslmode=secret"),
            ("S3_ENDPOINT", "https://user:secret@bucket"),
            ("S3_ENDPOINT", "https://bucket?token=secret"),
            ("ADVERTISE_ADDR", "http://user:secret@peer"),
        ] {
            let error = config(&[(name, value)]).unwrap_err();
            assert!(error.contains(name));
            assert!(!error.contains("secret"));
        }
    }
}
