use std::{sync::Mutex, time::Duration};

use chrono::{DateTime, Utc};
use sqlx::{Error, Postgres, Transaction};
use tokio::time::Instant;
use uuid::Uuid;

use super::db::Db;
use crate::cache::{CacheKey, Kind};

pub(super) const BATCH_SIZE: usize = 256;
const SQL_RESERVE: Duration = Duration::from_millis(100);

pub(super) enum Acquisition {
    Acquired(Maintenance),
    Unavailable(Option<Instant>),
}

pub(super) struct Maintenance {
    db: Db,
    pub(super) owner: Uuid,
    deadline: Mutex<Instant>,
}

pub(super) struct Pending {
    pub(super) key: CacheKey,
    pub(super) object_id: Uuid,
    delete_after: DateTime<Utc>,
}

#[derive(Debug, Eq, PartialEq)]
pub(super) enum ScanCursor {
    Objects(Option<String>),
    Uploads {
        key: Option<String>,
        upload_id: Option<String>,
    },
}

fn check_batch(ids: &[Uuid]) -> Result<(), Error> {
    if ids.len() > BATCH_SIZE {
        return Err(Error::Protocol(
            "maintenance batch exceeds 256 UUIDs".into(),
        ));
    }
    Ok(())
}

fn deadline(start: Instant, remaining_us: i64) -> Result<Instant, Error> {
    let remaining = u64::try_from(remaining_us).map_err(|_| Error::RowNotFound)?;
    start
        .checked_add(Duration::from_micros(remaining))
        .filter(|until| *until > Instant::now())
        .ok_or(Error::RowNotFound)
}

fn ensure_live(until: Instant) -> Result<(), Error> {
    if Instant::now() >= until {
        return Err(Error::RowNotFound);
    }
    Ok(())
}

