mod budget;
mod download;
pub(crate) mod ha;
mod local;

use std::{
    collections::HashMap,
    fs, io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Instant,
};

use axum::body::Bytes;
use tokio::{sync::Semaphore, task::spawn_blocking};
use tokio_util::task::TaskTracker;
use uuid::Uuid;

use crate::config::CacheConfig;
use budget::Budget;
use download::Flight;
pub(crate) use download::{Join, Source, follow};
use local::Local;

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(crate) enum Kind {
    Blob,
    Manifest,
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub(crate) struct CacheKey {
    pub(crate) kind: Kind,
    pub(crate) hex: String,
}

impl CacheKey {
    pub(crate) fn blob(hex: &str) -> Option<Self> {
        Self::new(Kind::Blob, hex)
    }

    pub(crate) fn new(kind: Kind, hex: &str) -> Option<Self> {
        is_digest_hex(hex).then(|| Self {
            kind,
            hex: hex.to_owned(),
        })
    }
}

enum Backend {
    Local(Arc<Local>),
    Ha(Arc<ha::Ha>),
}

pub(crate) struct Cache {
    backend: Backend,
    pub(crate) tasks: TaskTracker,
    tmp: PathBuf,
    budget: Arc<Budget>,
    pub(crate) manifests: Arc<Semaphore>,
    fills: Mutex<HashMap<CacheKey, Flight>>,
    slots: Arc<Semaphore>,
}

pub(crate) enum Lookup {
    Hit(Source),
    Remote(ha::Remote),
    Retry,
    Miss,
    Unusable,
}

/// Whether `value` is a SHA-256 digest in the only form used as a file name: 64 lowercase hex digits.
pub(crate) fn is_digest_hex(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

impl Cache {
    pub(crate) fn open(config: &CacheConfig) -> Result<Arc<Self>, String> {
        if Instant::now().checked_add(config.gc_interval).is_none() {
            return Err(format!(
                "CACHE_GC_INTERVAL {:?} is too large",
                config.gc_interval
            ));
        }
        let tmp = config.dir.join("tmp");
        prepare_tmp(&tmp, config.ha.is_some())
            .map_err(|err| format!("CACHE_DIR {}: {err}", config.dir.display()))?;
        let tasks = TaskTracker::new();
        Ok(Arc::new(Self {
            backend: match &config.ha {
                Some(ha) => Backend::Ha(ha::Ha::new(ha, config, tasks.clone())?),
                None => Backend::Local(Local::open(config, &tmp, tasks.clone())?),
            },
            tasks,
            tmp,
            budget: Budget::new(config),
            manifests: Arc::new(Semaphore::new(8)),
            fills: Mutex::new(HashMap::new()),
            slots: Arc::new(Semaphore::new(128)),
        }))
    }

    pub(crate) fn ha(&self) -> Option<&Arc<ha::Ha>> {
        match &self.backend {
            Backend::Ha(ha) => Some(ha),
            Backend::Local(_) => None,
        }
    }

    pub(crate) fn is_paused(&self) -> bool {
        self.tasks.is_closed()
            || match &self.backend {
                Backend::Local(local) => local.is_paused(),
                Backend::Ha(ha) => ha.fill_paused(),
            }
    }

    fn write_error(&self, reason: &str) {
        match &self.backend {
            Backend::Local(local) => local.pause(reason),
            Backend::Ha(_) => tracing::warn!(reason, "temporary file failure"),
        }
    }

    pub(crate) async fn lookup(&self, key: &CacheKey) -> Lookup {
        match &self.backend {
            Backend::Local(local) => local.lookup(key).await,
            Backend::Ha(ha) => ha.lookup(key).await,
        }
    }

    pub(crate) fn store_manifest(
        self: &Arc<Self>,
        key: CacheKey,
        content_type: String,
        body: Bytes,
    ) {
        let _admission = self.tasks.token();
        if self.is_paused() {
            return;
        }
        let cache = self.clone();
        self.tasks.spawn(async move {
            let local = match &cache.backend {
                Backend::Ha(ha) => return ha.persist_manifest(key, &content_type, body).await,
                Backend::Local(local) => local,
            };
            let Ok(Some(_reserved)) = cache.budget.reserve(body.len() as u64 + 8201) else {
                return;
            };
            if let Err(error) = local.publish_manifest(&key, &content_type, body).await {
                tracing::warn!(%error, "failed to cache manifest");
            }
        });
    }

    fn temp_path(&self, id: Uuid) -> PathBuf {
        self.tmp.join(format!("rp-{id}"))
    }
}

fn prepare_tmp(tmp: &Path, ha: bool) -> io::Result<()> {
    fs::create_dir_all(tmp)?;
    if !fs::symlink_metadata(tmp)?.is_dir() {
        return Err(io::Error::other("tmp must be a directory, not a symlink"));
    }
    clear_dir(tmp, ha)
}

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> io::Result<T> + Send + 'static,
) -> io::Result<T> {
    spawn_blocking(work)
        .await
        .unwrap_or_else(|err| Err(io::Error::other(err)))
}

fn clear_dir(dir: &Path, ha: bool) -> io::Result<()> {
    for item in fs::read_dir(dir)? {
        let item = item?;
        let path = item.path();
        if ha
            && (!item.file_type()?.is_file()
                || !item
                    .file_name()
                    .to_str()
                    .and_then(|s| s.strip_prefix("rp-"))
                    .is_some_and(|id| Uuid::try_parse(id).is_ok_and(|uuid| uuid.to_string() == id)))
        {
            continue;
        }
        if item.file_type()?.is_dir() {
            fs::remove_dir_all(&path)?;
        } else {
            fs::remove_file(&path)?;
        }
    }
    Ok(())
}

pub(crate) fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_digest_hex() {
        assert!(is_digest_hex(&"0123456789abcdef".repeat(4)));
        assert!(!is_digest_hex(&"0123456789ABCDEF".repeat(4)));
        assert!(!is_digest_hex(&"a".repeat(63)));
        assert!(!is_digest_hex(&"a".repeat(65)));
        assert!(!is_digest_hex(&format!("{}g", "a".repeat(63))));
    }

    #[test]
    fn encodes_hex() {
        assert_eq!(hex(&[0x00, 0x0f, 0xa0, 0xff]), "000fa0ff");
    }
}
