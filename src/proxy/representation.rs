use std::ops::Range;

use axum::http::{
    HeaderMap,
    header::{ACCEPT, RANGE},
};

pub(super) fn accepts(headers: &HeaderMap, content_type: &str) -> bool {
    if !headers.contains_key(ACCEPT) {
        return true;
    }
    let Some((media_type, subtype)) = media_pair(content_type) else {
        return false;
    };
    if media_type == "*" || subtype == "*" {
        return false;
    }

    let mut qualities = [None; 3];
    for header in headers.get_all(ACCEPT) {
        let Ok(value) = header.to_str() else {
            return false;
        };
        for item in value.split(',') {
            let (pattern, weight) = item.split_once(';').unwrap_or((item, "q=1"));
            let Some((kind, subkind)) = media_pair(pattern) else {
                return false;
            };
            let Some(quality) = parse_quality(weight.trim_ascii()) else {
                return false;
            };
            let specificity = if kind == "*" {
                if subkind != "*" {
                    return false;
                }
                0
            } else if !kind.eq_ignore_ascii_case(media_type) {
                continue;
            } else if subkind == "*" {
                1
            } else if subkind.eq_ignore_ascii_case(subtype) {
                2
            } else {
                continue;
            };

            let previous = qualities[specificity].get_or_insert(quality);
            if *previous != quality {
                *previous = 0;
            }
        }
    }
    qualities
        .into_iter()
        .flatten()
        .next_back()
        .is_some_and(|quality| quality > 0)
}

fn media_pair(value: &str) -> Option<(&str, &str)> {
    let (kind, subtype) = value.trim_ascii().split_once('/')?;
    for name in [kind, subtype] {
        if name == "*" {
            continue;
        }
        let (first, rest) = name.as_bytes().split_first()?;
        let valid = |byte: &u8| byte.is_ascii_alphanumeric() || b"!#$&^_.+-".contains(byte);
        if !first.is_ascii_alphanumeric() || !rest.iter().all(valid) {
            return None;
        }
    }
    Some((kind, subtype))
}

