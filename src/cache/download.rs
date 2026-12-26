use std::{
    fs::{self, File},
    io,
    os::unix::fs::FileExt,
    path::PathBuf,
    sync::{Arc, Mutex},
};

use axum::{
    body::{Body, Bytes},
    http::HeaderValue,
};
use ring::digest;
use tokio::sync::watch;
use tracing::{debug, warn};
use uuid::Uuid;

use super::{Cache, CacheKey, blocking, budget::Reservation, hex};

const READ_CHUNK: u64 = 256 * 1024;

struct DiskFile {
    file: File,
    reservation: Mutex<Option<Reservation>>,
}

impl DiskFile {
    async fn read(self: &Arc<Self>, offset: u64, size: usize) -> io::Result<Bytes> {
        let handle = self.clone();
        blocking(move || {
            let mut buffer = vec![0; size];
            handle.file.read_exact_at(&mut buffer, offset)?;
            Ok(Bytes::from(buffer))
        })
        .await
    }
}

#[derive(Clone)]
pub(crate) struct Source {
    handle: Arc<DiskFile>,
    pub(crate) len: u64,
    offset: u64,
    pub(crate) content_type: HeaderValue,
    progress: Option<watch::Receiver<Progress>>,
}

#[derive(Clone, Default)]
pub(crate) struct Progress {
    handle: Option<Arc<DiskFile>>,
    len: u64,
    readable: u64,
    verified: bool,
    failed: bool,
}

pub(super) struct Flight {
    id: Uuid,
    progress: watch::Sender<Progress>,
}

pub(crate) enum Join {
    Owner(Filler),
    Follower(watch::Receiver<Progress>),
}

pub(crate) struct Filler {
    cache: Arc<Cache>,
    key: CacheKey,
    id: Uuid,
    progress: watch::Sender<Progress>,
    tmp: Option<PathBuf>,
}

impl Cache {
    pub(crate) fn join(self: &Arc<Self>, key: &CacheKey) -> Join {
        let mut fills = self.fills.lock().unwrap();
        if let Some(flight) = fills.get(key) {
            return Join::Follower(flight.progress.subscribe());
        }
        let id = Uuid::new_v4();
        let (progress, _) = watch::channel(Progress::default());
        fills.insert(
            key.clone(),
            Flight {
                id,
                progress: progress.clone(),
            },
        );
        Join::Owner(Filler {
            cache: self.clone(),
            key: key.clone(),
            id,
            progress,
            tmp: None,
        })
    }
}

impl Filler {
    pub(crate) fn complete(self, source: &Source) {
        self.progress.send_modify(|state| {
            state.handle = Some(source.handle.clone());
            state.len = source.len;
            state.readable = source.len;
            state.verified = true;
        });
    }

