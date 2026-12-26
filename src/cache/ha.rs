mod coordination;
mod db;
#[cfg(all(test, feature = "ha-integration"))]
mod maintenance;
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
use tracing::{debug, info, warn};
use uuid::Uuid;

use super::{Cache, CacheKey, Lookup, Source};
use crate::config::HaConfig;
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
    pub(super) fn new(config: &HaConfig) -> Result<Arc<Self>, String> {
        let peer = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(5))
            .read_timeout(Duration::from_secs(60))
            .build()
            .map_err(|_| "failed to build internal client")?;
        Ok(Arc::new(Self {
            db: Db::new(&config.database_url)?,
            address: config.advertise_addr.clone(),
            store: Store::new(config),
            peer,
        }))
    }

    pub(crate) async fn warm(&self) {
        match timeout(SQL_BUDGET, async { self.db.begin().await?.commit().await }).await {
            Ok(Ok(())) => info!("shared cache database ready"),
            _ => warn!("shared cache database unavailable, retrying on demand"),
        }
    }

    pub(super) async fn lookup(&self, key: &CacheKey) -> Lookup {
        match timeout(SQL_BUDGET, self.db.lookup(key)).await {
            Ok(Ok(Some(object))) => Lookup::Remote(Remote::Object(object)),
            Ok(Ok(None)) => Lookup::Miss,
            _ => Lookup::Unusable,
        }
    }

    pub(super) async fn compete(
        &self,
        key: &CacheKey,
        id: Uuid,
        cache: Weak<Cache>,
    ) -> Result<Lease, Lookup> {
        let claim = timeout(SQL_BUDGET, self.db.claim(key, id, &self.address, LEASE)).await;
        match claim {
            Ok(Ok(Claim::Owned(end))) if end > Instant::now() => {
                let (signal, deadline) = watch::channel(Some(end));
                let publishing = Arc::new(AtomicBool::new(false));
                let committing = publishing.clone();
                let db = self.db.clone();
                let key = key.clone();
                tokio::spawn(async move {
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
                    if !matches!(timeout(SQL_BUDGET, db.release(&key, id)).await, Ok(Ok(_))) {
                        warn!(object_id=%id,"download lease release failed");
                    }
                });
                Ok(Lease {
                    deadline,
                    publishing,
                })
            }
            Ok(Ok(Claim::Hit(object))) => Err(Lookup::Remote(Remote::Object(object))),
            Ok(Ok(Claim::Peer { owner, id })) => Err(Lookup::Remote(Remote::Peer { owner, id })),
            Ok(Ok(Claim::Retry)) => Err(Lookup::Retry),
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
                let invalidated = timeout(SQL_BUDGET, self.db.invalidate(object.id)).await;
                if matches!(invalidated, Ok(Ok(()))) {
                    Err(ReadError::Missing)
                } else {
                    Err(ReadError::Unavailable)
                }
            }
            Err(StoreError::Failed) => Err(ReadError::Unavailable),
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
                    warn!(object_id=%id,"blob upload failed");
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
        if self.store.delete(&object.key, object.id).await.is_err() {
            warn!(object_id=%object.id,"failed to clean up unpublished object");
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
        let upload = async {
            if !matches!(self.lookup(&object.key).await, Lookup::Miss) {
                return Ok(false);
            }
            self.store.put(&object, body).await.map(|_| true)
        };
        match timeout(MANIFEST_TIME - SQL_BUDGET, upload).await {
            Ok(Ok(true)) => self.publish(&object).await,
            Ok(Ok(false)) => {}
            _ => warn!(object_id=%object.id,"manifest upload unavailable"),
        }
    }

    async fn publish(&self, object: &Object) {
        let result = timeout(SQL_BUDGET, self.db.publish(object)).await;
        match result {
            Ok(Ok(true)) => {
                debug!(object_id=%object.id,kind=object.key.kind.as_str(),bytes=object.len,"published cached object")
            }
            Ok(Ok(false)) => self.discard(object).await,
            _ => {
                let referenced = timeout(SQL_BUDGET, self.db.referenced(object.id)).await;
                warn!(object_id=%object.id,confirmed=matches!(referenced,Ok(Ok(true))),"uncertain publication, retained object");
            }
        }
    }
}
