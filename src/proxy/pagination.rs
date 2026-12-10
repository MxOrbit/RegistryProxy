use axum::http::{HeaderMap, HeaderValue, header::LINK};
use reqwest::Url;

use super::query::{PAGINATION_KEYS, is_pagination_path, valid_query_encoding};

/// Keeps next-page requests on the original proxy path and pins the selected registry.
pub(super) fn rewrite_next_links(
    headers: &mut HeaderMap,
    upstream_url: &Url,
    client_path: &str,
    upstream: &str,
) {
    if !is_pagination_path(client_path) || !headers.contains_key(LINK) {
        return;
    }

    let values: Vec<_> = headers
        .get_all(LINK)
        .iter()
        .filter_map(|value| std::str::from_utf8(value.as_bytes()).ok())
        .filter_map(|value| {
            let links: Vec<_> = split_fields(value, b',')
                .filter_map(|link| {
                    let (target, parameters) = link.strip_prefix('<')?.split_once('>')?;
                    if target.contains('<') {
                        return None;
                    }
                    if is_next(parameters.trim())? {
                        let query = next_query(upstream_url, target, upstream)?;
                        Some(format!("<{client_path}?{query}>; rel=\"next\""))
                    } else {
                        Some(link.to_owned())
                    }
                })
                .collect();
            if links.is_empty() {
                return None;
            }
            HeaderValue::from_str(&links.join(", ")).ok()
        })
        .collect();

    headers.remove(LINK);
    for value in values {
        headers.append(LINK, value);
    }
}

fn next_query(upstream_url: &Url, target: &str, upstream: &str) -> Option<String> {
    let (reference, _) = target.split_once('#').unwrap_or((target, ""));
    if !reference.contains('?') || target.bytes().any(|byte| byte.is_ascii_whitespace()) {
        return None;
    }
    let url = upstream_url.join(reference).ok()?;
    if !matches!(url.scheme(), "http" | "https") || url.path() != upstream_url.path() {
        return None;
    }
    if !valid_query_encoding(url.query()?) {
        return None;
    }

    let mut pagination = url
        .query_pairs()
        .filter(|(key, _)| PAGINATION_KEYS.contains(&key.as_ref()))
        .peekable();
    // An empty pagination query would send the client back to the first page.
    pagination.peek()?;
    let mut query = form_urlencoded::Serializer::new(String::new());
    query.extend_pairs(pagination).append_pair("ns", upstream);
    Some(query.finish())
}

fn is_next(parameters: &str) -> Option<bool> {
    if !parameters.is_empty() && !parameters.starts_with(';') {
        return None;
    }
    let mut next = false;
    for parameter in split_fields(parameters, b';') {
        let (name, value) = parameter.split_once('=').unwrap_or((parameter, ""));
        if name.trim().eq_ignore_ascii_case("rel") {
            let value = value.trim();
            if let Some(quoted) = value.strip_prefix('"') {
                let mut chars = quoted.strip_suffix('"')?.chars();
                let mut decoded = String::new();
                while let Some(ch) = chars.next() {
                    match ch {
                        '"' => return None,
                        '\\' => decoded.push(chars.next()?),
                        _ => decoded.push(ch),
                    }
                }
                next |= has_next_relation(&decoded);
            } else {
                if value.is_empty() || value.contains('"') {
                    return None;
                }
                next |= has_next_relation(value);
            }
        }
    }
    Some(next)
}

fn has_next_relation(value: &str) -> bool {
    value
        .split_ascii_whitespace()
        .any(|relation| relation.eq_ignore_ascii_case("next"))
}