    pub(crate) async fn start(
        mut self,
        len: u64,
        mut upstream: reqwest::Response,
    ) -> io::Result<Result<Source, reqwest::Response>> {
        if len == 0
            && (upstream
                .chunk()
                .await
                .map_err(|_| io::Error::other("empty blob read failed"))?
                .is_some()
                || hex(digest::digest(&digest::SHA256, b"").as_ref()) != self.key.hex)
        {
            self.progress.send_modify(|state| state.failed = true);
            return Err(io::Error::other("invalid empty blob"));
        }
        if self.cache.is_paused() {
            return Ok(Err(upstream));
        }
        let reservation = match self.cache.budget.reserve(len) {
            Ok(Some(reservation)) => reservation,
            Ok(None) => {
                debug!(bytes = len, reason = "temporary space", "cache bypass");
                return Ok(Err(upstream));
            }
            Err(error) => {
                warn!(%error,"failed to check temporary space");
                return Ok(Err(upstream));
            }
        };
        let tmp = self.cache.temp_path(self.id);
        let file = match File::options()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&tmp)
        {
            Ok(file) => file,
            Err(error) => {
                self.cache
                    .local
                    .pause(&format!("failed to create temporary file: {error}"));
                return Ok(Err(upstream));
            }
        };
        self.tmp = Some(tmp);
        let handle = Arc::new(DiskFile {
            file,
            reservation: Mutex::new(Some(reservation)),
        });
        self.progress.send_modify(|state| {
            state.handle = Some(handle.clone());
            state.len = len;
            state.verified = len == 0;
        });
        let source = Source::growing(handle.clone(), len, self.progress.subscribe());
        tokio::spawn(self.download(upstream, handle, len));
        Ok(Ok(source))
    }

    async fn download(self, mut upstream: reqwest::Response, handle: Arc<DiskFile>, len: u64) {
        let mut hasher = digest::Context::new(&digest::SHA256);
        let mut written = 0;
        while written < len {
            let Ok(Some(chunk)) = upstream.chunk().await else {
                return;
            };
            let size = chunk.len() as u64;
            if size > len - written {
                return;
            }
            hasher.update(&chunk);
            let writer = handle.clone();
            if let Err(error) = blocking(move || writer.file.write_all_at(&chunk, written)).await {
                self.cache
                    .local
                    .pause(&format!("failed to write cache file: {error}"));
                return;
            }
            written += size;
            if let Some(reservation) = handle.reservation.lock().unwrap().as_mut() {
                reservation.written(size);
            }
            self.progress
                .send_modify(|state| state.readable = written.min(len - 1));
        }
        if (len > 0 && !matches!(upstream.chunk().await, Ok(None)))
            || hex(hasher.finish().as_ref()) != self.key.hex
        {
            warn!(object_id=%self.id, "blob integrity check failed");
            return;
        }
        self.progress.send_modify(|state| {
            state.readable = len;
            state.verified = true;
        });
        self.publish(handle, len).await;
    }

    async fn publish(mut self, handle: Arc<DiskFile>, len: u64) {
        let writer = handle.clone();
        let result = async {
            blocking(move || writer.file.sync_all()).await?;
            let tmp = self.tmp.as_ref().expect("accepted download");
            self.cache.local.publish(&self.key, tmp, len).await
        }
        .await;
        match result {
            Ok(()) => {
                self.tmp = None;
                handle.reservation.lock().unwrap().take();
            }
            Err(error) => self
                .cache
                .local
                .pause(&format!("failed to publish blob: {error}")),
        }
    }
}

impl Drop for Filler {
    fn drop(&mut self) {
        let mut fills = self.cache.fills.lock().unwrap();
        if fills
            .get(&self.key)
            .is_some_and(|flight| flight.id == self.id)
        {
            fills.remove(&self.key);
        }
        drop(fills);
        self.progress.send_modify(|state| {
            if state.handle.is_some() && !state.verified {
                state.failed = true;
            }
        });
        if let Some(path) = &self.tmp
            && let Err(error) = fs::remove_file(path)
            && error.kind() != io::ErrorKind::NotFound
        {
            warn!(%error,object_id=%self.id,"failed to unlink temporary file");
        }
    }
}

pub(crate) async fn follow(mut progress: watch::Receiver<Progress>) -> io::Result<Option<Source>> {
    loop {
        let state = progress.borrow_and_update().clone();
        if state.failed {
            return Err(io::Error::other("blob download failed"));
        }
        if let Some(handle) = state.handle {
            return Ok(Some(Source::growing(handle, state.len, progress)));
        }
        if progress.changed().await.is_err() {
            return Ok(None);
        }
    }
}

impl Source {
    pub(super) fn complete(file: File, len: u64, offset: u64, content_type: HeaderValue) -> Self {
        Self {
            handle: Arc::new(DiskFile {
                file,
                reservation: Mutex::new(None),
            }),
            len,
            offset,
            content_type,
            progress: None,
        }
    }

    fn growing(handle: Arc<DiskFile>, len: u64, progress: watch::Receiver<Progress>) -> Self {
        Self {
            handle,
            len,
            offset: 0,
            content_type: HeaderValue::from_static("application/octet-stream"),
            progress: Some(progress),
        }
    }