impl Maintenance {
    pub(super) async fn acquire(db: &Db, duration: Duration) -> Result<Acquisition, Error> {
        let owner = Uuid::new_v4();
        let start = Instant::now();
        let mut tx = db.begin().await?;
        // The fallback sees the statement snapshot. A concurrent winner can leave
        // an already-due row visible here, which must use the normal retry poll.
        let row = sqlx::query_as::<_, (bool, i64)>(
            "WITH acquired AS (
                 UPDATE registryproxy.maintenance_leases
                 SET owner_id = $1, lease_until = clock_timestamp() + $2 * interval '1 second'
                 WHERE name = 'gc' AND next_run_at <= clock_timestamp()
                   AND (owner_id IS NULL OR lease_until <= clock_timestamp())
                 RETURNING floor(extract(epoch FROM lease_until - clock_timestamp()) * 1000000)::bigint AS remaining
             )
             SELECT true, remaining FROM acquired
             UNION ALL
             SELECT false, (least(extract(epoch FROM next_run_at - clock_timestamp()),
                                  $2::double precision) * 1000000)::bigint
             FROM registryproxy.maintenance_leases
             WHERE name = 'gc' AND owner_id IS NULL AND next_run_at > clock_timestamp()
               AND NOT EXISTS (SELECT 1 FROM acquired)",
        )
        .persistent(false)
        .bind(owner)
        .bind(duration.as_secs_f64())
        .fetch_optional(&mut *tx)
        .await?;
        let Some((true, remaining)) = row else {
            // Start the wait after the reply to avoid polling just before the DB
            // deadline. Time spent committing counts towards the delay.
            let next = row.and_then(|(_, us)| {
                Instant::now().checked_add(Duration::from_micros(us.max(0) as u64))
            });
            super::db::commit(tx).await?;
            return Ok(Acquisition::Unavailable(next));
        };
        let deadline = deadline(start, remaining)?;
        super::db::commit(tx).await?;
        ensure_live(deadline)?;
        Ok(Acquisition::Acquired(Self {
            db: db.clone(),
            owner,
            deadline: Mutex::new(deadline),
        }))
    }

    pub(super) fn deadline(&self) -> Instant {
        *self.deadline.lock().unwrap()
    }

    async fn begin(&self) -> Result<Transaction<'static, Postgres>, Error> {
        let budget = self.deadline().saturating_duration_since(Instant::now());
        if budget <= SQL_RESERVE {
            return Err(Error::RowNotFound);
        }
        let mut tx = self.db.begin_with_timeout(budget - SQL_RESERVE).await?;
        sqlx::query(
            "SELECT 1 FROM registryproxy.maintenance_leases
             WHERE name = 'gc' AND owner_id = $1 AND lease_until > clock_timestamp()
             FOR UPDATE",
        )
        .persistent(false)
        .bind(self.owner)
        .fetch_one(&mut *tx)
        .await?;
        Ok(tx)
    }

    async fn commit(&self, mut tx: Transaction<'static, Postgres>) -> Result<(), Error> {
        sqlx::query(
            "SELECT 1 FROM registryproxy.maintenance_leases
             WHERE name = 'gc' AND owner_id = $1 AND lease_until > clock_timestamp()",
        )
        .persistent(false)
        .bind(self.owner)
        .fetch_one(&mut *tx)
        .await?;
        ensure_live(self.deadline())?;
        tx.commit().await?;
        ensure_live(self.deadline())
    }

    pub(super) async fn check(&self) -> Result<(), Error> {
        self.commit(self.begin().await?).await
    }

    pub(super) async fn renew(&self, duration: Duration) -> Result<(), Error> {
        let start = Instant::now();
        let mut tx = self.begin().await?;
        let remaining = sqlx::query_scalar::<_, i64>(
            "UPDATE registryproxy.maintenance_leases
             SET lease_until = clock_timestamp() + $2 * interval '1 second'
             WHERE name = 'gc' AND owner_id = $1 AND lease_until > clock_timestamp()
             RETURNING floor(extract(epoch FROM lease_until - clock_timestamp()) * 1000000)::bigint",
        )
        .persistent(false)
        .bind(self.owner)
        .bind(duration.as_secs_f64())
        .fetch_one(&mut *tx)
        .await?;
        let renewed = deadline(start, remaining)?;
        self.commit(tx).await?;
        ensure_live(renewed)?;
        *self.deadline.lock().unwrap() = renewed;
        Ok(())
    }

    pub(super) async fn claim_due(&self, after: Option<&Pending>) -> Result<Vec<Pending>, Error> {
        let mut tx = self.begin().await?;
        let rows = sqlx::query_as::<_, (Uuid, String, String, DateTime<Utc>)>(
            "SELECT object_id, kind, digest, delete_after FROM registryproxy.objects
             WHERE delete_after <= statement_timestamp()
               AND ($1::timestamptz IS NULL OR (delete_after, object_id) > ($1, $2))
             ORDER BY delete_after, object_id LIMIT $3",
        )
        .persistent(false)
        .bind(after.map(|item| item.delete_after))
        .bind(after.map(|item| item.object_id))
        .bind(BATCH_SIZE as i64)
        .fetch_all(&mut *tx)
        .await?;
        let mut pending = Vec::with_capacity(rows.len());
        for (object_id, kind, digest, delete_after) in rows {
            let kind = match kind.as_str() {
                "blob" => Kind::Blob,
                "manifest" => Kind::Manifest,
                _ => return Err(Error::Protocol("invalid object kind".into())),
            };
            let key = CacheKey::new(kind, &digest)
                .ok_or_else(|| Error::Protocol("invalid object digest".into()))?;
            pending.push(Pending {
                key,
                object_id,
                delete_after,
            });
        }
        self.commit(tx).await?;
        Ok(pending)
    }

    pub(super) async fn confirm_deleted(&self, ids: &[Uuid]) -> Result<u64, Error> {
        check_batch(ids)?;
        let mut tx = self.begin().await?;
        let deleted = sqlx::query(
            "DELETE FROM registryproxy.objects
             WHERE object_id = ANY($1::uuid[]) AND delete_after <= statement_timestamp()",
        )
        .persistent(false)
        .bind(ids)
        .execute(&mut *tx)
        .await?;
        self.commit(tx).await?;
        Ok(deleted.rows_affected())
    }

    pub(super) async fn mark_expired(&self, ttl: Duration, grace: Duration) -> Result<u64, Error> {
        let mut tx = self.begin().await?;
        let marked = sqlx::query(
            "WITH oldest AS MATERIALIZED (
                 SELECT object_id, last_accessed_at FROM registryproxy.objects
                 WHERE delete_after IS NULL
                   AND last_accessed_at < statement_timestamp() - $1 * interval '1 second'
                 ORDER BY last_accessed_at, object_id LIMIT $2
             )
             UPDATE registryproxy.objects AS obj
             SET delete_after = clock_timestamp() + $3 * interval '1 second'
             FROM oldest WHERE obj.object_id = oldest.object_id AND obj.delete_after IS NULL
               AND obj.last_accessed_at = oldest.last_accessed_at",
        )
        .persistent(false)
        .bind(ttl.as_secs_f64())
        .bind(BATCH_SIZE as i64)
        .bind(grace.as_secs_f64())
        .execute(&mut *tx)
        .await?;
        self.commit(tx).await?;
        Ok(marked.rows_affected())
    }

    pub(super) async fn mark_lru(
        &self,
        trigger_bytes: i64,
        low_bytes: i64,
        grace: Duration,
    ) -> Result<u64, Error> {
        let mut tx = self.begin().await?;
        let marked = sqlx::query(
            "WITH usage AS (
                 SELECT sum(size_bytes) AS total FROM registryproxy.objects
                 WHERE delete_after IS NULL
             ), oldest AS MATERIALIZED (
                 SELECT object_id, last_accessed_at, size_bytes FROM registryproxy.objects
                 WHERE delete_after IS NULL
                 ORDER BY last_accessed_at, object_id LIMIT $1
             ), ranked AS (
                 SELECT object_id, last_accessed_at,
                        sum(size_bytes) OVER (ORDER BY last_accessed_at, object_id) - size_bytes
                            AS preceding_bytes
                 FROM oldest
             )
             UPDATE registryproxy.objects AS obj
             SET delete_after = clock_timestamp() + $2 * interval '1 second'
             FROM ranked, usage
             WHERE usage.total > $3::bigint AND usage.total - ranked.preceding_bytes > $4::bigint
               AND obj.object_id = ranked.object_id AND obj.delete_after IS NULL
               AND obj.last_accessed_at = ranked.last_accessed_at",
        )
        .persistent(false)
        .bind(BATCH_SIZE as i64)
        .bind(grace.as_secs_f64())
        .bind(trigger_bytes)
        .bind(low_bytes)
        .execute(&mut *tx)
        .await?;
        self.commit(tx).await?;
        Ok(marked.rows_affected())
    }

    pub(super) async fn clear_expired_downloads(&self) -> Result<u64, Error> {
        let mut tx = self.begin().await?;
        let deleted = sqlx::query(
            "WITH expired AS (
                 SELECT object_id FROM registryproxy.download_leases
                 WHERE lease_until <= statement_timestamp()
                 ORDER BY lease_until, object_id LIMIT $1
             )
             DELETE FROM registryproxy.download_leases AS lease
             USING expired WHERE lease.object_id = expired.object_id
               AND lease.lease_until <= clock_timestamp()",
        )
        .persistent(false)
        .bind(BATCH_SIZE as i64)
        .execute(&mut *tx)
        .await?;
        self.commit(tx).await?;
        Ok(deleted.rows_affected())
    }

    pub(super) async fn unreferenced(&self, candidates: &[Uuid]) -> Result<Vec<Uuid>, Error> {
        check_batch(candidates)?;
        let mut tx = self.begin().await?;
        let ids = sqlx::query_scalar(
            "SELECT DISTINCT candidate.id FROM unnest($1::uuid[]) AS candidate(id)
             WHERE NOT EXISTS (SELECT 1 FROM registryproxy.objects WHERE object_id = candidate.id)
               AND NOT EXISTS (SELECT 1 FROM registryproxy.download_leases
                               WHERE object_id = candidate.id)",
        )
        .persistent(false)
        .bind(candidates)
        .fetch_all(&mut *tx)
        .await?;
        self.commit(tx).await?;
        Ok(ids)
    }

    pub(super) async fn scan_cursor(&self) -> Result<Option<ScanCursor>, Error> {
        let mut tx = self.begin().await?;
        let row = sqlx::query_as::<_, (Option<String>, Option<String>, Option<String>)>(
            "SELECT object_cursor, mpu_key_cursor, mpu_id_cursor
             FROM registryproxy.maintenance_leases
             WHERE name = 'gc' AND next_scan_at <= clock_timestamp()",
        )
        .persistent(false)
        .fetch_optional(&mut *tx)
        .await?;
        self.commit(tx).await?;
        Ok(row.map(|(object, key, upload_id)| match key {
            Some(marker) => ScanCursor::Uploads {
                key: (!marker.is_empty()).then_some(marker),
                upload_id,
            },
            None => ScanCursor::Objects(object),
        }))
    }

    pub(super) async fn save_cursor(&self, cursor: &ScanCursor) -> Result<(), Error> {
        let (object, key, upload_id) = match cursor {
            ScanCursor::Objects(token) => (token.as_deref(), None, None),
            ScanCursor::Uploads { key, upload_id } => (
                None,
                Some(key.as_deref().unwrap_or_default()),
                upload_id.as_deref(),
            ),
        };
        let mut tx = self.begin().await?;
        sqlx::query(
            "UPDATE registryproxy.maintenance_leases
             SET object_cursor = $1, mpu_key_cursor = $2, mpu_id_cursor = $3 WHERE name = 'gc'",
        )
        .persistent(false)
        .bind(object)
        .bind(key)
        .bind(upload_id)
        .execute(&mut *tx)
        .await?;
        self.commit(tx).await
    }

    pub(super) async fn finish_scan(&self, interval: Duration) -> Result<(), Error> {
        let mut tx = self.begin().await?;
        sqlx::query(
            "UPDATE registryproxy.maintenance_leases
             SET object_cursor = NULL, mpu_key_cursor = NULL, mpu_id_cursor = NULL,
                 next_scan_at = clock_timestamp() + $1 * interval '1 second'
             WHERE name = 'gc'",
        )
        .persistent(false)
        .bind(interval.as_secs_f64())
        .execute(&mut *tx)
        .await?;
        self.commit(tx).await
    }

    pub(super) async fn finish(self, interval: Duration) -> Result<Option<Instant>, Error> {
        let mut tx = self.begin().await?;
        sqlx::query(
            "UPDATE registryproxy.maintenance_leases
             SET owner_id = NULL, lease_until = NULL,
                 next_run_at = clock_timestamp() + $2 * interval '1 second'
             WHERE name = 'gc' AND owner_id = $1 AND lease_until > clock_timestamp()
             RETURNING 1",
        )
        .persistent(false)
        .bind(self.owner)
        .bind(interval.as_secs_f64())
        .fetch_one(&mut *tx)
        .await?;
        ensure_live(self.deadline())?;
        let next = Instant::now().checked_add(interval);
        tx.commit().await?;
        Ok(next)
    }
}

