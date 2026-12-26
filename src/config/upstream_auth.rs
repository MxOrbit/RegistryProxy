use std::{collections::BTreeMap, fmt, fs};

use axum::http::HeaderValue;
use reqwest::Url;
use serde_json::{Deserializer, Map, Value};

use crate::auth::expected_header;

#[derive(Clone, Default)]
pub(super) struct UpstreamAuth(BTreeMap<HttpsOrigin, UpstreamCredential>);

impl fmt::Debug for UpstreamAuth {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("UpstreamAuth")
            .field("registry_count", &self.0.len())
            .finish()
    }
}

impl UpstreamAuth {
    pub(super) fn load(path: &str) -> Result<Self, String> {
        let raw = fs::read_to_string(path)
            .map_err(|err| format!("failed to read UPSTREAM_AUTH_FILE: {}", err.kind()))?;
        Self::parse(&raw).map_err(|reason| format!("invalid UPSTREAM_AUTH_FILE: {reason}"))
    }

    pub(super) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub(super) fn credential(&self, upstream: &str) -> Option<&UpstreamCredential> {
        if self.is_empty() {
            return None;
        }
        self.0.get(&HttpsOrigin::parse_authority(upstream)?)
    }

    fn parse(raw: &str) -> Result<Self, &'static str> {
        let mut entries = BTreeMap::new();
        read_credentials(raw, |authority, input| {
            let origin = HttpsOrigin::parse_authority(&authority)
                .ok_or("expected a registry host with an optional port as the key")?;
            let std::collections::btree_map::Entry::Vacant(entry) = entries.entry(origin) else {
                return Err("duplicate canonical registry key");
            };
            entry.insert(UpstreamCredential::parse(input)?);
            Ok(())
        })?;
        Ok(Self(entries))
    }
}

const INVALID_JSON: &str = "expected one JSON object of registry credentials";

pub(super) fn read_credentials(
    mut raw: &str,
    read_member: impl FnMut(String, &mut &str) -> Result<(), &'static str>,
) -> Result<(), &'static str> {
    read_json_object(&mut raw, read_member)?;
    if !trim_json_space(raw).is_empty() {
        return Err(INVALID_JSON);
    }
    Ok(())
}

fn trim_json_space(input: &str) -> &str {
    input.trim_start_matches([' ', '\t', '\n', '\r'])
}

// Read members individually so duplicate keys reach validation before insertion.
fn read_json_object(
    input: &mut &str,
    mut read_member: impl FnMut(String, &mut &str) -> Result<(), &'static str>,
) -> Result<(), &'static str> {
    *input = trim_json_space(input)
        .strip_prefix('{')
        .ok_or(INVALID_JSON)?;
    if !trim_json_space(input).starts_with('}') {
        loop {
            let Value::String(key) = read_json_value(input)? else {
                return Err(INVALID_JSON);
            };
            *input = trim_json_space(input)
                .strip_prefix(':')
                .ok_or(INVALID_JSON)?;
            read_member(key, input)?;
            let Some(rest) = trim_json_space(input).strip_prefix(',') else {
                break;
            };
            *input = rest;
        }
    }
    *input = trim_json_space(input)
        .strip_prefix('}')
        .ok_or(INVALID_JSON)?;
    Ok(())
}

fn read_json_value(input: &mut &str) -> Result<Value, &'static str> {
    let mut parser = Deserializer::from_str(input).into_iter();
    let value = parser
        .next()
        .ok_or(INVALID_JSON)?
        .map_err(|_| INVALID_JSON)?;
    *input = &input[parser.byte_offset()..];
    Ok(value)
}

#[derive(Clone)]
pub(crate) struct UpstreamCredential {
    authorization: HeaderValue,
    identity: String,
    trusted_realms: Vec<HttpsOrigin>,
}

impl UpstreamCredential {
    fn parse(input: &mut &str) -> Result<Self, &'static str> {
        let (identity, authorization, mut fields) = read_basic_credential(input)?;
        let trusted_realms = match fields.remove("trustedrealms") {
            None => Vec::new(),
            Some(Value::Array(realms)) => realms
                .iter()
                .map(|realm| {
                    realm
                        .as_str()
                        .and_then(HttpsOrigin::parse_realm)
                        .ok_or("trustedrealms entries must be HTTPS origins")
                })
                .collect::<Result<_, _>>()?,
            _ => return Err("trustedrealms must be an array of HTTPS origins"),
        };
        if !fields.is_empty() {
            return Err("unexpected field in a credential object");
        }

