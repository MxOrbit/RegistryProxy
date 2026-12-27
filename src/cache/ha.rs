mod circuit;
mod collector;
mod coordination;
mod db;
mod hot;
mod maintenance;
mod scan;
mod store;
#[cfg(all(test, feature = "ha-integration"))]
mod tests;

use std::{
    ops::Range,
    sync::{
        Arc, Weak,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use axum::{
    body::{Body, Bytes},
    http::HeaderValue,
};
use tokio::{
    sync::watch,
    time::{Instant, sleep_until, timeout, timeout_at},
};
use tokio_util::task::TaskTracker;
use tracing::{debug, info, warn};
use uuid::Uuid;

use super::{Cache, CacheKey, Lookup, Source};
use crate::config::{CacheConfig, HaConfig};
use coordination::Claim;
pub(crate) use coordination::Object;
use db::Db;
use store::{Store, StoreError};

const LEASE: Duration = Duration::from_secs(60);
const RENEW: Duration = Duration::from_secs(20);
const SQL_BUDGET: Duration = Duration::from_secs(4);
const MANIFEST_TIME: Duration = Duration::from_secs(120);

pub(crate) struct Ha {
    db: Db,
    policy: collector::Policy,
    hot: hot::Hot,
    tasks: TaskTracker,
    store: Store,
    address: String,
    pub(crate) peer: reqwest::Client,
}

#[derive(Clone)]
pub(crate) enum Remote {
    Object(Object),
    Peer { owner: String, id: Uuid },
}

pub(crate) enum ReadError {
    Missing,
    Unavailable,
}

pub(super) struct Lease {
    deadline: watch::Receiver<Option<Instant>>,
    publishing: Arc<AtomicBool>,
}

impl Lease {
    pub(super) fn valid(&self) -> bool {
        self.deadline
            .borrow()
            .is_some_and(|end| Instant::now() < end)
    }

    async fn lost(&mut self) {
        loop {
            let Some(end) = *self.deadline.borrow_and_update() else {
                return;
            };
            if Instant::now() >= end
                || !matches!(timeout_at(end, self.deadline.changed()).await, Ok(Ok(())))
            {
                return;
            }
        }
    }
}

impl Ha {
    pub(super) fn new(
        config: &HaConfig,
        gc: &CacheConfig,
        tasks: TaskTracker,
    ) -> Result<Arc<Self>, String> {
        let peer = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(5))
            .read_timeout(Duration::from_secs(60))
            .build()
            .map_err(|_| "failed to build internal client")?;
        let ha = Arc::new(Self {
            hot: hot::Hot::new(gc.ttl),
            policy: policy(),
            tasks,
            db: Db::new(&config.database_url)?,
            address: config.advertise_addr.clone(),
            store: Store::new(config),
            peer,
        });
        tokio::spawn(hot::run(Arc::downgrade(&ha), ha.hot.lifetime / 2));
        Ok(ha)
    }

    pub(crate) async fn warm(self: &Arc<Self>, config: &CacheConfig) {
        let started = Instant::now();
        match db::timed(async { db::commit(self.db.begin().await?).await }).await {
            Ok(()) => info!("shared cache database ready"),
            Err(reason) => warn!(
                operation = "warm",
                reason,
                elapsed_ms = started.elapsed().as_millis(),
                "shared cache database unavailable, retrying on demand"
            ),
        }
        tokio::spawn(collector::run(Arc::downgrade(self), config.clone()));
    }

    pub(crate) fn read_paused(&self) -> bool {
        self.store.read_paused()
    }

    pub(super) fn fill_paused(&self) -> bool {
        self.db.reads.blocked() || self.db.writes.blocked() || self.store.fill_paused()
    }

    pub(super) async fn lookup(&self, key: &CacheKey) -> Lookup {
        if let Some(object) = self.hot.get(key) {
            return Lookup::Remote(Remote::Object(object));
        }
        let started = Instant::now();
        match db::run(&self.db.reads, "lookup", self.db.lookup(key)).await {
            Ok(Some(object)) => {
                self.hot.insert(&object, started);
                Lookup::Remote(Remote::Object(object))
            }
            Ok(None) => Lookup::Miss,
            _ => Lookup::Unusable,
        }
    }

    pub(super) async fn compete(
        &self,
        key: &CacheKey,
        id: Uuid,
        cache: Weak<Cache>,
    ) -> Result<Lease, Lookup> {
        let claim = db::run(
            &self.db.writes,
            "claim",
            self.db.claim(key, id, &self.address, LEASE),
        )
        .await;
        match claim {
            Ok(Claim::Owned(end)) if end > Instant::now() => {
                let (signal, deadline) = watch::channel(Some(end));
                let publishing = Arc::new(AtomicBool::new(false));
                let committing = publishing.clone();
                let db = self.db.clone();
                let key = key.clone();
                self.tasks.spawn(async move {
                    let mut until = end;
                    loop {
                        let renew_at = until - (LEASE - RENEW);
                        let renew = async {
                            sleep_until(renew_at).await;
                            db.renew_until(&key, id, until, LEASE).await
                        };
                        tokio::select! {
                            ()=signal.closed()=>break,
                            result=renew=>{
                                signal.send_replace(result);
                                let Some(next)=result else {
                                    if !committing.load(Ordering::Acquire) {
                                        if let Some(cache)=cache.upgrade() {
                                            cache.forget(&key,id);
                                        }
                                        warn!(object_id=%id,"download lease lost");
                                    }
                                    break;
                                };
                                until=next;
                            }
                        }
                    }
                    let started = Instant::now();
                    if let Err(reason) = db::timed(db.release(&key, id)).await {
                        warn!(object_id=%id,reason,elapsed_ms=started.elapsed().as_millis(),"download lease release failed");
                    }
                });
                Ok(Lease {
                    deadline,
                    publishing,
                })
            }
            Ok(Claim::Hit(object)) => Err(Lookup::Remote(Remote::Object(object))),
            Ok(Claim::Peer { owner, id }) => Err(Lookup::Remote(Remote::Peer { owner, id })),
            Ok(Claim::Retry) => Err(Lookup::Retry),
            _ => Err(Lookup::Unusable),
        }
    }

    pub(crate) async fn get(
        &self,
        object: &Object,
        range: Option<Range<u64>>,
    ) -> Result<Body, ReadError> {
        match self.store.get(object, range).await {
            Ok(body) => Ok(body),
            Err(StoreError::Missing) => {
                self.hot.invalidate(object);
                match db::run(&self.db.writes, "invalidate", self.db.invalidate(object.id)).await {
                    Ok(()) => Err(ReadError::Missing),
                    Err(_) => Err(ReadError::Unavailable),
                }
            }
            Err(_) => Err(ReadError::Unavailable),
        }
    }

    pub(super) async fn persist_blob(
        &self,
        key: &CacheKey,
        id: Uuid,
        source: Source,
        mut lease: Lease,
    ) {
        let object = Object {
            key: key.clone(),
            id,
            len: source.len,
            content_type: source.content_type.clone(),
        };
        let uploaded = tokio::select! {
            biased;
            ()=lease.lost()=>false,
            result=self.store.upload(&object,source)=> {
                if result.is_err() {
                    return;
                }
                true
            }
        };
        if !uploaded || !lease.valid() {
            warn!(object_id=%id,"skipped publication after lease loss");
            self.discard(&object).await;
            return;
        }
        lease.publishing.store(true, Ordering::Release);
        self.publish(&object).await;
        drop(lease);
    }

    async fn discard(&self, object: &Object) {
        let started = Instant::now();
        if let Err(error) = self.store.delete(&object.key, object.id).await {
            error.report("discard", object.id, started);
        }
    }

    pub(super) async fn persist_manifest(&self, key: CacheKey, media: &str, body: Bytes) {
        let Ok(content_type) = HeaderValue::from_str(media) else {
            return;
        };
        let object = Object {
            key,
            id: Uuid::new_v4(),
            len: body.len() as u64,
            content_type,
        };
        let started = Instant::now();
        if !matches!(self.lookup(&object.key).await, Lookup::Miss) {
            return;
        }
        let deadline = started + MANIFEST_TIME - SQL_BUDGET;
        if self.store.put(&object, body, deadline).await.is_ok() {
            self.publish(&object).await;
        }
    }

    async fn publish(&self, object: &Object) {
        match db::run(&self.db.writes, "publish", self.db.publish(object)).await {
            Ok(true) => {
                debug!(object_id=%object.id,kind=object.key.kind.as_str(),bytes=object.len,"published cached object")
            }
            // Admission failed before any SQL ran, so this UUID cannot be referenced.
            Ok(false) | Err(db::Failure::Open) => self.discard(object).await,
            _ => {
                let referenced = timeout(SQL_BUDGET, self.db.referenced(object.id)).await;
                warn!(object_id=%object.id,confirmed=matches!(referenced,Ok(Ok(true))),"uncertain publication, retained object");
            }
        }
    }
}

#[cfg(feature = "ha-integration")]
static TEST_POLICY: std::sync::OnceLock<collector::Policy> = std::sync::OnceLock::new();

#[cfg(feature = "ha-integration")]
pub fn configure_lab(grace: u64, protection: u64, page_size: i32, lease: u64) {
    let _ = TEST_POLICY.set(collector::Policy {
        grace: Duration::from_secs(grace),
        protection: Duration::from_secs(protection),
        page_size,
        lease: Duration::from_secs(lease.max(1)),
    });
}

fn policy() -> collector::Policy {
    #[cfg(feature = "ha-integration")]
    if let Some(policy) = TEST_POLICY.get() {
        return *policy;
    }
    collector::Policy::default()
}