#[cfg(all(test, feature = "ha-integration"))]
mod tests {
    use super::super::coordination::Object;
    use super::super::db::MAX_CONNECTIONS;
    use super::super::tests::{database, urls};
    use super::*;

    const LEASE: Duration = Duration::from_secs(60);

    async fn reset_database(url: &str) -> Db {
        let db = database(url).await;
        let mut tx = db.begin().await.unwrap();
        sqlx::query("TRUNCATE registryproxy.objects, registryproxy.download_leases")
            .persistent(false)
            .execute(&mut *tx)
            .await
            .unwrap();
        sqlx::query(
            "UPDATE registryproxy.maintenance_leases
             SET owner_id = NULL, lease_until = NULL,
                 next_run_at = clock_timestamp(), next_scan_at = clock_timestamp(),
                 object_cursor = NULL, mpu_key_cursor = NULL, mpu_id_cursor = NULL
             WHERE name = 'gc' RETURNING 1",
        )
        .persistent(false)
        .fetch_one(&mut *tx)
        .await
        .unwrap();
        tx.commit().await.unwrap();
        db
    }

    async fn acquire(db: &Db) -> Maintenance {
        let Acquisition::Acquired(lease) = Maintenance::acquire(db, LEASE).await.unwrap() else {
            panic!("expected maintenance owner");
        };
        lease
    }