/// Splits link entries or parameters while skipping quoted strings and bracketed URI references.
/// An unterminated string or reference consumes the ambiguous remainder of the header.
fn split_fields(value: &str, delimiter: u8) -> impl Iterator<Item = &str> {
    let mut remaining = Some(value);
    std::iter::from_fn(move || {
        let value = remaining.take()?;
        let mut bytes = value.bytes().enumerate();
        while let Some((index, byte)) = bytes.next() {
            match byte {
                b'<' if delimiter == b',' => {
                    bytes.find(|(_, byte)| *byte == b'>')?;
                }
                b'"' => loop {
                    match bytes.next()?.1 {
                        b'"' => break,
                        b'\\' => {
                            bytes.next()?;
                        }
                        _ => {}
                    }
                },
                byte if byte == delimiter => {
                    remaining = Some(&value[index + 1..]);
                    return Some(value[..index].trim());
                }
                _ => {}
            }
        }
        Some(value.trim())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rewrites_absolute_and_relative_targets_to_original_proxy_path() {
        let upstream_url =
            Url::parse("https://registry-1.docker.io/v2/library/nginx/tags/list?n=2").unwrap();
        for target in [
            "https://user:secret@registry.example/v2/library/nginx/tags/list",
            "//registry.example/v2/library/nginx/tags/list",
            "/v2/library/nginx/tags/list",
            "list",
            "",
        ] {
            let mut headers = HeaderMap::new();
            headers.insert(
                LINK,
                HeaderValue::from_str(&format!(
                    "<{target}?n=2&token=secret&last=a%2Fb%2Bc&ns=untrusted&hubhost=other#fragment>; rel=next"
                ))
                .unwrap(),
            );
            rewrite_next_links(
                &mut headers,
                &upstream_url,
                "/v2/nginx/tags/list",
                "registry-1.docker.io",
            );
            assert_eq!(
                headers[LINK],
                "</v2/nginx/tags/list?n=2&last=a%2Fb%2Bc&ns=registry-1.docker.io>; rel=\"next\""
            );
        }
    }

    #[test]
    fn handles_multiple_fields_relations_and_quoted_delimiters() {
        let upstream_url = Url::parse("https://quay.io/v2/_catalog").unwrap();
        let mut headers = HeaderMap::new();
        headers.append(
            LINK,
            HeaderValue::from_static(
                r#"</help?topics=a,b>; rel=help; title="x, y; rel=next", <?%6e=2&last=a,b>; title="a\"; b"; REL="alternate NeXt""#,
            ),
        );
        headers.append(
            LINK,
            HeaderValue::from_static(r#"<?last=abc>; rel="ne\xt", </help>; rel=prev"#),
        );
        rewrite_next_links(&mut headers, &upstream_url, "/v2/_catalog", "quay.io:5443");
        assert_eq!(
            headers.get_all(LINK).iter().collect::<Vec<_>>(),
            [
                r#"</help?topics=a,b>; rel=help; title="x, y; rel=next", </v2/_catalog?n=2&last=a%2Cb&ns=quay.io%3A5443>; rel="next""#,
                r#"</v2/_catalog?last=abc&ns=quay.io%3A5443>; rel="next", </help>; rel=prev"#,
            ]
        );
    }

    #[test]
    fn drops_unsafe_next_entries_and_keeps_other_links() {
        let upstream_url = Url::parse("https://quay.io/v2/_catalog?n=2").unwrap();
        let mut headers = HeaderMap::new();
        for value in [
            "</v2/other/tags/list?n=2>; rel=next, </>; rel=help",
            "<?token=secret>; rel=next",
            "<?last=abc;token=secret>; rel=next",
            "<?last=%FF>; rel=next",
            "<?last=%GG>; rel=next",
            "<#fragment?n=2>; rel=next",
            "<ftp://quay.io/v2/_catalog?n=2>; rel=next",
            r#"<?n=2>; rel="next"; title="unterminated"#,
        ] {
            headers.append(LINK, HeaderValue::from_static(value));
        }
        rewrite_next_links(&mut headers, &upstream_url, "/v2/_catalog", "quay.io");
        assert_eq!(
            headers.get_all(LINK).iter().collect::<Vec<_>>(),
            ["</>; rel=help"]
        );
    }
}
