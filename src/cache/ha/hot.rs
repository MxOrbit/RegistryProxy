use std::{
    num::NonZeroUsize,
    sync::{Mutex, Weak},
    time::{Duration, SystemTime},
};

use chrono::{DateTime, Utc};
use lru::LruCache;
use tokio::time::{Instant, MissedTickBehavior, interval_at};
use uuid::Uuid;

use super::{
    Ha, Object,
    db::{self, Db},
};
use crate::cache::CacheKey;

const CAPACITY: usize = 8192;
const BATCH: usize = 256;
type Touch = (Uuid, DateTime<Utc>);

pub(super) struct Hot {
    entries: Mutex<LruCache<CacheKey, Entry>>,
    pub(super) lifetime: Duration,
}

struct Entry {
    object: Object,
    loaded: Instant,
    touched: Option<DateTime<Utc>>,
}

impl Hot {
    pub(super) fn new(ttl: Option<Duration>) -> Self {
        let maximum = Duration::from_secs(60);
        Self {
            entries: Mutex::new(LruCache::new(NonZeroUsize::new(CAPACITY).unwrap())),
            lifetime: ttl.map_or(maximum, |ttl| maximum.min(ttl / 2)),
        }
    }

    pub(super) fn get(&self, key: &CacheKey) -> Option<Object> {
        let mut entries = self.entries.lock().unwrap();
        let entry = entries.get_mut(key)?;
        if entry.loaded.elapsed() >= self.lifetime {
            entries.pop(key);
            return None;
        }
        entry.touched = Some(SystemTime::now().into());
        Some(entry.object.clone())
    }

    pub(super) fn insert(&self, object: &Object, loaded: Instant) {
        if loaded.elapsed() >= self.lifetime {
            return;
        }
        let mut entries = self.entries.lock().unwrap();
        if let Some(entry) = entries.get_mut(&object.key) {
            if entry.object.id == object.id {
                entry.touched = Some(SystemTime::now().into());
                return;
            }
            if entry.loaded > loaded {
                return;
            }
        }
        entries.put(
            object.key.clone(),
            Entry {
                object: object.clone(),
                loaded,
                touched: Some(SystemTime::now().into()),
            },
        );
    }

    pub(super) fn invalidate(&self, object: &Object) {
        let mut entries = self.entries.lock().unwrap();
        if entries
            .peek(&object.key)
            .is_some_and(|entry| entry.object.id == object.id)
        {
            entries.pop(&object.key);
        }
    }

    fn snapshot(&self) -> Vec<Touch> {
        self.entries
            .lock()
            .unwrap()
            .iter_mut()
            .filter_map(|(_, entry)| entry.touched.take().map(|time| (entry.object.id, time)))
            .collect()
    }
}

async fn flush(db: &Db, batch: &[Touch]) -> Result<(), sqlx::Error> {
    let (ids, times): (Vec<_>, Vec<_>) = batch.iter().copied().unzip();
    let mut tx = db.begin().await?;
    sqlx::query(
        "UPDATE registryproxy.objects AS obj
        SET last_accessed_at=GREATEST(obj.last_accessed_at,LEAST(changes.touched,clock_timestamp()))
        FROM unnest($1::uuid[],$2::timestamptz[]) AS changes(id,touched)
        WHERE obj.object_id=changes.id AND obj.delete_after IS NULL",
    )
    .persistent(false)
    .bind(ids)
    .bind(times)
    .execute(&mut *tx)
    .await?;
    db::commit(tx).await
}