    fn manifest() -> Object {
        Object {
            key: CacheKey::new(Kind::Manifest, &"a".repeat(64)).unwrap(),
            id: Uuid::new_v4(),
            len: 10,
            content_type: "application/json".parse().unwrap(),
        }
    }

    #[tokio::test]
    async fn expiry_fences_every_batch_and_preserves_scan_progress() {
        for url in urls() {
            let db = reset_database(&url).await;
            let (first, second) = tokio::join!(
                Maintenance::acquire(&db, LEASE),
                Maintenance::acquire(&db, LEASE)
            );
            let old = match (first.unwrap(), second.unwrap()) {
                (Acquisition::Acquired(lease), Acquisition::Unavailable(None))
                | (Acquisition::Unavailable(None), Acquisition::Acquired(lease)) => lease,
                _ => panic!("expected one maintenance owner"),
            };
            let before = old.deadline();
            old.renew(LEASE * 2).await.unwrap();
            assert!(old.deadline() > before);
            assert_eq!(
                old.scan_cursor().await.unwrap(),
                Some(ScanCursor::Objects(None))
            );
            let page = ScanCursor::Objects(Some("continuation".into()));
            old.save_cursor(&page).await.unwrap();
            let mut tx = db.begin().await.unwrap();
            sqlx::query(
                "UPDATE registryproxy.maintenance_leases SET lease_until = clock_timestamp()
                 WHERE name = 'gc' AND owner_id = $1 RETURNING 1",
            )
            .persistent(false)
            .bind(old.owner)
            .fetch_one(&mut *tx)
            .await
            .unwrap();
            tx.commit().await.unwrap();
            assert!(matches!(old.renew(LEASE).await, Err(Error::RowNotFound)));
            let next = acquire(&db).await;
            assert_ne!(old.owner, next.owner);
            assert_eq!(next.scan_cursor().await.unwrap(), Some(page));
            let ids = [Uuid::new_v4()];
            assert!(old.check().await.is_err());
            assert!(old.renew(LEASE).await.is_err());
            assert!(old.claim_due(None).await.is_err());
            assert!(old.confirm_deleted(&ids).await.is_err());
            assert!(old.mark_expired(LEASE, LEASE).await.is_err());
            assert!(old.mark_lru(10, 5, LEASE).await.is_err());
            assert!(old.clear_expired_downloads().await.is_err());
            assert!(old.unreferenced(&ids).await.is_err());
            assert!(old.scan_cursor().await.is_err());
            assert!(old.save_cursor(&ScanCursor::Objects(None)).await.is_err());
            assert!(old.finish_scan(LEASE).await.is_err());
            assert!(old.finish(LEASE).await.is_err());
            next.check().await.unwrap();
            let start = ScanCursor::Uploads {
                key: None,
                upload_id: None,
            };
            next.save_cursor(&start).await.unwrap();
            assert_eq!(next.scan_cursor().await.unwrap(), Some(start));
            let upload = ScanCursor::Uploads {
                key: Some("key".into()),
                upload_id: Some("upload".into()),
            };
            next.save_cursor(&upload).await.unwrap();
            next.finish(Duration::ZERO).await.unwrap();
            let resumed = acquire(&db).await;
            assert_eq!(resumed.scan_cursor().await.unwrap(), Some(upload));
            resumed.finish_scan(LEASE).await.unwrap();
            assert_eq!(resumed.scan_cursor().await.unwrap(), None);
            let before = Instant::now();
            let scheduled = resumed.finish(LEASE).await.unwrap().unwrap();
            assert!(scheduled > before + LEASE / 2 && scheduled <= Instant::now() + LEASE);
            let Acquisition::Unavailable(Some(idle)) =
                Maintenance::acquire(&db, LEASE).await.unwrap()
            else {
                panic!("expected an idle schedule");
            };
            assert!(idle > before + LEASE / 2 && idle <= Instant::now() + LEASE);
        }
    }

