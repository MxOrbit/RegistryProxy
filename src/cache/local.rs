//! Local disk cache for content-addressed blobs.

use std::{
    ffi::{CString, OsString},
    fs::{self, File},
    io,
    os::unix::ffi::OsStrExt,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicU64, Ordering::Relaxed},
    },
    time::{Duration, SystemTime},
};

use axum::http::HeaderValue;
use tokio::{task::spawn_blocking, time::MissedTickBehavior};
use tracing::{debug, info, warn};

use super::{CacheKey, Lookup, Source, blocking, is_digest_hex};
use crate::config::{CacheConfig, Threshold};

pub(super) struct Local {
    dir: PathBuf,
    blobs: PathBuf,
    threshold: Option<Threshold>,
    ttl: Option<Duration>,
    touch_after: Duration,
    /// Total size of the blobs under `blobs`, reset by every full scan.
    cached_bytes: AtomicU64,
    /// Held while publishing a blob and during a collection pass, so a pass that resets
    /// `cached_bytes` from its scan cannot lose a concurrent publish.
    publish: tokio::sync::Mutex<()>,
    pause: Mutex<Pause>,
}

#[derive(Default)]
struct Pause {
    paused: bool,
    /// Incremented by every pause, so a collection pass only lifts pauses it has seen.
    generation: u64,
}

#[derive(Debug)]
struct Entry {
    name: OsString,
    size: u64,
    modified: SystemTime,
}

#[derive(Clone, Copy)]
struct Usage {
    used: u64,
    low: u64,
    high: u64,
}

impl Local {
    /// Prepares the blob directory and starts periodic collection. Requires a Tokio runtime.
    pub(super) fn open(config: &CacheConfig, tmp: &Path) -> Result<Arc<Self>, String> {
        let failed = |action: &str, err: io::Error| {
            format!(
                "CACHE_DIR {}: failed to {action}: {err}",
                config.dir.display()
            )
        };
        let blobs = config.dir.join("sha256");
        fs::create_dir_all(&blobs).map_err(|err| failed("create directories", err))?;
        // Collection deletes from `sha256/`; never follow a link out.
        if !fs::symlink_metadata(&blobs).is_ok_and(|metadata| metadata.is_dir()) {
            return Err(format!(
                "{} must be a directory, not a symlink",
                blobs.display()
            ));
        }
        // Publishing renames from `tmp/` into `sha256/`, so probe exactly that.
        let probe = tmp.join("probe");
        let published = blobs.join("probe");
        File::create_new(&probe)
            .and_then(|_| fs::rename(&probe, &published))
            .and_then(|_| fs::remove_file(&published))
            .map_err(|err| failed("write", err))?;

        let cache = Arc::new(Self {
            dir: config.dir.clone(),
            blobs,
            threshold: config.threshold,
            ttl: config.ttl,
            touch_after: touch_interval(config.ttl),
            cached_bytes: AtomicU64::new(0),
            publish: tokio::sync::Mutex::new(()),
            pause: Mutex::new(Pause::default()),
        });
        let entries = cache.scan(true).map_err(|err| failed("scan", err))?;
        cache
            .cached_bytes
            .store(entries.iter().map(|entry| entry.size).sum(), Relaxed);
        if cache.threshold.is_none() && cache.ttl.is_none() {
            warn!(
                "neither CACHE_GC_THRESHOLD nor CACHE_TTL is set, cached blobs are never removed"
            );
        }
        tokio::spawn(collect_periodically(
            Arc::downgrade(&cache),
            config.gc_interval,
        ));
        Ok(cache)
    }

    pub(super) fn is_paused(&self) -> bool {
        self.pause.lock().unwrap().paused
    }

    /// Opens a cached blob, refreshing its mtime when it is older than the touch interval.
    pub(super) async fn lookup(self: &Arc<Self>, key: &CacheKey) -> Lookup {
        let cache = self.clone();
        let path = self.blobs.join(&key.hex);
        blocking(move || Ok(cache.open_blob(&path)))
            .await
            .unwrap_or(Lookup::Unusable)
    }

    fn open_blob(&self, path: &Path) -> Lookup {
        let file = match File::open(path) {
            Ok(file) => file,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Lookup::Miss,
            Err(_) => return Lookup::Unusable,
        };
        let Ok(metadata) = file.metadata().inspect_err(|err| {
            debug!(path = %path.display(), "failed to stat cached blob: {err}");
        }) else {
            return Lookup::Unusable;
        };
        if !metadata.is_file() {
            return Lookup::Unusable;
        }
        let now = SystemTime::now();
        let stale = metadata.modified().is_ok_and(|modified| {
            now.duration_since(modified)
                .is_ok_and(|age| age > self.touch_after)
        });
        if stale && let Err(err) = file.set_modified(now) {
            debug!(path = %path.display(), "failed to refresh cache mtime: {err}");
        }
        Lookup::Hit(Source::complete(
            file,
            metadata.len(),
            0,
            HeaderValue::from_static("application/octet-stream"),
        ))
    }

