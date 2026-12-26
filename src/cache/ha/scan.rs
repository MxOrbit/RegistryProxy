use std::{
    sync::atomic::Ordering,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use aws_sdk_s3::{error::ProvideErrorMetadata, primitives::DateTime};
use tokio::time::{Instant, timeout_at};
use tracing::{Dispatch, instrument::WithSubscriber};
use uuid::Uuid;

use super::{
    Ha,
    maintenance::{BATCH_SIZE, Maintenance, ScanCursor},
};
use crate::cache::{CacheKey, Kind};

const TIMEOUT: Duration = Duration::from_secs(5);

struct Candidate {
    key: CacheKey,
    id: Uuid,
    upload_id: Option<String>,
}

fn parse(prefix: &str, path: &str) -> Option<(CacheKey, Uuid)> {
    let (directory, rest) = path.strip_prefix(prefix)?.split_once('/')?;
    let kind = match directory {
        "blobs" => Kind::Blob,
        "manifests" => Kind::Manifest,
        _ => return None,
    };
    let (digest, raw_id) = rest.strip_prefix("sha256/")?.split_once('/')?;
    let key = CacheKey::new(kind, digest)?;
    let id = Uuid::parse_str(raw_id).ok()?;
    (id.to_string() == raw_id).then_some((key, id))
}

fn candidate(
    prefix: &str,
    path: Option<&str>,
    timestamp: Option<&DateTime>,
    cutoff: Duration,
    upload_id: Option<&str>,
) -> Option<Candidate> {
    let timestamp = timestamp?;
    let seconds = u64::try_from(timestamp.secs()).ok()?;
    if Duration::new(seconds, timestamp.subsec_nanos()) >= cutoff {
        return None;
    }
    let (key, id) = parse(prefix, path?)?;
    Some(Candidate {
        key,
        id,
        upload_id: upload_id.map(str::to_owned),
    })
}

fn list_error(has_marker: bool, code: Option<&str>) -> Result<Option<ScanCursor>, ()> {
    if has_marker
        && matches!(
            code,
            Some(
                "InvalidArgument"
                    | "InvalidContinuationToken"
                    | "InvalidMarker"
                    | "InvalidKeyMarker"
                    | "InvalidUploadIdMarker"
            )
        )
    {
        return Ok(Some(ScanCursor::Objects(None)));
    }
    Err(())
}

fn advance(
    current: &ScanCursor,
    truncated: Option<bool>,
    marker: Option<&str>,
    upload_id: Option<&str>,
) -> Result<Option<ScanCursor>, ()> {
    if !truncated.ok_or(())? {
        return Ok(match current {
            ScanCursor::Objects(_) => Some(ScanCursor::Uploads {
                key: None,
                upload_id: None,
            }),
            ScanCursor::Uploads { .. } => None,
        });
    }
    let Some(marker) = marker.filter(|value| !value.is_empty()) else {
        return Ok(Some(ScanCursor::Objects(None)));
    };
    let next = match current {
        ScanCursor::Objects(_) => ScanCursor::Objects(Some(marker.to_owned())),
        ScanCursor::Uploads { .. } => ScanCursor::Uploads {
            key: Some(marker.to_owned()),
            upload_id: upload_id.filter(|id| !id.is_empty()).map(str::to_owned),
        },
    };
    if &next == current {
        return Ok(Some(ScanCursor::Objects(None)));
    }
    Ok(Some(next))
}

async fn bounded<T>(
    ha: &Ha,
    lease: &Maintenance,
    request: impl Future<Output = T>,
) -> Result<T, ()> {
    let now = Instant::now();
    if ha.stopping.load(Ordering::Acquire) || now >= lease.deadline() {
        return Err(());
    }
    let deadline = lease.deadline().min(now + TIMEOUT);
    timeout_at(deadline, request.with_subscriber(Dispatch::none()))
        .await
        .map_err(|_| ())
}

pub(super) async fn page(
    ha: &Ha,
    lease: &Maintenance,
    cursor: ScanCursor,
) -> Result<Option<ScanCursor>, ()> {
    let store = &ha.store;
    let client = bounded(ha, lease, store.client()).await?.map_err(|_| ())?;
    let cutoff = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| ())?
        .saturating_sub(ha.policy.protection);
    let limit = ha.policy.page_size.clamp(1, BATCH_SIZE as i32);
    let (candidates, next) = match &cursor {
        ScanCursor::Objects(token) => {
            if token.as_deref() == Some("") {
                return Ok(Some(ScanCursor::Objects(None)));
            }
            let request = client
                .list_objects_v2()
                .bucket(&store.bucket)
                .prefix(&store.prefix)
                .max_keys(limit)
                .set_continuation_token(token.clone());
            let result = match bounded(ha, lease, request.send()).await? {
                Ok(result) => result,
                Err(error) => {
                    let code = error.as_service_error().and_then(|service| service.code());
                    return list_error(token.is_some(), code);
                }
            };
            let next = advance(
                &cursor,
                result.is_truncated(),
                result.next_continuation_token(),
                None,
            )?;
            let candidates = result
                .contents()
                .iter()
                .filter_map(|item| {
                    candidate(
                        &store.prefix,
                        item.key(),
                        item.last_modified(),
                        cutoff,
                        None,
                    )
                })
                .collect::<Vec<_>>();
            (candidates, next)
        }
        ScanCursor::Uploads { key, upload_id } => {
            if key.as_deref() == Some("")
                || upload_id.as_deref() == Some("")
                || (key.is_none() && upload_id.is_some())
            {
                return Ok(Some(ScanCursor::Objects(None)));
            }
            let request = client
                .list_multipart_uploads()
                .bucket(&store.bucket)
                .max_uploads(limit)
                .set_key_marker(key.clone())
                .set_upload_id_marker(upload_id.clone());
            let result = match bounded(ha, lease, request.send()).await? {
                Ok(result) => result,
                Err(error) => {
                    let code = error.as_service_error().and_then(|service| service.code());
                    return list_error(key.is_some(), code);
                }
            };
            let next = advance(
                &cursor,
                result.is_truncated(),
                result.next_key_marker(),
                result.next_upload_id_marker(),
            )?;
            let candidates = result
                .uploads()
                .iter()
                .filter_map(|item| {
                    let id = item.upload_id().filter(|id| !id.is_empty())?;
                    candidate(
                        &store.prefix,
                        item.key(),
                        item.initiated(),
                        cutoff,
                        Some(id),
                    )
                })
                .collect::<Vec<_>>();
            (candidates, next)
        }
    };

    for batch in candidates.chunks(limit as usize) {
        let ids: Vec<_> = batch.iter().map(|item| item.id).collect();
        let eligible = bounded(ha, lease, lease.unreferenced(&ids))
            .await?
            .map_err(|_| ())?;
        for item in batch.iter().filter(|item| eligible.contains(&item.id)) {
            bounded(ha, lease, lease.check()).await?.map_err(|_| ())?;
            let removed = if let Some(upload_id) = &item.upload_id {
                let request = client
                    .abort_multipart_upload()
                    .bucket(&store.bucket)
                    .key(store.path(&item.key, item.id))
                    .upload_id(upload_id);
                bounded(ha, lease, request.send()).await?.is_ok()
            } else {
                bounded(ha, lease, store.delete(&item.key, item.id))
                    .await?
                    .is_ok()
            };
            if !removed {
                tracing::warn!(object_id=%item.id, "orphan cleanup deferred");
            }
        }
    }
    Ok(next)
}