    async fn available(&mut self, position: u64) -> io::Result<u64> {
        let Some(progress) = &mut self.progress else {
            return Ok(self.len);
        };
        loop {
            let (readable, failed) = {
                let state = progress.borrow_and_update();
                (state.readable, state.failed)
            };
            if position < readable {
                return Ok(readable);
            }
            if failed || progress.changed().await.is_err() {
                return Err(io::Error::other("blob download failed"));
            }
        }
    }

    pub(crate) fn into_range(mut self, range: std::ops::Range<u64>) -> Body {
        debug_assert!(self.progress.is_none());
        self.offset += range.start;
        self.len = range.end - range.start;
        self.into_body()
    }

    pub(crate) fn into_body(self) -> Body {
        Body::from_stream(futures_util::stream::try_unfold(
            (self, 0),
            |(mut source, position)| async move {
                if position == source.len {
                    return Ok::<_, io::Error>(None);
                }
                let end = source.available(position).await?;
                let size = (end - position).min(READ_CHUNK);
                let bytes = source
                    .handle
                    .read(source.offset + position, size as usize)
                    .await?;
                Ok(Some((bytes, (source, position + size))))
            },
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Config, cache::Lookup};

    fn setup() -> (Arc<Cache>, CacheKey, PathBuf) {
        let dir = std::env::temp_dir().join(Uuid::new_v4().to_string());
        let config = Config::from_lookup(|name| match name {
            "CACHE_DIR" => Some(dir.display().to_string()),
            "CACHE_TEMP_MAX_SIZE" => Some("3".into()),
            _ => None,
        })
        .unwrap();
        let cache = Cache::open(&config.cache.unwrap()).unwrap();
        let key = CacheKey::blob(&hex(digest::digest(&digest::SHA256, b"abc").as_ref())).unwrap();
        (cache, key, dir)
    }

    #[tokio::test]
    async fn publication_between_miss_and_join_serves_all_waiters() {
        let (cache, key, dir) = setup();
        assert!(matches!(cache.lookup(&key).await, Lookup::Miss));
        let tmp = cache.temp_path(Uuid::new_v4());
        fs::write(&tmp, b"abc").unwrap();
        cache.local.publish(&key, &tmp, 3).await.unwrap();
        let Join::Owner(owner) = cache.join(&key) else {
            panic!()
        };
        let Join::Follower(waiter) = cache.join(&key) else {
            panic!()
        };
        let Lookup::Hit(source) = cache.lookup(&key).await else {
            panic!()
        };
        owner.complete(&source);
        let joined = follow(waiter).await.unwrap().unwrap();
        assert_eq!(
            axum::body::to_bytes(joined.into_body(), 3).await.unwrap(),
            "abc"
        );
        assert!(cache.fills.lock().unwrap().is_empty());
        fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn failed_write_retains_budget_until_slow_reader_drops() {
        let (cache, key, dir) = setup();
        let Join::Owner(mut owner) = cache.join(&key) else {
            panic!()
        };
        let tmp = cache.temp_path(owner.id);
        File::create_new(&tmp).unwrap();
        let handle = Arc::new(DiskFile {
            file: File::open(&tmp).unwrap(),
            reservation: Mutex::new(cache.budget.reserve(3).unwrap()),
        });
        owner.tmp = Some(tmp.clone());
        owner.progress.send_modify(|state| {
            state.handle = Some(handle.clone());
            state.len = 3;
        });
        let reader = follow(owner.progress.subscribe()).await.unwrap().unwrap();
        let upstream = axum::http::Response::new(reqwest::Body::from("abc")).into();
        owner.download(upstream, handle, 3).await;
        assert!(!tmp.exists());
        assert!(cache.is_paused());
        assert!(matches!(cache.lookup(&key).await, Lookup::Miss));
        assert!(cache.budget.reserve(1).unwrap().is_none());
        assert!(axum::body::to_bytes(reader.into_body(), 3).await.is_err());
        assert!(cache.budget.reserve(3).unwrap().is_some());
        assert!(matches!(cache.join(&key), Join::Owner(_)));
        fs::remove_dir_all(dir).unwrap();
    }
}
