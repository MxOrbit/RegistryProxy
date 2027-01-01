use std::{
    collections::{BTreeMap, BTreeSet},
    fmt, fs,
    marker::PhantomData,
    time::Duration,
};

use axum::http::HeaderValue;
use serde::{
    Deserialize, Deserializer,
    de::{MapAccess, Visitor, value::MapAccessDeserializer},
};
use serde_path_to_error::Segment;

use super::{
    DOCKER_HUB, parse_duration,
    upstream_auth::{HttpsOrigin, read_basic_credential, read_credentials},
};

#[derive(Clone)]
pub(crate) struct BridgeConfig {
    pub(crate) groups: Vec<BridgeGroup>,
    pub(crate) retry_budget: Duration,
    pub(crate) cooldown: Duration,
}

impl fmt::Debug for BridgeConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let endpoints: usize = self.groups.iter().map(|group| group.endpoints.len()).sum();
        f.debug_struct("BridgeConfig")
            .field("group_count", &self.groups.len())
            .field("endpoint_count", &endpoints)
            .field("retry_budget", &self.retry_budget)
            .field("cooldown", &self.cooldown)
            .finish()
    }
}

#[derive(Clone, Debug)]
pub(crate) struct BridgeGroup {
    registries: Registries,
    pub(crate) endpoints: Vec<BridgeEndpoint>,
    pub(crate) min_blob_bytes_per_second: u32,
    pub(crate) blob_failover: bool,
}

#[derive(Clone, Debug)]
enum Registries {
    Local,
    Exact(BTreeSet<String>),
    All,
}

#[derive(Clone)]
pub(crate) struct BridgeEndpoint {
    pub(crate) address: String,
    pub(crate) authorization: Option<HeaderValue>,
}

impl fmt::Debug for BridgeEndpoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BridgeEndpoint")
            .field("address", &self.address)
            .field("authenticated", &self.authorization.is_some())
            .finish()
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct RawConfig {
    #[serde(default)]
    groups: Vec<Object<RawGroup>>,
    #[serde(default, deserialize_with = "present")]
    retry_budget: Option<String>,
    #[serde(default, deserialize_with = "present")]
    cooldown: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct RawGroup {
    #[serde(default)]
    endpoints: Vec<Object<RawEndpoint>>,
    #[serde(default, deserialize_with = "present")]
    registries: Option<Vec<String>>,
    #[serde(default)]
    min_blob_bytes_per_second: u32,
    #[serde(default)]
    blob_failover: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct RawEndpoint {
    #[serde(default)]
    address: String,
    #[serde(default, deserialize_with = "present")]
    auth_ref: Option<String>,
}

// Only omission selects a default. A JSON null must fail at the field itself.
fn present<'de, D: Deserializer<'de>, T: Deserialize<'de>>(
    input: D,
) -> Result<Option<T>, D::Error> {
    T::deserialize(input).map(Some)
}

// Serde also accepts positional arrays for structs. Require named fields at each level.
struct Object<T>(T);

impl<'de, T: Deserialize<'de>> Deserialize<'de> for Object<T> {
    fn deserialize<D: Deserializer<'de>>(input: D) -> Result<Self, D::Error> {
        struct NamedFields<T>(PhantomData<T>);

        impl<'de, T: Deserialize<'de>> Visitor<'de> for NamedFields<T> {
            type Value = Object<T>;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a JSON object")
            }

            fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<Self::Value, A::Error> {
                T::deserialize(MapAccessDeserializer::new(map)).map(Object)
            }
        }

        input.deserialize_map(NamedFields(PhantomData))
    }
}

pub(super) fn registry(value: &str) -> Option<String> {
    let authority = HttpsOrigin::parse_authority(value)?.authority();
    if authority == "docker.io" {
        Some(DOCKER_HUB.to_owned())
    } else {
        Some(authority)
    }
}