    #[tokio::test]
    async fn expiry_during_a_batch_rolls_back_its_changes() {
        for url in urls() {
            let db = reset_database(&url).await;
            let lease = acquire(&db).await;
            let mut tx = lease.begin().await.unwrap();
            sqlx::query(
                "UPDATE registryproxy.maintenance_leases
                 SET object_cursor = 'uncommitted', lease_until = clock_timestamp()
                 WHERE name = 'gc' AND owner_id = $1 RETURNING 1",
            )
            .persistent(false)
            .bind(lease.owner)
            .fetch_one(&mut *tx)
            .await
            .unwrap();
            assert!(matches!(lease.commit(tx).await, Err(Error::RowNotFound)));
            assert_eq!(
                lease.scan_cursor().await.unwrap(),
                Some(ScanCursor::Objects(None))
            );
        }
    }

    #[tokio::test]
    async fn marking_allows_refill_and_grace_protects_the_old_uuid() {
        for url in urls() {
            let db = reset_database(&url).await;
            let lease = acquire(&db).await;
            let first = manifest();
            let second = manifest();
            let (left, right) = tokio::join!(db.publish(&first), db.publish(&second));
            let old = match (left.unwrap(), right.unwrap()) {
                (true, false) => first.id,
                (false, true) => second.id,
                _ => panic!("expected one active manifest"),
            };
            assert_eq!(db.lookup(&first.key).await.unwrap().unwrap().id, old);
            let mut tx = db.begin().await.unwrap();
            sqlx::query(
                "UPDATE registryproxy.objects
                 SET last_accessed_at = clock_timestamp() - interval '1 day'
                 WHERE object_id = $1",
            )
            .persistent(false)
            .bind(old)
            .execute(&mut *tx)
            .await
            .unwrap();
            tx.commit().await.unwrap();
            assert_eq!(lease.mark_expired(LEASE, LEASE).await.unwrap(), 1);
            assert!(db.lookup(&first.key).await.unwrap().is_none());
            let replacement = manifest();
            assert!(db.publish(&replacement).await.unwrap());
            let current = replacement.id;
            assert_eq!(lease.mark_lru(10, 0, LEASE).await.unwrap(), 0);
            assert!(lease.claim_due(None).await.unwrap().is_empty());
            assert_eq!(lease.confirm_deleted(&[old, current]).await.unwrap(), 0);
            let free = Uuid::new_v4();
            assert_eq!(
                lease.unreferenced(&[old, current, free]).await.unwrap(),
                [free]
            );
            let mut tx = db.begin().await.unwrap();
            sqlx::query(
                "UPDATE registryproxy.objects SET delete_after = clock_timestamp()
                 WHERE object_id = $1 AND delete_after IS NOT NULL RETURNING 1",
            )
            .persistent(false)
            .bind(old)
            .fetch_one(&mut *tx)
            .await
            .unwrap();
            tx.commit().await.unwrap();
            let due = lease.claim_due(None).await.unwrap();
            assert_eq!(due.len(), 1);
            assert_eq!(due[0].object_id, old);
            assert_eq!(due[0].key, first.key);
            let mut held = Vec::new();
            for _ in 1..MAX_CONNECTIONS {
                held.push(db.begin().await.unwrap());
            }
            let mut probe = db.begin().await.unwrap();
            sqlx::query(
                "SELECT 1 FROM registryproxy.maintenance_leases WHERE name = 'gc' FOR UPDATE NOWAIT",
            )
            .persistent(false)
            .fetch_one(&mut *probe)
            .await
            .unwrap();
            probe.commit().await.unwrap();
            for tx in held {
                tx.commit().await.unwrap();
            }
            let successful = [due[0].object_id, current];
            assert_eq!(lease.confirm_deleted(&successful).await.unwrap(), 1);
            assert_eq!(lease.confirm_deleted(&[old]).await.unwrap(), 0);
            assert_eq!(lease.unreferenced(&[old, current]).await.unwrap(), [old]);
            assert_eq!(db.lookup(&first.key).await.unwrap().unwrap().id, current);
        }
    }

