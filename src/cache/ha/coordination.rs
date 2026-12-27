use std::time::Duration;

use axum::http::HeaderValue;
use sqlx::{Error, Postgres, Transaction};
use tokio::time::{Instant, sleep_until, timeout_at};
use tracing::{debug, warn};
use uuid::Uuid;

use super::db::{self, Db};
use crate::cache::{CacheKey, Kind};

const QUERY_MARGIN: Duration = Duration::from_millis(100);

#[derive(Debug, Clone)]
pub(crate) struct Object {
    pub(crate) key: CacheKey,
    pub(crate) id: Uuid,
    pub(crate) len: u64,
    pub(crate) content_type: HeaderValue,
}

#[derive(Debug, Clone)]
pub(crate) enum Claim {
    Owned(Instant),
    Hit(Object),
    Peer { owner: String, id: Uuid },
    Retry,
}

impl Kind {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Kind::Blob => "blob",
            Kind::Manifest => "manifest",
        }
    }
}

fn deadline(start: Instant, micros: i64) -> Option<Instant> {
    let end = start.checked_add(Duration::from_micros(u64::try_from(micros).ok()?))?;
    (end > Instant::now()).then_some(end)
}

async fn active(
    tx: &mut Transaction<'_, Postgres>,
    key: &CacheKey,
) -> Result<Option<Object>, Error> {
    let row = sqlx::query_as::<_, (Uuid, i64, String)>(
        "SELECT object_id,size_bytes,content_type FROM registryproxy.objects
        WHERE kind=$1 AND digest=$2 AND delete_after IS NULL",
    )
    .persistent(false)
    .bind(key.kind.as_str())
    .bind(&key.hex)
    .fetch_optional(&mut **tx)
    .await?;
    row.map(|(id, size, media)| {
        let content_type = HeaderValue::from_str(&media)
            .map_err(|_| Error::Protocol("invalid cached media type".into()))?;
        Ok(Object {
            key: key.clone(),
            id,
            len: u64::try_from(size).map_err(|_| Error::Protocol("negative object size".into()))?,
            content_type,
        })
    })
    .transpose()
}

async fn remove_lease(
    tx: &mut Transaction<'_, Postgres>,
    key: &CacheKey,
    id: Uuid,
) -> Result<bool, Error> {
    let removed =
        sqlx::query("DELETE FROM registryproxy.download_leases WHERE digest=$1 AND object_id=$2")
            .persistent(false)
            .bind(&key.hex)
            .bind(id)
            .execute(&mut **tx)
            .await?;
    Ok(removed.rows_affected() == 1)
}

impl Db {
    pub(super) async fn lookup(&self, key: &CacheKey) -> Result<Option<Object>, Error> {
        let mut tx = self.begin().await?;
        let object = active(&mut tx, key).await?;
        db::commit(tx).await?;
        Ok(object)
    }