impl BridgeConfig {
    pub(crate) fn declares(&self, registry: &str) -> bool {
        self.groups.iter().any(|group| {
            matches!(&group.registries, Registries::Exact(hosts) if hosts.contains(registry))
        })
    }

    pub(super) fn from_lookup(
        get: &impl Fn(&str) -> Option<String>,
    ) -> Result<Option<Self>, String> {
        let config = read_input(get, "BRIDGE_CONFIG")?;
        let credentials = match read_input(get, "BRIDGE_AUTH")? {
            Some((name, raw)) => credentials(&raw).map_err(|reason| format!("{name}: {reason}"))?,
            None => BTreeMap::new(),
        };
        let Some((name, raw)) = config else {
            return Ok(None);
        };
        let config = parse_config(&name, &raw)?;
        if config.groups.is_empty() {
            return Err(format!("{name}.groups: expected a nonempty array"));
        }
        let duration = |key: &str, value: Option<String>| match value {
            None => Ok(Duration::from_secs(30)),
            Some(raw) => parse_duration(key, &raw)
                .ok()
                .filter(|duration| duration.as_secs() <= u64::from(u32::MAX))
                .ok_or_else(|| {
                    format!("{name}.{key}: expected a positive duration up to 4294967295s")
                }),
        };
        let groups = config
            .groups
            .into_iter()
            .enumerate()
            .map(|(i, Object(group))| {
                BridgeGroup::parse(group, &format!("{name}.groups[{i}]"), &credentials)
            })
            .collect::<Result<_, _>>()?;
        Ok(Some(Self {
            groups,
            retry_budget: duration("retryBudget", config.retry_budget)?,
            cooldown: duration("cooldown", config.cooldown)?,
        }))
    }
}

impl BridgeGroup {
    fn parse(
        group: RawGroup,
        path: &str,
        credentials: &BTreeMap<String, HeaderValue>,
    ) -> Result<Self, String> {
        let registries = match group.registries {
            None => Registries::Local,
            Some(entries) if entries.is_empty() => {
                return Err(format!("{path}.registries: expected a nonempty array"));
            }
            Some(entries) if entries == ["*"] => Registries::All,
            Some(entries) => {
                let mut exact = BTreeSet::new();
                for (i, entry) in entries.iter().enumerate() {
                    let host = registry(entry).ok_or_else(|| {
                        format!("{path}.registries[{i}]: expected a registry host, wildcard must be the only entry")
                    })?;
                    exact.insert(host);
                }
                Registries::Exact(exact)
            }
        };
        if group.endpoints.is_empty() {
            return Err(format!("{path}.endpoints: expected a nonempty array"));
        }
        let endpoints = group
            .endpoints
            .into_iter()
            .enumerate()
            .map(|(i, Object(endpoint))| {
                BridgeEndpoint::parse(endpoint, &format!("{path}.endpoints[{i}]"), credentials)
            })
            .collect::<Result<_, _>>()?;
        Ok(Self {
            registries,
            endpoints,
            min_blob_bytes_per_second: group.min_blob_bytes_per_second,
            blob_failover: group.blob_failover,
        })
    }

    pub(super) fn matches(&self, upstream: &str, allowed: bool) -> bool {
        match &self.registries {
            Registries::Local => allowed,
            Registries::Exact(hosts) => hosts.contains(upstream),
            Registries::All => true,
        }
    }
}

impl BridgeEndpoint {
    fn parse(
        endpoint: RawEndpoint,
        path: &str,
        credentials: &BTreeMap<String, HeaderValue>,
    ) -> Result<Self, String> {
        let address = HttpsOrigin::parse_authority(&endpoint.address)
            .ok_or_else(|| format!("{path}.address: expected a host with an optional port"))?
            .authority();
        let authorization =
            match endpoint.auth_ref {
                None => credentials.get("default"),
                Some(reference) => Some(credentials.get(&reference).ok_or_else(|| {
                    format!("{path}.authRef: expected an existing credential name")
                })?),
            };
        Ok(Self {
            address,
            authorization: authorization.cloned(),
        })
    }
}