    pub(super) async fn publish(&self, key: &CacheKey, tmp: &Path, len: u64) -> io::Result<()> {
        // Wait without holding a blocking thread while a collection pass runs.
        let _publish = self.publish.lock().await;
        let tmp = tmp.to_path_buf();
        let target = self.blobs.join(&key.hex);
        blocking(move || fs::rename(&tmp, &target)).await?;
        self.cached_bytes.fetch_add(len, Relaxed);
        Ok(())
    }

    pub(super) fn pause(&self, reason: &str) {
        let mut pause = self.pause.lock().unwrap();
        pause.generation += 1;
        if !pause.paused {
            pause.paused = true;
            warn!("cache writes paused: {reason}");
        }
    }

    fn pause_generation(&self) -> u64 {
        self.pause.lock().unwrap().generation
    }

    /// Lifts the pause unless something paused writes again after `seen` was read.
    fn resume(&self, seen: u64) {
        let mut pause = self.pause.lock().unwrap();
        if pause.paused && pause.generation == seen {
            pause.paused = false;
            warn!("cache writes resumed");
        }
    }

    /// Cached blobs sorted by mtime, oldest first. Unexpected entries are skipped.
    fn scan(&self, warn_unexpected: bool) -> io::Result<Vec<Entry>> {
        let mut entries = Vec::new();
        for item in fs::read_dir(&self.blobs)? {
            let item = item?;
            let name = item.file_name();
            let expected = name.to_str().is_some_and(is_digest_hex)
                && item.file_type().is_ok_and(|kind| kind.is_file());
            if !expected {
                if warn_unexpected {
                    warn!(path = %item.path().display(), "ignoring unexpected entry in cache directory");
                }
                continue;
            }
            let Ok(metadata) = item.metadata() else {
                continue;
            };
            let Ok(modified) = metadata.modified() else {
                continue;
            };
            entries.push(Entry {
                name,
                size: metadata.len(),
                modified,
            });
        }
        entries.sort_by_key(|entry| entry.modified);
        Ok(entries)
    }

    fn usage(&self, threshold: Threshold) -> io::Result<Usage> {
        Ok(match threshold {
            Threshold::Bytes { low, high } => Usage {
                used: self.cached_bytes.load(Relaxed),
                low,
                high,
            },
            Threshold::Percent { low, high } => {
                let (used, total) = disk_usage(&self.dir)?;
                let share = |percent: f64| (total as f64 * percent / 100.0) as u64;
                Usage {
                    used,
                    low: share(low),
                    high: share(high),
                }
            }
        })
    }

    fn measure(&self) -> Option<Usage> {
        let threshold = self.threshold?;
        self.usage(threshold)
            .inspect_err(|err| warn!("failed to measure cache usage: {err}"))
            .ok()
    }

    /// One collection pass: TTL expiry, then LRU down to the low watermark when above the high
    /// one. Afterwards resumes paused writes, or pauses them when removing every blob was not
    /// enough to get below the high watermark.
    fn collect(&self) {
        let seen = self.pause_generation();
        let _publish = self.publish.blocking_lock();
        let usage = self.measure();
        let need = usage
            .filter(|usage| usage.used > usage.high)
            .map_or(0, |usage| usage.used - usage.low);
        let emptied = (need > 0 || self.ttl.is_some()) && self.remove(need);
        let usage = if need > 0 { self.measure() } else { usage };
        match usage {
            // Only reachable with `need > 0`: usage at or below the high watermark needs nothing.
            Some(usage) if usage.used > usage.high => {
                if emptied {
                    self.pause("usage stays above the high watermark with no cached blobs left");
                }
            }
            Some(_) => self.resume(seen),
            None if self.threshold.is_none() => self.resume(seen),
            None => {}
        }
    }