    pub(super) async fn claim(
        &self,
        key: &CacheKey,
        id: Uuid,
        owner: &str,
        duration: Duration,
    ) -> Result<Claim, Error> {
        debug_assert_eq!(key.kind, Kind::Blob);
        let mut tx = self.begin().await?;
        let start = Instant::now();
        let remaining=sqlx::query_scalar::<_,i64>(
            "INSERT INTO registryproxy.download_leases AS current_lease (digest,object_id,owner,lease_until)
             VALUES ($1,$2,$3,clock_timestamp()+$4 * interval '1 second')
             ON CONFLICT (digest) DO UPDATE SET object_id=excluded.object_id,owner=excluded.owner,
                lease_until=clock_timestamp()+$4 * interval '1 second'
             WHERE current_lease.lease_until<=clock_timestamp()
             RETURNING floor(extract(epoch FROM lease_until-clock_timestamp())*1000000)::bigint")
            .persistent(false).bind(&key.hex).bind(id).bind(owner).bind(duration.as_secs_f64())
            .fetch_optional(&mut *tx).await?;
        let claim = if let Some(micros) = remaining {
            if let Some(hit) = active(&mut tx, key).await? {
                remove_lease(&mut tx, key, id).await?;
                Claim::Hit(hit)
            } else {
                Claim::Owned(deadline(start, micros).ok_or(Error::PoolTimedOut)?)
            }
        } else if let Some((owner, id)) = sqlx::query_as::<_, (String, Uuid)>(
            "SELECT owner,object_id FROM registryproxy.download_leases
             WHERE digest=$1 AND lease_until>clock_timestamp()",
        )
        .persistent(false)
        .bind(&key.hex)
        .fetch_optional(&mut *tx)
        .await?
        {
            Claim::Peer { owner, id }
        } else {
            active(&mut tx, key).await?.map_or(Claim::Retry, Claim::Hit)
        };
        db::commit(tx).await?;
        Ok(claim)
    }

    async fn renew(
        &self,
        key: &CacheKey,
        id: Uuid,
        until: Instant,
        duration: Duration,
    ) -> Result<Option<Instant>, Error> {
        let started = Instant::now();
        let available = until
            .saturating_duration_since(started)
            .saturating_sub(QUERY_MARGIN);
        let mut tx = self.begin_with_timeout(available).await?;
        let sent = Instant::now();
        debug!(object_id=%id,acquire_ms=started.elapsed().as_millis(),remaining_ms=until.saturating_duration_since(sent).as_millis(),"renewing download");
        let remaining=sqlx::query_scalar::<_,i64>(
            "UPDATE registryproxy.download_leases SET lease_until=clock_timestamp()+$3 * interval '1 second'
             WHERE digest=$1 AND object_id=$2 AND lease_until>clock_timestamp()
             RETURNING floor(extract(epoch FROM lease_until-clock_timestamp())*1000000)::bigint")
            .persistent(false).bind(&key.hex).bind(id).bind(duration.as_secs_f64())
            .fetch_optional(&mut *tx).await?;
        db::commit(tx).await?;
        Ok(remaining.and_then(|micros| deadline(sent, micros)))
    }

    pub(super) async fn renew_until(
        &self,
        key: &CacheKey,
        id: Uuid,
        until: Instant,
        duration: Duration,
    ) -> Option<Instant> {
        let mut delay = Duration::from_millis(50);
        while until.saturating_duration_since(Instant::now()) > QUERY_MARGIN {
            match timeout_at(until, self.renew(key, id, until, duration)).await {
                Ok(Ok(next)) if Instant::now() < until => return next,
                Ok(Err(error)) => {
                    warn!(object_id=%id,reason=db::reason(&error),remaining_ms=until.saturating_duration_since(Instant::now()).as_millis(),"renewal unavailable");
                    sleep_until(until.min(Instant::now() + delay)).await;
                    delay = (delay * 2).min(Duration::from_secs(1));
                }
                _ => break,
            }
        }
        None
    }

    pub(super) async fn release(&self, key: &CacheKey, id: Uuid) -> Result<bool, Error> {
        let mut tx = self.begin().await?;
        let removed = remove_lease(&mut tx, key, id).await?;
        db::commit(tx).await?;
        Ok(removed)
    }

    pub(super) async fn publish(&self, object: &Object) -> Result<bool, Error> {
        let size =
            i64::try_from(object.len).map_err(|_| Error::Protocol("object too large".into()))?;
        let media = object
            .content_type
            .to_str()
            .map_err(|_| Error::Protocol("invalid media type".into()))?;
        let mut tx = match self.begin().await {
            Err(Error::PoolTimedOut) => self.begin().await?,
            result => result?,
        };
        if object.key.kind == Kind::Blob {
            let owned=sqlx::query_scalar::<_,Uuid>(
                "DELETE FROM registryproxy.download_leases
                 WHERE digest=$1 AND object_id=$2 AND lease_until>clock_timestamp() RETURNING object_id")
                .persistent(false).bind(&object.key.hex).bind(object.id)
                .fetch_optional(&mut *tx).await?;
            if owned.is_none() {
                tx.rollback().await?;
                return Ok(false);
            }
        }
        let inserted = sqlx::query_scalar::<_, Uuid>(
            "INSERT INTO registryproxy.objects (object_id,kind,digest,size_bytes,content_type)
             VALUES ($1,$2,$3,$4,$5)
             ON CONFLICT (kind,digest) WHERE delete_after IS NULL DO NOTHING RETURNING object_id",
        )
        .persistent(false)
        .bind(object.id)
        .bind(object.key.kind.as_str())
        .bind(&object.key.hex)
        .bind(size)
        .bind(media)
        .fetch_optional(&mut *tx)
        .await?;
        db::commit(tx).await?;
        Ok(inserted.is_some())
    }

    pub(super) async fn referenced(&self, id: Uuid) -> Result<bool, Error> {
        let mut tx = self.begin().await?;
        let exists = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM registryproxy.objects WHERE object_id=$1)",
        )
        .persistent(false)
        .bind(id)
        .fetch_one(&mut *tx)
        .await?;
        db::commit(tx).await?;
        Ok(exists)
    }

    pub(super) async fn invalidate(&self, id: Uuid) -> Result<(), Error> {
        let mut tx = self.begin().await?;
        sqlx::query(
            "DELETE FROM registryproxy.objects WHERE object_id=$1 AND delete_after IS NULL",
        )
        .persistent(false)
        .bind(id)
        .execute(&mut *tx)
        .await?;
        db::commit(tx).await
    }
}