pub(super) async fn run(ha: Weak<Ha>, period: Duration) {
    let mut ticks = interval_at(Instant::now() + period, period);
    ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        ticks.tick().await;
        let Some(ha) = ha.upgrade() else { return };
        let _active = ha.tasks.token();
        if ha.tasks.is_closed() {
            return;
        }
        if ha.db.reads.blocked() || ha.db.writes.blocked() {
            continue;
        }
        let snapshot = ha.hot.snapshot();
        for batch in snapshot.chunks(BATCH) {
            if db::run(&ha.db.writes, "touch", flush(&ha.db, batch))
                .await
                .is_err()
            {
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    fn object(index: usize) -> Object {
        Object {
            key: CacheKey::blob(&format!("{index:064x}")).unwrap(),
            id: Uuid::new_v4(),
            len: 1,
            content_type: HeaderValue::from_static("application/octet-stream"),
        }
    }

    #[test]
    fn bounded_fixed_lifetime_and_generation_safe_snapshots() {
        let hot = Hot::new(Some(Duration::from_secs(10)));
        assert_eq!(hot.lifetime, Duration::from_secs(5));
        for index in 0..=CAPACITY {
            hot.insert(&object(index), Instant::now());
        }
        assert_eq!(hot.entries.lock().unwrap().len(), CAPACITY);
        assert!(hot.get(&object(0).key).is_none());
        let old = object(1);
        let current = object(1);
        let before = Instant::now();
        hot.insert(&old, before);
        assert_eq!(hot.snapshot().len(), CAPACITY);
        assert!(hot.snapshot().is_empty());
        hot.get(&old.key).unwrap();
        assert_eq!(hot.snapshot()[0].0, old.id);
        hot.insert(&current, before + Duration::from_millis(1));
        hot.insert(&old, before);
        hot.invalidate(&old);
        assert_eq!(hot.get(&current.key).unwrap().id, current.id);
        assert_eq!(hot.snapshot()[0].0, current.id);
        hot.entries
            .lock()
            .unwrap()
            .get_mut(&current.key)
            .unwrap()
            .loaded = Instant::now() - hot.lifetime;
        assert!(hot.get(&current.key).is_none());
    }

    #[cfg(feature = "ha-integration")]
    #[tokio::test]
    async fn touches_never_regress_or_cross_generations() {
        use crate::cache::Kind;
        use crate::cache::ha::tests::{database, urls};
        for url in urls() {
            let db = database(&url).await;
            let mut old = object(888);
            old.key.kind = Kind::Manifest;
            old.key.hex = Uuid::new_v4().simple().to_string().repeat(2);
            assert!(db.publish(&old).await.unwrap());
            let now = SystemTime::now();
            let future: DateTime<Utc> = (now + Duration::from_secs(600)).into();
            flush(&db, &[(old.id, future)]).await.unwrap();
            let mut tx = db.begin().await.unwrap();
            let initial:DateTime<Utc>=sqlx::query_scalar("SELECT last_accessed_at FROM registryproxy.objects WHERE object_id=$1 AND last_accessed_at<=clock_timestamp()").persistent(false).bind(old.id).fetch_one(&mut *tx).await.unwrap();
            db::commit(tx).await.unwrap();
            flush(&db, &[(old.id, SystemTime::UNIX_EPOCH.into())])
                .await
                .unwrap();
            let mut tx = db.begin().await.unwrap();
            let final_time:DateTime<Utc>=sqlx::query_scalar("UPDATE registryproxy.objects SET delete_after=clock_timestamp() WHERE object_id=$1 RETURNING last_accessed_at").persistent(false).bind(old.id).fetch_one(&mut *tx).await.unwrap();
            assert_eq!(initial, final_time);
            db::commit(tx).await.unwrap();
            let replacement = Object {
                id: Uuid::new_v4(),
                ..old.clone()
            };
            assert!(db.publish(&replacement).await.unwrap());
            let mut tx = db.begin().await.unwrap();
            let before: DateTime<Utc> = sqlx::query_scalar(
                "SELECT last_accessed_at FROM registryproxy.objects WHERE object_id=$1",
            )
            .persistent(false)
            .bind(replacement.id)
            .fetch_one(&mut *tx)
            .await
            .unwrap();
            db::commit(tx).await.unwrap();
            flush(&db, &[(old.id, future)]).await.unwrap();
            let mut tx = db.begin().await.unwrap();
            let after: DateTime<Utc> = sqlx::query_scalar(
                "SELECT last_accessed_at FROM registryproxy.objects WHERE object_id=$1",
            )
            .persistent(false)
            .bind(replacement.id)
            .fetch_one(&mut *tx)
            .await
            .unwrap();
            assert_eq!(before, after);
            db::commit(tx).await.unwrap();
        }
    }
}
