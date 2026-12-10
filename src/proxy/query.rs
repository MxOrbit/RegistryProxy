use super::UpstreamError;

pub(super) const PAGINATION_KEYS: [&str; 2] = ["n", "last"];

pub(super) fn is_pagination_path(path: &str) -> bool {
    path == "/v2/_catalog"
        || path
            .strip_prefix("/v2/")
            .and_then(|rest| rest.strip_suffix("/tags/list"))
            .is_some_and(has_repository)
}

fn is_referrers_path(path: &str) -> bool {
    path.strip_prefix("/v2/")
        .and_then(|rest| rest.rsplit_once('/'))
        .is_some_and(|(prefix, digest)| {
            !digest.is_empty()
                && prefix
                    .strip_suffix("/referrers")
                    .is_some_and(has_repository)
        })
}

fn has_repository(name: &str) -> bool {
    name.split('/').all(|segment| !segment.is_empty())
}

pub(super) fn valid_query_encoding(query: &str) -> bool {
    // Some query parsers treat a raw semicolon as a field separator.
    if query.contains(';') {
        return false;
    }
    if !query.contains('%') {
        return true;
    }

    let mut decoded = Vec::with_capacity(query.len());
    let mut bytes = query.bytes();
    while let Some(byte) = bytes.next() {
        if byte == b'%' {
            let high = bytes.next().and_then(|byte| char::from(byte).to_digit(16));
            let low = bytes.next().and_then(|byte| char::from(byte).to_digit(16));
            let (Some(high), Some(low)) = (high, low) else {
                return false;
            };
            decoded.push((high * 16 + low) as u8);
        } else {
            decoded.push(byte);
        }
    }
    // Form delimiters and `+` are ASCII, so they cannot complete a UTF-8 sequence.
    std::str::from_utf8(&decoded).is_ok()
}

/// Validates the canonical client query and removes the selectors used for routing.
pub(super) fn upstream_query(
    path: &str,
    query: Option<&str>,
) -> Result<Option<String>, UpstreamError> {
    let query = query.unwrap_or_default();
    if !valid_query_encoding(query) {
        return Err(UpstreamError::InvalidTarget);
    }
    let allowed: &[&str] = if is_pagination_path(path) {
        &PAGINATION_KEYS
    } else if is_referrers_path(path) {
        &["artifactType"]
    } else {
        &[]
    };

    let mut forwarded = String::new();
    for field in query.split('&').filter(|field| !field.is_empty()) {
        let (encoded_key, value) = field
            .split_once('=')
            .map_or((field, None), |(key, value)| (key, Some(value)));
        let Some((key, _)) = form_urlencoded::parse(encoded_key.as_bytes()).next() else {
            return Err(UpstreamError::InvalidTarget);
        };
        if matches!(key.as_ref(), "ns" | "hubhost") {
            continue;
        }
        if !allowed.contains(&key.as_ref()) {
            return Err(UpstreamError::InvalidTarget);
        }

        // The matched keys are ASCII literals. Keep the original encoding of opaque values.
        if !forwarded.is_empty() {
            forwarded.push('&');
        }
        forwarded.push_str(&key);
        if let Some(value) = value {
            forwarded.push('=');
            forwarded.push_str(value);
        }
    }
    Ok((!forwarded.is_empty()).then_some(forwarded))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_selectors_and_preserves_value_encoding_and_order() {
        for path in ["/v2/org/image/tags/list", "/v2/_catalog"] {
            let query = "%6Es=quay.io&%6E=1&last=a%2fb+%3B%26%3D%C3%A9&hub%68ost=m.example&n=2";
            assert_eq!(
                upstream_query(path, Some(query)).unwrap().as_deref(),
                Some("n=1&last=a%2fb+%3B%26%3D%C3%A9&n=2")
            );
        }
        for query in [None, Some(""), Some("&&%6Es=quay.io&hubhost=m.example&")] {
            assert_eq!(upstream_query("/v2/", query).unwrap(), None);
        }
    }

    #[test]
    fn allows_only_endpoint_parameters() {
        let referrers = "/v2/org/image/referrers/sha256:abcd";
        assert_eq!(
            upstream_query(referrers, Some("artifact%54ype=foo%2Fbar%2Bbaz"))
                .unwrap()
                .as_deref(),
            Some("artifactType=foo%2Fbar%2Bbaz")
        );
        for (path, query) in [
            (referrers, "n=1"),
            (referrers, "last=abc"),
            ("/v2/org/image/referrers/", "artifactType=foo"),
            ("/v2/org/image/referrers/a/b", "artifactType=foo"),
            ("/v2/org/image/tags/list", "artifactType=foo"),
            ("/v2/org/image/tags/list/", "n=1"),
            ("/v2//tags/list", "n=1"),
            ("/v2/", "n=1"),
            ("/v2/org/image/manifests/tag", "last=abc"),
            ("/v2/org/image/blobs/sha256:abcd", "X-Amz-Signature=abc"),
        ] {
            assert!(matches!(
                upstream_query(path, Some(query)),
                Err(UpstreamError::InvalidTarget)
            ));
        }
    }

    #[test]
    fn rejects_unrecognized_decoded_names_and_raw_semicolons() {
        for query in [
            "N=1",
            "n+=1",
            "n%00=1",
            "n%ff=1",
            "n%2=1",
            "%256e=1",
            "=1",
            "n=1&%74oken=abc",
            "last=a;token=abc",
            "ns=quay.io;hubhost=other",
        ] {
            assert!(matches!(
                upstream_query("/v2/_catalog", Some(query)),
                Err(UpstreamError::InvalidTarget)
            ));
        }
    }

    #[test]
    fn rejects_malformed_value_encoding_including_routing_selectors() {
        for query in ["ns=%GG", "last=%FF", "last=%", "last=%2", "n=%C3&last=%A9"] {
            assert!(matches!(
                upstream_query("/v2/_catalog", Some(query)),
                Err(UpstreamError::InvalidTarget)
            ));
        }
    }
}
