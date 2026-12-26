mod budget;
mod download;
mod local;

use std::{
    collections::HashMap,
    fs, io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Instant,
};

use tokio::task::spawn_blocking;
use uuid::Uuid;

use crate::config::CacheConfig;
use budget::Budget;
use download::Flight;
pub(crate) use download::{Join, Source, follow};
use local::Local;

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub(crate) struct CacheKey {
    pub(crate) hex: String,
}

impl CacheKey {
    pub(crate) fn blob(hex: &str) -> Option<Self> {
        is_digest_hex(hex).then(|| Self {
            hex: hex.to_owned(),
        })
    }
}

pub(crate) struct Cache {
    local: Arc<Local>,
    tmp: PathBuf,
    budget: Arc<Budget>,
    fills: Mutex<HashMap<CacheKey, Flight>>,
}

pub(crate) enum Lookup {
    Hit(Source),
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
        prepare_tmp(&tmp).map_err(|err| format!("CACHE_DIR {}: {err}", config.dir.display()))?;
        Ok(Arc::new(Self {
            local: Local::open(config, &tmp)?,
            tmp,
            budget: Budget::new(config),
            fills: Mutex::new(HashMap::new()),
        }))
    }

    pub(crate) fn is_paused(&self) -> bool {
        self.local.is_paused()
    }

    pub(crate) async fn lookup(&self, key: &CacheKey) -> Lookup {
        self.local.lookup(key).await
    }

    fn temp_path(&self, id: Uuid) -> PathBuf {
        self.tmp.join(format!("rp-{id}"))
    }
}

fn prepare_tmp(tmp: &Path) -> io::Result<()> {
    fs::create_dir_all(tmp)?;
    if !fs::symlink_metadata(tmp)?.is_dir() {
        return Err(io::Error::other("tmp must be a directory, not a symlink"));
    }
    clear_dir(tmp)
}

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> io::Result<T> + Send + 'static,
) -> io::Result<T> {
    spawn_blocking(work)
        .await
        .unwrap_or_else(|err| Err(io::Error::other(err)))
}

fn clear_dir(dir: &Path) -> io::Result<()> {
    for item in fs::read_dir(dir)? {
        let item = item?;
        let path = item.path();
        if item.file_type()?.is_dir() {
            fs::remove_dir_all(&path)?;
        } else {
            fs::remove_file(&path)?;
        }
    }
    Ok(())
}

fn hex(bytes: &[u8]) -> String {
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
