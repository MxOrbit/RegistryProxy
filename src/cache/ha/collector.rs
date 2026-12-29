use std::{sync::Weak, time::Duration};

use sqlx::Error;
use tokio::time::{Instant, sleep, sleep_until, timeout_at};
use tracing::warn;

use super::{
    Ha, db,
    maintenance::{Acquisition, BATCH_SIZE, Maintenance},
    scan,
    store::{Store, StoreError},
};
use crate::config::{CacheConfig, Threshold};

const PAGES_PER_ROUND: usize = 16;

#[derive(Clone, Copy)]
pub(super) struct Policy {
    pub(super) grace: Duration,
    pub(super) protection: Duration,
    pub(super) page_size: i32,
    pub(super) lease: Duration,
}

impl Default for Policy {
    fn default() -> Self {
        Self {
            grace: Duration::from_secs(600),
            protection: Duration::from_secs(86400),
            page_size: BATCH_SIZE as i32,
            lease: Duration::from_secs(60),
        }
    }
}

pub(super) async fn run(ha: Weak<Ha>, config: CacheConfig) {
    let Some(settings) = &config.ha else {
        return;
    };
    while let Some(active) = ha.upgrade() {
        let running = active.tasks.token();
        if active.tasks.is_closed() {
            return;
        }
        let lease = active.policy.lease;
        let started = Instant::now();
        let next = cycle(&active, &config, settings.reconcile_interval)
            .await
            .unwrap_or_else(|reason| {
                warn!(
                    operation = "maintenance",
                    reason,
                    elapsed_ms = started.elapsed().as_millis(),
                    "shared cache maintenance interrupted"
                );
                None
            });
        if active.tasks.is_closed() {
            return;
        }
        drop(running);
        drop(active);
        sleep(wait_time(lease, config.gc_interval, next)).await;
    }
}

fn wait_time(lease: Duration, interval: Duration, next: Option<Instant>) -> Duration {
    // Recheck idle schedules at least once per lease. A database failover can
    // move the next run earlier while every replica is asleep.
    let poll = interval.min(lease / 3);
    match next {
        Some(at) if interval > poll => at
            .saturating_duration_since(Instant::now())
            .min(lease)
            .min(interval),
        _ => poll,
    }
}

async fn cycle(
    ha: &Ha,
    config: &CacheConfig,
    reconcile_interval: Duration,
) -> Result<Option<Instant>, &'static str> {
    if ha.db.reads.blocked() || ha.db.writes.blocked() {
        return Ok(None);
    }
    let acquired = db::timed(Maintenance::acquire(&ha.db, ha.policy.lease)).await?;
    let lease = match acquired {
        Acquisition::Acquired(lease) => lease,
        Acquisition::Unavailable(next) => return Ok(next),
    };
    let round = lease.owner;
    let start = Instant::now();
    tracing::debug!(%round,"cache maintenance started");
    tokio::select! {
        biased;
        result = renew(ha, &lease) => result,
        result = collect(ha, &lease, config, reconcile_interval) => result,
    }
    .map_err(|error| db::reason(&error))?;
    let delay = if ha.tasks.is_closed() {
        Duration::ZERO
    } else {
        config.gc_interval
    };
    let result = timeout_at(lease.deadline(), lease.finish(delay))
        .await
        .map_err(|_| "db_lease_lost")?;
    tracing::info!(%round,success=result.is_ok(),elapsed_ms=start.elapsed().as_millis(),"cache maintenance finished");
    result.map_err(|error| db::reason(&error))
}

async fn renew(ha: &Ha, lease: &Maintenance) -> Result<(), Error> {
    loop {
        let deadline = lease.deadline();
        sleep_until(deadline - ha.policy.lease / 2).await;
        if ha.tasks.is_closed() {
            return Ok(());
        }
        timeout_at(deadline, lease.renew(ha.policy.lease))
            .await
            .map_err(|_| Error::RowNotFound)??;
    }
}

async fn collect(
    ha: &Ha,
    lease: &Maintenance,
    config: &CacheConfig,
    reconcile_interval: Duration,
) -> Result<(), Error> {
    let started = Instant::now();
    delete_due(ha, lease).await?;
    if let Some(ttl) = config.ttl {
        while !ha.tasks.is_closed() {
            if lease.mark_expired(ttl, ha.policy.grace).await? == 0 {
                break;
            }
        }
    }
    if let Some(Threshold::Bytes { low, high }) = config.threshold {
        let mut trigger = high as i64;
        while !ha.tasks.is_closed() {
            if lease.mark_lru(trigger, low as i64, ha.policy.grace).await? == 0 {
                break;
            }
            trigger = low as i64;
        }
    }
    while !ha.tasks.is_closed() {
        if lease.clear_expired_downloads().await? < BATCH_SIZE as u64 {
            break;
        }
    }
    if ha.tasks.is_closed() {
        return Ok(());
    }
    let Some(mut cursor) = lease.scan_cursor().await? else {
        return Ok(());
    };
    let budget = config.gc_interval.min(ha.policy.lease / 2);
    for _ in 0..PAGES_PER_ROUND {
        if ha.tasks.is_closed() {
            break;
        }
        match scan::page(ha, lease, cursor).await {
            Ok(Some(next)) => {
                lease.save_cursor(&next).await?;
                cursor = next;
            }
            Ok(None) => return lease.finish_scan(reconcile_interval).await,
            Err(()) => {
                warn!("shared cache scan interrupted, retaining last cursor");
                break;
            }
        }
        if started.elapsed() >= budget {
            break;
        }
    }
    Ok(())
}

async fn delete_due(ha: &Ha, lease: &Maintenance) -> Result<(), Error> {
    let mut after = None;
    while !ha.tasks.is_closed() {
        let mut batch = lease.claim_due(after.as_ref()).await?;
        let mut deleted = Vec::with_capacity(batch.len());
        for item in &batch {
            lease.check().await?;
            if ha.tasks.is_closed() {
                break;
            }
            let started = Instant::now();
            match Store::delete(&ha.store, &item.key, item.object_id).await {
                Ok(()) | Err(StoreError::Missing) => deleted.push(item.object_id),
                Err(error) => error.report("gc_delete", item.object_id, started),
            }
        }
        if !deleted.is_empty() {
            lease.confirm_deleted(&deleted).await?;
        }
        if batch.len() < BATCH_SIZE {
            break;
        }
        after = batch.pop();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn only_idle_long_intervals_follow_the_database_schedule() {
        let lease = Duration::from_secs(60);
        let interval = Duration::from_secs(1800);
        let now = Instant::now();
        assert_eq!(wait_time(lease, interval, None), lease / 3);
        assert_eq!(wait_time(lease, interval, Some(now)), Duration::ZERO);
        let far = Some(now + Duration::from_secs(86400));
        assert_eq!(wait_time(lease, interval, far), lease);
        assert_eq!(
            wait_time(lease, Duration::from_secs(1), far),
            Duration::from_secs(1)
        );
        for seconds in [7, 59] {
            let remaining = Duration::from_secs(seconds);
            let wait = wait_time(lease, interval, Some(now + remaining));
            assert_eq!(wait, remaining);
        }
    }
}