    #[tokio::test]
    async fn lru_crosses_high_once_and_pages_past_failed_deletes() {
        for url in urls() {
            let db = reset_database(&url).await;
            let lease = acquire(&db).await;
            let ids: Vec<_> = (1..=260).map(Uuid::from_u128).collect();
            let mut tx = db.begin().await.unwrap();
            sqlx::query(
                "INSERT INTO registryproxy.objects
                     (object_id, kind, digest, size_bytes, content_type, last_accessed_at)
                 SELECT id, 'blob', lpad(replace(id::text, '-', ''), 64, '0'), 10,
                        'application/octet-stream', statement_timestamp()
                 FROM unnest($1::uuid[]) AS entries(id)",
            )
            .persistent(false)
            .bind(&ids)
            .execute(&mut *tx)
            .await
            .unwrap();
            tx.commit().await.unwrap();
            assert!(lease.unreferenced(&ids).await.is_err());
            assert!(lease.confirm_deleted(&ids).await.is_err());
            assert_eq!(lease.mark_lru(2600, 20, Duration::ZERO).await.unwrap(), 0);
            assert_eq!(lease.mark_lru(2599, 20, Duration::ZERO).await.unwrap(), 256);
            assert_eq!(lease.mark_lru(20, 20, Duration::ZERO).await.unwrap(), 2);
            assert_eq!(lease.mark_lru(20, 20, Duration::ZERO).await.unwrap(), 0);
            let first = lease.claim_due(None).await.unwrap();
            assert_eq!(first.len(), BATCH_SIZE);
            let second = lease.claim_due(first.last()).await.unwrap();
            assert_eq!(second.len(), 2);
            let mut due: Vec<_> = first
                .iter()
                .chain(&second)
                .map(|item| item.object_id)
                .collect();
            due.sort_unstable();
            assert_eq!(due, ids[..258]);
            let successes: Vec<_> = first.iter().skip(1).map(|item| item.object_id).collect();
            assert_eq!(lease.confirm_deleted(&successes).await.unwrap(), 255);
            let retry = lease.claim_due(None).await.unwrap();
            assert_eq!(retry.len(), 3);
            assert_eq!(retry[0].object_id, first[0].object_id);
        }
    }