#[cfg(test)]
mod tests {
    use super::*;

    const PREFIX: &str = "custom/v1/";
    const ID: &str = "48fbc9f8-079b-4bcc-9143-2ac8103e3758";

    #[test]
    fn accepts_only_canonical_paths_under_the_configured_prefix() {
        let digest = "ab".repeat(32);
        let id = Uuid::parse_str(ID).unwrap();
        for (directory, kind) in [("blobs", Kind::Blob), ("manifests", Kind::Manifest)] {
            let path = format!("{PREFIX}{directory}/sha256/{digest}/{ID}");
            let key = CacheKey::new(kind, &digest).unwrap();
            assert_eq!(parse(PREFIX, &path), Some((key, id)));
            for invalid in [
                format!("other/{path}"),
                path.replace(PREFIX, "custom/v10/"),
                path.replace(directory, "tmp"),
                path.replace("/sha256/", "//sha256/"),
                path.replace("sha256", "sha512"),
                path.replace(&digest, &digest.to_uppercase()),
                path.replace(&digest, &digest[1..]),
                path.replace(ID, &ID.to_uppercase()),
                path.replace(ID, &id.simple().to_string()),
                path.replace(ID, &format!("{{{ID}}}")),
                format!("{path}/extra"),
            ] {
                assert_eq!(parse(PREFIX, &invalid), None, "{invalid}");
            }
        }
    }