    /// Removes expired blobs and then the oldest ones until `need` bytes are freed.
    /// Returns whether every cached blob was removed.
    fn remove(&self, need: u64) -> bool {
        let entries = match self.scan(false) {
            Ok(entries) => entries,
            Err(err) => {
                warn!("failed to scan cache directory: {err}");
                return false;
            }
        };
        let total = entries.iter().map(|entry| entry.size).sum::<u64>();
        // The counter drifts when blobs are deleted by hand; in size mode trust the scan instead.
        let need = match self.threshold {
            Some(Threshold::Bytes { low, high }) if total > high => total - low,
            Some(Threshold::Bytes { .. }) => 0,
            _ => need,
        };
        let cutoff = self.ttl.and_then(|ttl| SystemTime::now().checked_sub(ttl));
        let count = victims(&entries, cutoff, need);
        let (mut removed, mut freed) = (0, 0);
        for entry in &entries[..count] {
            match fs::remove_file(self.blobs.join(&entry.name)) {
                Ok(()) => {
                    removed += 1;
                    freed += entry.size;
                }
                Err(err) => warn!(blob = ?entry.name, "failed to remove cached blob: {err}"),
            }
        }
        let cached = total - freed;
        self.cached_bytes.store(cached, Relaxed);
        if removed > 0 {
            info!(removed, freed, cached, "cache collection removed blobs");
        }
        removed == entries.len()
    }
}

async fn collect_periodically(cache: Weak<Local>, period: Duration) {
    let mut ticks = tokio::time::interval(period);
    ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        ticks.tick().await;
        let Some(cache) = cache.upgrade() else {
            return;
        };
        if let Err(err) = spawn_blocking(move || cache.collect()).await {
            warn!("cache collection failed: {err}");
        }
    }
}

/// How many of `entries` (sorted oldest first) to remove: every entry older than `cutoff`,
/// and then more until at least `need` bytes are freed.
fn victims(entries: &[Entry], cutoff: Option<SystemTime>, need: u64) -> usize {
    let mut freed = 0;
    entries
        .iter()
        .take_while(|entry| {
            let take = cutoff.is_some_and(|cutoff| entry.modified < cutoff) || freed < need;
            if take {
                freed += entry.size;
            }
            take
        })
        .count()
}

/// A tenth of the TTL within one minute to one hour; one hour without a TTL.
fn touch_interval(ttl: Option<Duration>) -> Duration {
    const MIN: Duration = Duration::from_secs(60);
    const MAX: Duration = Duration::from_secs(3600);
    ttl.map_or(MAX, |ttl| (ttl / 10).clamp(MIN, MAX))
}

/// Used and total bytes of the file system holding `path`, counting reserved blocks as used.
#[allow(clippy::useless_conversion)] // field widths differ between targets
pub(super) fn disk_usage(path: &Path) -> io::Result<(u64, u64)> {
    let path = CString::new(path.as_os_str().as_bytes())?;
    let mut stat = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    // SAFETY: `path` is NUL-terminated and `stat` points to writable memory of the right type.
    if unsafe { libc::statvfs(path.as_ptr(), stat.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: statvfs returned 0, so it filled in `stat`.
    let stat = unsafe { stat.assume_init() };
    let block = u64::from(stat.f_frsize);
    let total = u64::from(stat.f_blocks) * block;
    let available = u64::from(stat.f_bavail) * block;
    Ok((total.saturating_sub(available), total))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entries(spec: &[(u64, u64)]) -> Vec<Entry> {
        spec.iter()
            .map(|&(age_secs, size)| Entry {
                name: OsString::from(format!("{age_secs}")),
                size,
                modified: SystemTime::UNIX_EPOCH + Duration::from_secs(10_000 - age_secs),
            })
            .collect()
    }

    fn ago(secs: u64) -> Option<SystemTime> {
        Some(SystemTime::UNIX_EPOCH + Duration::from_secs(10_000 - secs))
    }

    #[test]
    fn selects_oldest_entries() {
        let list = entries(&[(400, 10), (300, 10), (200, 10), (100, 10)]);
        assert_eq!(victims(&list, None, 0), 0);
        assert_eq!(victims(&list, None, 1), 1);
        assert_eq!(victims(&list, None, 10), 1);
        assert_eq!(victims(&list, None, 11), 2);
        assert_eq!(victims(&list, None, 1000), 4);
        assert_eq!(victims(&list, ago(250), 0), 2);
        assert_eq!(victims(&list, ago(250), 15), 2);
        assert_eq!(victims(&list, ago(250), 25), 3);
        assert_eq!(victims(&list, ago(450), 15), 2);
        assert_eq!(victims(&list, ago(400), 0), 0);
        assert_eq!(victims(&[], ago(1), 100), 0);
    }

    #[test]
    fn touch_interval_follows_ttl() {
        let secs = Duration::from_secs;
        assert_eq!(touch_interval(None), secs(3600));
        assert_eq!(touch_interval(Some(secs(7 * 86400))), secs(3600));
        assert_eq!(touch_interval(Some(secs(5 * 3600))), secs(1800));
        assert_eq!(touch_interval(Some(secs(300))), secs(60));
    }

    #[test]
    fn measures_disk_usage() {
        let (used, total) = disk_usage(Path::new("/")).unwrap();
        assert!(total > 0 && used <= total);
        assert!(disk_usage(Path::new("/nonexistent/path")).is_err());
    }
}