fn parse_quality(parameter: &str) -> Option<u16> {
    let (name, value) = parameter.split_once('=')?;
    if !name.eq_ignore_ascii_case("q") {
        return None;
    }
    let (whole, fraction) = value.split_once('.').unwrap_or((value, ""));
    if fraction.len() > 3 || !fraction.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let thousandths = fraction
        .bytes()
        .zip([100, 10, 1])
        .map(|(digit, scale)| u16::from(digit - b'0') * scale)
        .sum::<u16>();
    match whole {
        "0" => Some(thousandths),
        "1" if thousandths == 0 => Some(1000),
        _ => None,
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum ByteRange {
    From { start: u64, last: u64 },
    Suffix(u64),
}

impl ByteRange {
    pub(super) fn resolve(self, len: u64) -> Option<Range<u64>> {
        let interval = match self {
            Self::From { start, last } => start..last.saturating_add(1).min(len),
            Self::Suffix(count) => len.saturating_sub(count)..len,
        };
        (!interval.is_empty()).then_some(interval)
    }
}

pub(super) fn range(headers: &HeaderMap) -> Result<Option<ByteRange>, ()> {
    if headers
        .keys()
        .any(|name| name.as_str().starts_with("if-") || name == "if")
    {
        return Err(());
    }
    let mut values = headers.get_all(RANGE).into_iter();
    let Some(value) = values.next() else {
        return Ok(None);
    };
    if values.next().is_some() {
        return Err(());
    }
    let value = value.to_str().map_err(|_| ())?.trim_ascii();
    let (unit, spec) = value.split_once('=').ok_or(())?;
    if !unit.eq_ignore_ascii_case("bytes") {
        return Err(());
    }
    let (first, last) = spec.split_once('-').ok_or(())?;
    if first.is_empty() {
        return Ok(Some(ByteRange::Suffix(position(last)?)));
    }
    let start = position(first)?;
    let last = if last.is_empty() {
        u64::MAX
    } else {
        position(last)?
    };
    if last < start {
        return Err(());
    }
    Ok(Some(ByteRange::From { start, last }))
}

fn position(value: &str) -> Result<u64, ()> {
    if !value.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(());
    }
    value.parse().map_err(|_| ())
}

#[cfg(test)]
mod tests {
    use axum::http::{HeaderName, HeaderValue};

    use super::*;

    const MANIFEST: &str = "application/vnd.oci.image.manifest.v1+json";

    fn headers(name: HeaderName, value: &str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(name, HeaderValue::from_str(value).unwrap());
        headers
    }

    #[test]
    fn accepts_only_explicit_matches_or_absent_accept() {
        assert!(accepts(&HeaderMap::new(), MANIFEST));
        for value in [
            MANIFEST,
            "*/*",
            "APPLICATION/*",
            "text/plain, application/*; Q=0.001",
        ] {
            assert!(accepts(&headers(ACCEPT, value), MANIFEST), "{value}");
        }
        for value in [
            "",
            "text/*",
            "application/json",
            "application/*+json",
            "*",
            "*/json",
        ] {
            assert!(!accepts(&headers(ACCEPT, value), MANIFEST), "{value}");
        }
    }

    #[test]
    fn most_specific_range_controls_quality_across_fields_and_order() {
        for (broad, narrow, expected) in [
            ("*/*", "application/*;q=0", false),
            ("application/*", "application/json;q=0.000", false),
            ("*/*;q=0", "application/*;q=0.1", true),
            ("application/*;q=0", "Application/JSON;q=1.000", true),
            ("application/json;q=0.5", "application/json;q=0.50", true),
            ("application/json;q=1", "application/json;q=0.9", false),
        ] {
            for (first, second) in [(broad, narrow), (narrow, broad)] {
                let mut fields = headers(ACCEPT, first);
                fields.append(ACCEPT, HeaderValue::from_str(second).unwrap());
                assert_eq!(accepts(&fields, "application/json"), expected, "{fields:?}");
            }
        }
    }

    #[test]
    fn ambiguous_or_invalid_accept_bypasses_even_with_wildcard() {
        for item in [
            "application/json;profile=oci",
            "application/json;q=0;q=1",
            "application/json;q=1.001",
            "application/json;q=0.0001",
            "application/json;q=.5",
            "application/json;q=NaN",
            "application/json;q=+1",
            "application/json;q=",
            "application/**",
            "application/",
            "*/json",
            "invalid",
        ] {
            let fields = headers(ACCEPT, &format!("*/*, {item}"));
            assert!(!accepts(&fields, "application/json"), "{item}");
        }
        let mut fields = headers(ACCEPT, "*/*");
        assert!(!accepts(&fields, "application/json;profile=oci"));
        assert!(!accepts(&fields, "application/*"));
        fields.append(ACCEPT, HeaderValue::from_bytes(b"\xff").unwrap());
        assert!(!accepts(&fields, MANIFEST));
    }

    #[test]
    fn resolves_single_ranges_with_exclusive_end() {
        assert_eq!(range(&HeaderMap::new()), Ok(None));
        for (value, expected) in [
            ("bytes=0-0", Some(0..1)),
            ("Bytes=002-005", Some(2..6)),
            ("bytes=7-15", Some(7..10)),
            ("bytes=9-", Some(9..10)),
            ("bytes=-3", Some(7..10)),
            ("bytes=-12", Some(0..10)),
            ("bytes=-0", None),
            ("bytes=10-", None),
            ("bytes=11-12", None),
        ] {
            let parsed = range(&headers(RANGE, value)).unwrap().unwrap();
            assert_eq!(parsed.resolve(10), expected, "{value}");
            assert_eq!(parsed.resolve(0), None, "{value}");
        }
    }

    #[test]
    fn resolves_u64_limits_without_wrapping() {
        let max = u64::MAX;
        for (spec, expected) in [
            (format!("0-{max}"), Some(0..max)),
            (format!("{}-", max - 1), Some(max - 1..max)),
            (format!("{max}-{max}"), None),
            (format!("-{max}"), Some(0..max)),
        ] {
            let parsed = range(&headers(RANGE, &format!("bytes={spec}")))
                .unwrap()
                .unwrap();
            assert_eq!(parsed.resolve(max), expected, "{spec}");
        }
    }

    #[test]
    fn bypasses_invalid_or_multiple_ranges() {
        for value in [
            "",
            "items=1-2",
            "bytes=1-2,4-5",
            "bytes=1-2,",
            "bytes=-",
            "bytes=2-1",
            "bytes=1",
            "bytes=1--2",
            "bytes=+1-2",
            "bytes=1-+2",
            "bytes=1 -2",
            "bytes=18446744073709551616-",
            "bytes=0-18446744073709551616",
            "bytes=-18446744073709551616",
        ] {
            assert_eq!(range(&headers(RANGE, value)), Err(()), "{value}");
        }
        let mut fields = headers(RANGE, "bytes=0-1");
        fields.append(RANGE, HeaderValue::from_static("bytes=2-3"));
        assert_eq!(range(&fields), Err(()));
    }

    #[test]
    fn bypasses_preconditions_even_without_range() {
        for name in [
            "if-range",
            "if-match",
            "if-none-match",
            "if-modified-since",
            "if-unmodified-since",
        ] {
            let mut fields = headers(HeaderName::from_static(name), "*");
            assert_eq!(range(&fields), Err(()), "{name}");
            fields.insert(RANGE, HeaderValue::from_static("bytes=1-"));
            assert_eq!(range(&fields), Err(()), "{name}");
        }
    }
}