fn read_input(
    get: &impl Fn(&str) -> Option<String>,
    name: &str,
) -> Result<Option<(String, String)>, String> {
    let file = format!("{name}_FILE");
    match (get(name), get(&file)) {
        (None, None) => Ok(None),
        (Some(_), Some(_)) => Err(format!("{name} and {file} are mutually exclusive")),
        (Some(raw), None) => Ok(Some((name.to_owned(), raw))),
        (None, Some(path)) => {
            let raw = fs::read_to_string(path)
                .map_err(|error| format!("failed to read {file}: {}", error.kind()))?;
            Ok(Some((file, raw)))
        }
    }
}

fn parse_config(name: &str, raw: &str) -> Result<RawConfig, String> {
    let mut input = serde_json::Deserializer::from_str(raw);
    let Object(config) = serde_path_to_error::deserialize(&mut input).map_err(|error| {
        // Unknown keys and the deserializer's message can contain arbitrary input.
        let mut path = name.to_owned();
        for segment in error.path() {
            match segment {
                Segment::Seq { index } => path.push_str(&format!("[{index}]")),
                Segment::Map { key }
                    if matches!(
                        key.as_str(),
                        "groups"
                            | "endpoints"
                            | "registries"
                            | "minBlobBytesPerSecond"
                            | "blobFailover"
                            | "authRef"
                            | "address"
                            | "retryBudget"
                            | "cooldown"
                    ) =>
                {
                    path.push('.');
                    path.push_str(key);
                }
                _ => break,
            }
        }
        let source = error.inner();
        format!(
            "{path}: invalid JSON, type or field at line {}, column {}",
            source.line(),
            source.column()
        )
    })?;
    input
        .end()
        .map_err(|_| format!("{name}: unexpected trailing data"))?;
    Ok(config)
}