    #[test]
    fn requires_known_time_strictly_before_protection_boundary() {
        let path = format!("{PREFIX}blobs/sha256/{}/{ID}", "a".repeat(64));
        let cutoff = Duration::from_millis(1_500);
        let old = DateTime::from_millis(1_499);
        let item = candidate(PREFIX, Some(&path), Some(&old), cutoff, Some("upload")).unwrap();
        assert_eq!(item.upload_id.as_deref(), Some("upload"));
        assert!(candidate(PREFIX, None, Some(&old), cutoff, None).is_none());
        for time in [
            None,
            Some(DateTime::from_secs(-1)),
            Some(DateTime::from_millis(1_500)),
            Some(DateTime::from_secs(2)),
        ] {
            assert!(candidate(PREFIX, Some(&path), time.as_ref(), cutoff, None).is_none());
        }
    }

    #[test]
    fn transitions_to_uploads_and_keeps_opaque_marker_pairs_outside_prefix() {
        let first = ScanCursor::Objects(None);
        let objects = advance(&first, Some(true), Some("opaque+/="), None)
            .unwrap()
            .unwrap();
        assert_eq!(objects, ScanCursor::Objects(Some("opaque+/=".into())));
        let uploads = advance(&objects, Some(false), None, None).unwrap().unwrap();
        assert_eq!(
            uploads,
            ScanCursor::Uploads {
                key: None,
                upload_id: None,
            }
        );
        let key = "other/path";
        let mut current = uploads;
        for marker in ["one", "two"] {
            current = advance(&current, Some(true), Some(key), Some(marker))
                .unwrap()
                .unwrap();
            assert_eq!(
                current,
                ScanCursor::Uploads {
                    key: Some(key.into()),
                    upload_id: Some(marker.into()),
                }
            );
        }
        assert_eq!(advance(&current, Some(false), None, None), Ok(None));
    }

    #[test]
    fn restarts_invalid_or_stalled_cursors_and_propagates_other_errors() {
        let restart = Ok(Some(ScanCursor::Objects(None)));
        let cursor = ScanCursor::Objects(Some("stale".into()));
        assert_eq!(advance(&cursor, Some(true), Some("stale"), None), restart);
        assert_eq!(advance(&cursor, Some(true), None, None), restart);
        assert_eq!(advance(&cursor, None, None, None), Err(()));
        assert_eq!(list_error(true, Some("InvalidArgument")), restart);
        assert_eq!(list_error(true, Some("InvalidMarker")), restart);
        assert_eq!(list_error(false, Some("InvalidArgument")), Err(()));
        assert_eq!(list_error(true, Some("AccessDenied")), Err(()));
        assert_eq!(list_error(true, None), Err(()));
    }
}