        Ok(Self {
            authorization,
            identity,
            trusted_realms,
        })
    }

    pub(crate) fn authorization(&self) -> &HeaderValue {
        &self.authorization
    }

    pub(crate) fn identity(&self) -> &str {
        &self.identity
    }

    pub(crate) fn trusts_realm(&self, url: &Url) -> bool {
        url.scheme() == "https"
            && url.username().is_empty()
            && url.password().is_none()
            && self.trusted_realms.iter().any(|origin| {
                url.host_str() == Some(origin.host.as_str())
                    && url.port_or_known_default() == Some(origin.port)
            })
    }
}

pub(super) fn read_basic_credential(
    input: &mut &str,
) -> Result<(String, HeaderValue, Map<String, Value>), &'static str> {
    let mut fields = Map::new();
    read_json_object(input, |name, input| {
        if fields.insert(name, read_json_value(input)?).is_some() {
            return Err("duplicate field in a credential object");
        }
        Ok(())
    })?;
    let identity = credential_field(fields.remove("username"))
        .filter(|name| !name.contains(':'))
        .ok_or("username must be a nonempty string without colons or control characters")?;
    let password = credential_field(fields.remove("password"))
        .ok_or("password must be a nonempty string without control characters")?;
    let mut authorization = HeaderValue::from_bytes(&expected_header(&identity, &password))
        .map_err(|_| "could not build the Basic authorization header")?;
    authorization.set_sensitive(true);
    Ok((identity, authorization, fields))
}

fn credential_field(value: Option<Value>) -> Option<String> {
    match value {
        Some(Value::String(value))
            if !value.trim().is_empty() && !value.chars().any(char::is_control) =>
        {
            Some(value)
        }
        _ => None,
    }
}

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct HttpsOrigin {
    host: String,
    port: u16,
}

impl HttpsOrigin {
    fn parse_realm(value: &str) -> Option<Self> {
        let (scheme, authority) = value.split_once("://")?;
        if !scheme.eq_ignore_ascii_case("https") {
            return None;
        }
        Self::parse_authority(authority.strip_suffix('/').unwrap_or(authority))
    }

    pub(super) fn authority(self) -> String {
        if self.port == 443 {
            self.host
        } else {
            format!("{}:{}", self.host, self.port)
        }
    }

    pub(super) fn parse_authority(authority: &str) -> Option<Self> {
        // Reject syntax that URL parsing can discard or normalize away, including
        // empty userinfo, percent escapes and a port separator without a port.
        if authority.contains(['/', '\\', '@', '?', '#', '*', '%'])
            || authority.ends_with(':')
            || authority
                .chars()
                .any(|c| c.is_whitespace() || c.is_control())
        {
            return None;
        }
        let url = Url::parse(&format!("https://{authority}")).ok()?;
        let host = url.host_str()?;
        if !host.starts_with('[') && !valid_hostname(host) {
            return None;
        }
        Some(Self {
            host: host.to_owned(),
            port: url.port_or_known_default().filter(|&port| port != 0)?,
        })
    }
}