fn credentials(raw: &str) -> Result<BTreeMap<String, HeaderValue>, String> {
    let mut entries = BTreeMap::new();
    read_credentials(raw, |name, input| {
        if name.trim().is_empty() || name.chars().any(char::is_control) {
            return Err("expected a nonempty credential name without control characters");
        }
        let std::collections::btree_map::Entry::Vacant(entry) = entries.entry(name) else {
            return Err("duplicate credential name");
        };
        let (_, authorization, fields) = read_basic_credential(input)?;
        if !fields.is_empty() {
            return Err("unexpected field in a credential object");
        }
        entry.insert(authorization);
        Ok(())
    })
    .map_err(|reason| format!("entry [{}]: {reason}", entries.len()))?;
    Ok(entries)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        auth::expected_header,
        config::{Config, tests::config},
    };
    use serde_json::json;

    const LOCAL: &str = r#"{"groups":[{"endpoints":[{"address":"mirror.test"}]}]}"#;
    const AUTH: &str = r#"{
        "default":{"username":"default-user","password":"secret:one"},
        "other":{"username":"other-user","password":"secret:two"}
    }"#;

    #[test]
    fn loads_config_and_credentials_independently_from_env_or_file() {
        let raw = r#"{
            "retryBudget":"5s","cooldown":"2m",
            "groups":[{"minBlobBytesPerSecond":262144,"endpoints":[
                {"address":"Docker.IO:443"},
                {"address":"[2001:0DB8::1]:8443","authRef":"other"}
            ]}]
        }"#;
        let dir = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        fs::create_dir(&dir).unwrap();
        let config_path = dir.join("config.json");
        let auth_path = dir.join("auth.json");
        fs::write(&config_path, raw).unwrap();
        fs::write(&auth_path, AUTH).unwrap();

        for source in [
            ("BRIDGE_CONFIG", raw),
            ("BRIDGE_CONFIG_FILE", config_path.to_str().unwrap()),
        ] {
            for auth in [
                ("BRIDGE_AUTH", AUTH),
                ("BRIDGE_AUTH_FILE", auth_path.to_str().unwrap()),
            ] {
                let loaded = config(&[source, auth]).unwrap();
                assert!(!loaded.has_upstream_auth());
                let bridge = loaded.bridge.as_ref().unwrap();
                assert_eq!(bridge.retry_budget, Duration::from_secs(5));
                assert_eq!(bridge.cooldown, Duration::from_secs(120));
                assert_eq!(bridge.groups[0].min_blob_bytes_per_second, 262144);
                let endpoints = &bridge.groups[0].endpoints;
                assert_eq!(endpoints[0].address, "docker.io");
                assert_eq!(endpoints[1].address, "[2001:db8::1]:8443");
                let debug = format!("{loaded:?} {endpoints:?}");
                for (endpoint, user, pass) in [
                    (&endpoints[0], "default-user", "secret:one"),
                    (&endpoints[1], "other-user", "secret:two"),
                ] {
                    let header = endpoint.authorization.as_ref().unwrap();
                    assert!(header.is_sensitive());
                    assert_eq!(header.as_bytes(), expected_header(user, pass));
                    for sensitive in [user, pass, header.to_str().unwrap()] {
                        assert!(!debug.contains(sensitive));
                    }
                }
            }
        }
        for (name, path) in [
            ("BRIDGE_CONFIG_FILE", config_path),
            ("BRIDGE_AUTH_FILE", auth_path),
        ] {
            let assert_file_error = || {
                let err = config(&[(name, path.to_str().unwrap())]).unwrap_err();
                assert!(err.contains(name));
                assert!(!err.contains("sentinel"));
                assert!(!err.contains(path.to_str().unwrap()));
            };
            fs::write(&path, b"{\"sentinel\":").unwrap();
            assert_file_error();
            fs::remove_file(&path).unwrap();
            assert_file_error();
        }
        fs::remove_dir(dir).unwrap();
    }

    #[test]
    fn defaults_to_anonymous_and_thirty_seconds_without_default_credentials() {
        for auth in [
            None,
            Some("{}"),
            Some(r#"{"other":{"username":"a","password":"b"}}"#),
        ] {
            let mut vars = vec![
                ("BRIDGE_CONFIG", LOCAL),
                ("AUTH_MODE", "basic"),
                ("AUTH_USER", "inbound"),
                ("AUTH_PASS", "inbound-secret"),
            ];
            if let Some(raw) = auth {
                vars.push(("BRIDGE_AUTH", raw));
            }
            let bridge = config(&vars).unwrap().bridge.unwrap();
            assert_eq!(bridge.retry_budget, Duration::from_secs(30));
            assert_eq!(bridge.cooldown, Duration::from_secs(30));
            assert_eq!(bridge.groups[0].min_blob_bytes_per_second, 0);
            assert!(bridge.groups[0].endpoints[0].authorization.is_none());
        }
        assert!(config(&[("BRIDGE_AUTH", AUTH)]).unwrap().bridge.is_none());
        let explicit = r#"{"groups":[{"endpoints":[{"address":"a","authRef":"default"}]}]}"#;
        let error = config(&[("BRIDGE_CONFIG", explicit)]).unwrap_err();
        assert!(error.contains("groups[0].endpoints[0].authRef"));
    }

    #[test]
    fn rejects_invalid_blob_rates_without_echoing_values() {
        for value in [
            json!(null),
            json!(-1),
            json!(1.5),
            json!(true),
            json!(4294967296u64),
            json!("sentinel"),
        ] {
            let mut raw: serde_json::Value = serde_json::from_str(LOCAL).unwrap();
            raw["groups"][0]["minBlobBytesPerSecond"] = value;
            let error = config(&[("BRIDGE_CONFIG", &raw.to_string())]).unwrap_err();
            assert!(error.contains("groups[0].minBlobBytesPerSecond"), "{error}");
            assert!(!error.contains("sentinel"));
        }
    }

    #[test]
    fn rejects_conflicting_and_empty_sources_even_when_explicitly_empty() {
        for (name, file) in [
            ("BRIDGE_CONFIG", "BRIDGE_CONFIG_FILE"),
            ("BRIDGE_AUTH", "BRIDGE_AUTH_FILE"),
        ] {
            let error = config(&[(name, ""), (file, "sentinel")]).unwrap_err();
            assert!(error.contains(name) && error.contains(file));
            assert!(!error.contains("sentinel"));
            for (key, value) in [(name, ""), (name, "  "), (file, "")] {
                assert!(config(&[(key, value)]).unwrap_err().contains(key));
            }
        }
    }

    #[test]
    fn rejects_invalid_shapes_and_reports_field_paths_without_values() {
        for (raw, field) in [
            ("{}", "groups"),
            (r#"{"groups":[]}"#, "groups"),
            (r#"{"groups":null}"#, "groups"),
            (r#"{"groups":[{}]}"#, "groups[0].endpoints"),
            (r#"{"groups":[{"endpoints":[]}]}"#, "groups[0].endpoints"),
            (
                r#"{"groups":[{"endpoints":[{}]}]}"#,
                "groups[0].endpoints[0].address",
            ),
            (
                r#"{"groups":[{"endpoints":[{"address":null}]}]}"#,
                "groups[0].endpoints[0].address",
            ),
            (
                r#"{"groups":[{"registries":null}]}"#,
                "groups[0].registries",
            ),
            (r#"{"groups":[{"registries":[]}]}"#, "groups[0].registries"),
            (
                r#"{"groups":[{"registries":["a","*"]}]}"#,
                "groups[0].registries[1]",
            ),
            (
                r#"{"groups":[{"registries":["*","*"]}]}"#,
                "groups[0].registries[0]",
            ),
            (
                r#"{"groups":[{"registries":[null]}]}"#,
                "groups[0].registries[0]",
            ),
            (r#"{"cooldown":null}"#, "cooldown"),
            (r#"{"retryBudget":null}"#, "retryBudget"),
            (
                r#"{"groups":[{"endpoints":[{"address":"a","authRef":null}]}]}"#,
                "groups[0].endpoints[0].authRef",
            ),
            (
                r#"{"groups":[{"endpoints":[{"address":"a","authRef":"sentinel"}]}]}"#,
                "groups[0].endpoints[0].authRef",
            ),
        ] {
            let error = config(&[("BRIDGE_CONFIG", raw), ("BRIDGE_AUTH", AUTH)]).unwrap_err();
            assert!(error.contains(&format!("BRIDGE_CONFIG.{field}")), "{error}");
            assert!(!error.contains("sentinel"));
        }
        for raw in [
            r#"{"groups":[{"endpoints":[["a"]]}]}"#,
            r#"{"groups":[{"endpoints":[{"address":"a","address":"b"}]}]}"#,
            r#"{"groups":[],"groups":[{"endpoints":[{"address":"a"}]}]}"#,
            r#"{"groups":[{"endpoints":[{"address":"a"}],"sentinel":"bad"}]}"#,
            r#"{"groups":[{"endpoints":[{"address":"a"}]}]} {}"#,
        ] {
            let error = config(&[("BRIDGE_CONFIG", raw)]).unwrap_err();
            assert!(error.contains("BRIDGE_CONFIG"));
            assert!(!error.contains("sentinel"));
        }
    }

    #[test]
    fn rejects_invalid_durations_and_credentials_without_disclosing_secrets() {
        for field in ["retryBudget", "cooldown"] {
            for value in [
                "",
                "0s",
                "-1m",
                "1.5s",
                "4294967296s",
                "49711d",
                "18446744073709551615d",
                "sentinel",
            ] {
                let mut settings: serde_json::Value = serde_json::from_str(LOCAL).unwrap();
                settings[field] = json!(value);
                let error = config(&[("BRIDGE_CONFIG", &settings.to_string())]).unwrap_err();
                assert!(error.contains(field));
                assert!(!error.contains("sentinel"));
            }
        }
        for raw in [
            "[]",
            r#"{"":{"username":"a","password":"sentinel"}}"#,
            r#"{"sentinel":{"username":"a:b","password":"p"}}"#,
            r#"{"sentinel":{"username":"a","password":null}}"#,
            r#"{"sentinel":{"username":"a","password":"\n"}}"#,
            r#"{"sentinel":{"username":"a","password":"p","trustedrealms":[]}}"#,
            r#"{"sentinel":{"username":"a","password":"","password":"p"}}"#,
            r#"{"sentinel":{"username":"a","password":"p"},"sentinel":{"username":"a","password":"p"}}"#,
        ] {
            let error = config(&[("BRIDGE_CONFIG", LOCAL), ("BRIDGE_AUTH", raw)]).unwrap_err();
            assert!(error.contains("BRIDGE_AUTH"));
            assert!(!error.contains("sentinel"));
        }
    }

    fn addresses<'a>(config: &'a Config, upstream: &str) -> Vec<&'a str> {
        config
            .bridge_groups(upstream)
            .flat_map(|group| &group.endpoints)
            .map(|endpoint| endpoint.address.as_str())
            .collect()
    }

    #[test]
    fn matches_local_exact_and_wildcard_groups_in_declaration_order() {
        let raw = r#"{"groups":[
            {"endpoints":[{"address":"A:443"},{"address":"b"}]},
            {"registries":["docker.io:443","GHCR.io"],"endpoints":[{"address":"c"}]},
            {"registries":["*"],"endpoints":[{"address":"d"}]}
        ]}"#;
        let cfg = config(&[("BRIDGE_CONFIG", raw)]).unwrap();
        for (query, expected, order) in [
            ("ns=Docker.IO", DOCKER_HUB, "abcd"),
            ("ns=REGISTRY-1.DOCKER.IO%3A443", DOCKER_HUB, "abcd"),
            ("ns=ghcr.io:443", "ghcr.io", "abcd"),
            ("ns=Quay.io", "quay.io", "abd"),
            ("ns=Harbor.test:5000", "harbor.test:5000", "d"),
            ("ns=ghcr.io:444", "ghcr.io:444", "d"),
        ] {
            let upstream = cfg.resolve_upstream(Some(query), None).unwrap();
            assert_eq!(upstream, expected);
            assert_eq!(addresses(&cfg, &upstream).concat(), order);
        }
    }

    #[test]
    fn normalizes_local_allowlist_and_keeps_the_first_selector() {
        let cfg = config(&[
            ("BRIDGE_CONFIG", LOCAL),
            ("MODE", "route"),
            ("UPSTREAM", "Default.TEST:443"),
            (
                "ROUTES",
                r#"{"custom":"Mirror.Test:443","hub":"DOCKER.IO:443"}"#,
            ),
        ])
        .unwrap();
        for (query, host, expected) in [
            ("", None, "default.test"),
            ("ns=default.test", None, "default.test"),
            ("ns=mirror.test", None, "mirror.test"),
            ("", Some("CUSTOM.test:9443"), "mirror.test"),
            ("hubhost=hub.test", Some("custom.test"), DOCKER_HUB),
            (
                "ns=&ns=quay.io&hubhost=custom.test&hubhost=hub.test",
                None,
                "mirror.test",
            ),
            (
                "%6es=ghcr.io&ns=other.test&hubhost=hub.test",
                None,
                "ghcr.io",
            ),
        ] {
            assert_eq!(cfg.resolve_upstream(Some(query), host).unwrap(), expected);
        }
        for query in ["ns=mirror.test:444", "ns=other.test&ns=ghcr.io"] {
            assert!(cfg.resolve_upstream(Some(query), None).is_err());
        }
    }

    #[test]
    fn exact_groups_admit_external_registries_and_restrict_routes_and_fallbacks() {
        let raw = r#"{"groups":[
            {"registries":["Private.Test:5443"],"endpoints":[{"address":"a"}]},
            {"registries":["private.test:5443"],"endpoints":[{"address":"A:443"}]}
        ]}"#;
        let cfg = config(&[("MODE", "route"), ("BRIDGE_CONFIG", raw)]).unwrap();
        let upstream = cfg
            .resolve_upstream(Some("ns=PRIVATE.test%3A5443"), None)
            .unwrap();
        assert_eq!(upstream, "private.test:5443");
        assert_eq!(addresses(&cfg, &upstream), ["a", "a"]);
        assert!(cfg.resolve_upstream(None, None).is_err());
        assert!(cfg.resolve_upstream(None, Some("ghcr.example")).is_err());
        assert!(
            cfg.resolve_upstream(Some("hubhost=quay.example"), None)
                .is_err()
        );
        for query in ["ns=private.test", "ns=ghcr.io", "ns=docker.io"] {
            assert!(cfg.resolve_upstream(Some(query), None).is_err());
        }
    }

    #[test]
    fn rejects_invalid_authorities_even_for_wildcard_groups() {
        let wildcard = r#"{"groups":[{"registries":["*"],"endpoints":[{"address":"a"}]}]}"#;
        let cfg = config(&[("BRIDGE_CONFIG", wildcard)]).unwrap();
        for host in [
            "https://a",
            "a/",
            "a\\b",
            "a:0",
            "a:",
            "a:65536",
            "user:sentinel@a",
            "a?b",
            "a#b",
            "*.test",
            "a..test",
            "a%2etest",
            "a b",
            "a\nb",
            "-bad",
        ] {
            let query = form_urlencoded::Serializer::new(String::new())
                .append_pair("ns", host)
                .finish();
            assert!(cfg.resolve_upstream(Some(&query), None).is_err(), "{host}");
            let bad_address = json!({"groups":[{"endpoints":[{"address":host}]}]});
            let bad_registry =
                json!({"groups":[{"registries":[host],"endpoints":[{"address":"a"}]}]});
            for (value, field) in [
                (bad_address, "endpoints[0].address"),
                (bad_registry, "registries[0]"),
            ] {
                let error = config(&[("BRIDGE_CONFIG", &value.to_string())]).unwrap_err();
                assert!(error.contains(field));
                assert!(!error.contains("sentinel"));
            }
        }
        assert!(cfg.resolve_upstream(Some("ns=*"), None).is_err());
    }

    #[test]
    fn direct_mode_preserves_existing_normalization_and_first_ns_behavior() {
        let cfg = config(&[("MODE", "route"), ("UPSTREAM", "Custom.TEST:443")]).unwrap();
        assert_eq!(cfg.resolve_upstream(None, None).unwrap(), "Custom.TEST:443");
        assert_eq!(
            cfg.resolve_upstream(Some("ns=&ns=ghcr.io"), None).unwrap(),
            "Custom.TEST:443"
        );
        assert_eq!(
            cfg.resolve_upstream(Some("ns=docker.io&ns=quay.io"), None)
                .unwrap(),
            DOCKER_HUB
        );
        assert!(
            cfg.resolve_upstream(Some("ns=external.test&ns=quay.io"), None)
                .is_err()
        );
        assert!(cfg.bridge_groups(DOCKER_HUB).next().is_none());
        assert!(cfg.resolve_upstream(Some("ns=custom.test"), None).is_err());
        assert_eq!(
            cfg.resolve_target(Some("ns=custom.test"), None, true)
                .unwrap(),
            "Custom.TEST:443"
        );
        let legacy = config(&[("ROUTES", r#"{"mirror":"my_registry:5000"}"#)]).unwrap();
        for peer in [true, false] {
            assert_eq!(
                legacy
                    .resolve_target(Some("ns=MY_REGISTRY:5000"), None, peer)
                    .unwrap(),
                "my_registry:5000"
            );
            assert!(
                legacy
                    .resolve_target(Some("ns=other.test"), None, peer)
                    .is_err()
            );
        }
    }
}