    #[tokio::test]
    async fn expired_download_stays_protected_until_cleanup_or_publication_commits() {
        for url in urls() {
            let db = reset_database(&url).await;
            let lease = acquire(&db).await;
            let publishing = Uuid::new_v4();
            let expired = Uuid::new_v4();
            let live = Uuid::new_v4();
            let ids = [publishing, expired, live];
            let mut tx = db.begin().await.unwrap();
            sqlx::query(
                "INSERT INTO registryproxy.download_leases (digest, object_id, owner, lease_until)
                 VALUES (repeat('a', 64), $1, 'publisher', clock_timestamp() + interval '1 hour'),
                        (repeat('b', 64), $2, 'expired', clock_timestamp() - interval '1 day'),
                        (repeat('c', 64), $3, 'live', clock_timestamp() + interval '1 hour')",
            )
            .persistent(false)
            .bind(publishing)
            .bind(expired)
            .bind(live)
            .execute(&mut *tx)
            .await
            .unwrap();
            tx.commit().await.unwrap();
            assert!(lease.unreferenced(&ids).await.unwrap().is_empty());
            let mut publish = db.begin().await.unwrap();
            sqlx::query(
                "WITH released AS (
                     DELETE FROM registryproxy.download_leases
                     WHERE object_id = $1 AND lease_until > clock_timestamp()
                     RETURNING object_id, digest
                 )
                 INSERT INTO registryproxy.objects (object_id, kind, digest, size_bytes, content_type)
                 SELECT object_id, 'blob', digest, 10, 'application/octet-stream' FROM released
                 RETURNING 1",
            )
            .persistent(false)
            .bind(publishing)
            .fetch_one(&mut *publish)
            .await
            .unwrap();
            assert_eq!(lease.clear_expired_downloads().await.unwrap(), 1);
            assert_eq!(lease.unreferenced(&ids).await.unwrap(), [expired]);
            publish.commit().await.unwrap();
            assert_eq!(lease.clear_expired_downloads().await.unwrap(), 0);
            assert_eq!(lease.unreferenced(&ids).await.unwrap(), [expired]);
        }
    }
}