fn valid_hostname(host: &str) -> bool {
    let host = host.strip_suffix('.').unwrap_or(host);
    host.len() <= 253
        && host.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const CREDENTIAL: &str = r#"{"username":"robot$pull","password":"secret:token"}"#;

    #[test]
    fn matches_the_exact_normalized_registry() {
        let auth = UpstreamAuth::parse(&format!(
            r#"{{"Registry.Example:443":{CREDENTIAL},"[2001:0DB8::1]:8443":{CREDENTIAL}}}"#,
        ))
        .unwrap();
        let credential = auth.credential("registry.example").unwrap();
        assert_eq!(credential.identity(), "robot$pull");
        assert!(credential.authorization().is_sensitive());
        assert_eq!(
            credential.authorization().to_str().unwrap(),
            "Basic cm9ib3QkcHVsbDpzZWNyZXQ6dG9rZW4=",
        );
        assert!(auth.credential("[2001:db8::1]:8443").is_some());
        for upstream in [
            "registry.example:8443",
            "sub.registry.example",
            "[2001:db8::1]",
        ] {
            assert!(auth.credential(upstream).is_none(), "{upstream}");
        }
    }

    #[test]
    fn trusts_only_explicit_https_origins() {
        let auth = UpstreamAuth::parse(
            r#"{"registry.example":{"username":"user","password":"secret","trustedrealms":["https://Auth.Example:443/","https://auth.example:8443"]}}"#,
        )
        .unwrap();
        let credential = auth.credential("registry.example").unwrap();
        for realm in [
            "https://auth.example/token?scope=pull",
            "https://auth.example:8443/token",
        ] {
            assert!(
                credential.trusts_realm(&Url::parse(realm).unwrap()),
                "{realm}"
            );
        }
        for realm in [
            "http://auth.example:443/token",
            "https://auth.example:9443/token",
            "https://sub.auth.example/token",
            "https://auth.example.attacker.test/token",
            "https://user@auth.example/token",
            "https://registry.example/token",
            "https://auth.docker.io/token",
        ] {
            assert!(
                !credential.trusts_realm(&Url::parse(realm).unwrap()),
                "{realm}"
            );
        }
    }

    #[test]
    fn rejects_duplicate_registry_keys_before_they_can_be_overwritten() {
        for duplicate in [
            "registry.example",
            "Registry.Example:443",
            r"registry\u002eexample",
        ] {
            let raw = format!(r#"{{"registry.example":{CREDENTIAL},"{duplicate}":{CREDENTIAL}}}"#);
            assert_eq!(
                UpstreamAuth::parse(&raw).unwrap_err(),
                "duplicate canonical registry key",
            );
        }
    }

    #[test]
    fn rejects_invalid_authorities_and_realms() {
        for host in [
            "",
            "*.example",
            "https://example.test",
            "example.test/",
            "example.test:",
            "example.test:65536",
            "@example.test",
            "example.test?q=1",
            "example.test#x",
            "example..test",
            "ex ample.test",
            "example.test\\path",
            "example%2etest",
        ] {
            let fields: Value = serde_json::from_str(CREDENTIAL).unwrap();
            let raw = json!({ host: fields }).to_string();
            assert!(UpstreamAuth::parse(&raw).is_err(), "{host}");
        }
        for realm in [
            "http://example.test",
            "https://*.example.test",
            "https://@example.test",
            "https://name:secret@example.test",
            "https://example.test//",
            "https://example.test/token",
            "https://example.test/?",
            "https://example.test/#",
            "https://example.test:",
        ] {
            let raw = json!({"registry.example": {
                "username": "user", "password": "secret", "trustedrealms": [realm],
            }})
            .to_string();
            assert!(UpstreamAuth::parse(&raw).is_err(), "{realm}");
        }
    }

    #[test]
    fn rejects_invalid_credentials_without_exposing_file_contents() {
        for fields in [
            r#"{"username":"hidden-secret"}"#,
            r#"{"username":"","password":"hidden-secret"}"#,
            r#"{"username":"user:bad","password":"hidden-secret"}"#,
            r#"{"username":"user","password":""}"#,
            r#"{"username":"user","password":42}"#,
            r#"{"username":"user","password":"hidden-secret\n"}"#,
            r#"{"username":"user","password":"hidden-secret","trustedrealms":null}"#,
            r#"{"username":"user","password":"hidden-secret","trustedrealms":[42]}"#,
            r#"{"username":"user","password":"hidden-secret","trustedrealm":[]}"#,
            r#"{"username":"user","password":"","password":"hidden-secret"}"#,
            r#"{"username":"user","password":"hidden-secret\q"}"#,
        ] {
            let raw = format!(r#"{{"registry.example":{fields}}}"#);
            let err = UpstreamAuth::parse(&raw).unwrap_err();
            assert!(!err.contains("hidden-secret"));
        }
        for raw in ["", "[]", "{} {}", "{,}", "{\u{c}}"] {
            assert_eq!(UpstreamAuth::parse(raw).unwrap_err(), INVALID_JSON);
        }
        assert!(UpstreamAuth::parse(" {\n} \t").unwrap().is_empty());
    }
}
