//! Local disk cache for content-addressed blobs and manifests.

mod manifest;

use std::{
    ffi::CString,
    fs::{self, File},
    io,
    os::unix::{ffi::OsStrExt, fs::OpenOptionsExt},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, Weak},
    time::{Duration, SystemTime},
};

use axum::{body::Bytes, http::HeaderValue};
use tokio::{task::spawn_blocking, time::MissedTickBehavior};
use tokio_util::task::TaskTracker;
use tracing::{debug, info, warn};

use super::{CacheKey, Kind, Lookup, Source, blocking, is_digest_hex};
use crate::config::{CacheConfig, Threshold};

pub(super) struct Local {
    dir: PathBuf,
    blobs: PathBuf,
    manifests: PathBuf,
    tmp: PathBuf,
    threshold: Option<Threshold>,
    ttl: Option<Duration>,
    touch_after: Duration,
    /// Held across rename and collection so a scan cannot lose a concurrent publish.
    cached_bytes: Arc<tokio::sync::Mutex<u64>>,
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
    path: PathBuf,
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
    /// Prepares the cache directories and starts periodic collection. Requires a Tokio runtime.
    pub(super) fn open(
        config: &CacheConfig,
        tmp: &Path,
        tasks: TaskTracker,
    ) -> Result<Arc<Self>, String> {
        let failed = |action: &str, err: io::Error| {
            format!(
                "CACHE_DIR {}: failed to {action}: {err}",
                config.dir.display()
            )
        };
        let blobs = config.dir.join("sha256");
        let parent = config.dir.join("manifests");
        let manifests = parent.join("sha256");
        for dir in [&blobs, &parent, &manifests] {
            fs::create_dir_all(dir).map_err(|err| failed("create directories", err))?;
            // Collection deletes from both trees; never follow a link out.
            if !fs::symlink_metadata(dir).is_ok_and(|metadata| metadata.is_dir()) {
                return Err(format!(
                    "{} must be a directory, not a symlink",
                    dir.display()
                ));
            }
        }
        for dir in [&blobs, &manifests] {
            probe_publish(tmp, dir).map_err(|err| failed("write", err))?;
        }

        let entries = Self::scan(&blobs, &manifests, true).map_err(|err| failed("scan", err))?;
        let total = entries.iter().map(|entry| entry.size).sum();
        let cache = Arc::new(Self {
            dir: config.dir.clone(),
            blobs,
            manifests,
            tmp: tmp.to_path_buf(),
            threshold: config.threshold,
            ttl: config.ttl,
            touch_after: touch_interval(config.ttl),
            cached_bytes: Arc::new(tokio::sync::Mutex::new(total)),
            pause: Mutex::new(Pause::default()),
        });
        if cache.threshold.is_none() && cache.ttl.is_none() {
            warn!(
                "neither CACHE_GC_THRESHOLD nor CACHE_TTL is set, cached objects are never removed"
            );
        }
        tokio::spawn(collect_periodically(
            Arc::downgrade(&cache),
            config.gc_interval,
            tasks,
        ));
        Ok(cache)
    }

    pub(super) fn is_paused(&self) -> bool {
        self.pause.lock().unwrap().paused
    }

    /// Opens a cached object, refreshing its mtime when it is older than the touch interval.
    pub(super) async fn lookup(self: &Arc<Self>, key: &CacheKey) -> Lookup {
        let cache = self.clone();
        let key = key.clone();
        blocking(move || cache.open_object(&key))
            .await
            .unwrap_or(Lookup::Unusable)
    }

    fn open_object(&self, key: &CacheKey) -> io::Result<Lookup> {
        let path = match key.kind {
            Kind::Blob => self.blobs.join(&key.hex),
            Kind::Manifest => self.manifests.join(&key.hex),
        };
        let Some((file, metadata)) = open_file(&path)? else {
            return Ok(Lookup::Miss);
        };
        let (len, offset, content_type) = match key.kind {
            Kind::Blob => (
                metadata.len(),
                0,
                HeaderValue::from_static("application/octet-stream"),
            ),
            Kind::Manifest => match manifest::read(&file, metadata.len())? {
                manifest::Record::Valid {
                    len,
                    offset,
                    content_type,
                } => (len, offset, content_type),
                manifest::Record::Corrupt | manifest::Record::Unknown => return Ok(Lookup::Miss),
            },
        };
        let now = SystemTime::now();
        let stale = metadata.modified().is_ok_and(|modified| {
            now.duration_since(modified)
                .is_ok_and(|age| age > self.touch_after)
        });
        if stale && let Err(err) = file.set_modified(now) {
            debug!(path = %path.display(), "failed to refresh cache mtime: {err}");
        }
        Ok(Lookup::Hit(Source::complete(
            file,
            len,
            offset,
            content_type,
        )))
    }

    pub(super) async fn publish(&self, key: &CacheKey, tmp: &Path, len: u64) -> io::Result<()> {
        // Wait without holding a blocking thread while a collection pass runs.
        let mut cached = self.cached_bytes.clone().lock_owned().await;
        let tmp = tmp.to_path_buf();
        let target = self.blobs.join(&key.hex);
        blocking(move || {
            let previous = match fs::symlink_metadata(&target) {
                Ok(metadata) if metadata.is_file() => metadata.len(),
                Ok(_) => return Err(io::Error::other("invalid blob target")),
                Err(err) if err.kind() == io::ErrorKind::NotFound => 0,
                Err(err) => return Err(err),
            };
            fs::rename(tmp, target)?;
            *cached = cached.saturating_sub(previous) + len;
            Ok(())
        })
        .await
    }

    pub(super) async fn publish_manifest(
        self: &Arc<Self>,
        key: &CacheKey,
        content_type: &str,
        body: Bytes,
    ) -> io::Result<()> {
        let target = self.manifests.join(&key.hex);
        let tmp = self.tmp.clone();
        let content_type = content_type.to_owned();
        let staged = blocking(move || {
            if manifest::replaceable(&target)?.is_none() {
                return Ok(None);
            }
            let pending = manifest::stage(&tmp, content_type, &body)?;
            Ok(Some((pending, target)))
        })
        .await?;
        let Some((pending, target)) = staged else {
            return Ok(());
        };
        let mut cached = self.cached_bytes.clone().lock_owned().await;
        blocking(move || {
            if let Some(previous) = manifest::replaceable(&target)? {
                fs::rename(&pending.path, target)?;
                *cached = cached.saturating_sub(previous) + pending.len;
            }
            Ok(())
        })
        .await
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

    /// Cached objects sorted by mtime, oldest first. Unexpected entries are skipped.
    fn scan(blobs: &Path, manifests: &Path, warn_unexpected: bool) -> io::Result<Vec<Entry>> {
        let mut entries = Vec::new();
        for item in fs::read_dir(blobs)?.chain(fs::read_dir(manifests)?) {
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
                path: item.path(),
                size: metadata.len(),
                modified,
            });
        }
        entries.sort_by_key(|entry| entry.modified);
        Ok(entries)
    }

    fn usage(&self, threshold: Threshold, cached: u64) -> io::Result<Usage> {
        Ok(match threshold {
            Threshold::Bytes { low, high } => Usage {
                used: cached,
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

    fn measure(&self, cached: u64) -> Option<Usage> {
        let threshold = self.threshold?;
        self.usage(threshold, cached)
            .inspect_err(|err| warn!("failed to measure cache usage: {err}"))
            .ok()
    }

    /// One collection pass: TTL expiry, then LRU down to the low watermark when above the high
    /// one. Afterwards resumes paused writes, or pauses them when removing every eligible object was not
    /// enough to get below the high watermark.
    fn collect(&self) {
        let seen = self.pause_generation();
        let mut cached = self.cached_bytes.blocking_lock();
        let usage = self.measure(*cached);
        let need = usage
            .filter(|usage| usage.used > usage.high)
            .map_or(0, |usage| usage.used - usage.low);
        let emptied = (need > 0 || self.ttl.is_some()) && self.remove(need, &mut cached);
        let usage = if need > 0 {
            self.measure(*cached)
        } else {
            usage
        };
        match usage {
            // Only reachable with `need > 0`: usage at or below the high watermark needs nothing.
            Some(usage) if usage.used > usage.high => {
                if emptied {
                    self.pause(
                        "usage stays above the high watermark with no eligible objects left",
                    );
                }
            }
            Some(_) => self.resume(seen),
            None if self.threshold.is_none() => self.resume(seen),
            None => {}
        }
    }

    /// Removes expired objects and then the oldest ones until `need` bytes are freed.
    /// Returns whether every eligible object was removed.
    fn remove(&self, need: u64, cached: &mut u64) -> bool {
        let mut entries = match Self::scan(&self.blobs, &self.manifests, false) {
            Ok(entries) => entries,
            Err(err) => {
                warn!("failed to scan cache directory: {err}");
                return false;
            }
        };
        let total = entries.iter().map(|entry| entry.size).sum::<u64>();
        // The counter drifts when files are deleted by hand; in size mode trust the scan instead.
        let need = match self.threshold {
            Some(Threshold::Bytes { low, high }) if total > high => total - low,
            Some(Threshold::Bytes { .. }) => 0,
            _ => need,
        };
        let cutoff = self.ttl.and_then(|ttl| SystemTime::now().checked_sub(ttl));
        entries.retain(|entry| {
            !entry.path.starts_with(&self.manifests)
                || (need == 0 && !cutoff.is_some_and(|time| entry.modified < time))
                || manifest::can_remove(&entry.path)
        });
        let count = victims(&entries, cutoff, need);
        let (mut removed, mut freed) = (0, 0);
        for entry in &entries[..count] {
            match fs::remove_file(&entry.path) {
                Ok(()) => {
                    removed += 1;
                    freed += entry.size;
                }
                Err(err) => {
                    warn!(path = %entry.path.display(), "failed to remove cached object: {err}")
                }
            }
        }
        *cached = total - freed;
        if removed > 0 {
            info!(
                removed,
                freed,
                cached = *cached,
                "cache collection removed objects"
            );
        }
        removed == entries.len()
    }
}

fn open_file(path: &Path) -> io::Result<Option<(File, fs::Metadata)>> {
    let file = match File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
    {
        Ok(file) => file,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err),
    };
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(io::Error::other("expected a regular cache file"));
    }
    Ok(Some((file, metadata)))
}

fn probe_publish(tmp: &Path, dir: &Path) -> io::Result<()> {
    let name = format!("rp-{}", uuid::Uuid::new_v4());
    let probe = tmp.join(&name);
    let published = dir.join(name);
    File::create_new(&probe)?;
    if let Err(err) = fs::rename(&probe, &published) {
        let _ = fs::remove_file(probe);
        return Err(err);
    }
    fs::remove_file(published)
}

async fn collect_periodically(cache: Weak<Local>, period: Duration, tasks: TaskTracker) {
    let mut ticks = tokio::time::interval(period);
    ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        ticks.tick().await;
        let _active = tasks.token();
        if tasks.is_closed() {
            return;
        }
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
    use crate::cache::hex;
    use ring::digest;
    use uuid::Uuid;

    const MEDIA_TYPE: &str = "application/vnd.oci.image.manifest.v1+json";
    const BODY: &[u8] = b"{\n}\n";

    fn setup() -> (CacheConfig, PathBuf, CacheKey) {
        let dir = std::env::temp_dir().join(Uuid::new_v4().to_string());
        let tmp = dir.join("tmp");
        fs::create_dir_all(&tmp).unwrap();
        let config = CacheConfig {
            dir,
            ha: None,
            temp_max_size: None,
            temp_min_free: None,
            threshold: None,
            ttl: None,
            gc_interval: Duration::from_secs(3600),
        };
        let key = CacheKey {
            kind: Kind::Manifest,
            hex: hex(digest::digest(&digest::SHA256, BODY).as_ref()),
        };
        (config, tmp, key)
    }

    #[tokio::test]
    async fn scan_counts_both_kinds_and_collects_by_shared_mtime() {
        let (config, tmp, key) = setup();
        let blob = config.dir.join("sha256").join(&key.hex);
        let manifest = config.dir.join("manifests/sha256").join(&key.hex);
        fs::create_dir_all(blob.parent().unwrap()).unwrap();
        fs::create_dir_all(manifest.parent().unwrap()).unwrap();
        fs::write(&blob, BODY).unwrap();
        fs::write(blob.with_file_name("unexpected"), b"ignored").unwrap();
        let pending = manifest::stage(&tmp, MEDIA_TYPE.to_owned(), BODY).unwrap();
        fs::rename(&pending.path, &manifest).unwrap();
        let old = SystemTime::UNIX_EPOCH + Duration::from_secs(100);
        for path in [&blob, &manifest] {
            File::open(path).unwrap().set_modified(old).unwrap();
        }
        let local = Local::open(&config, &tmp, TaskTracker::new()).unwrap();
        let mut cached = local.cached_bytes.lock().await;
        assert_eq!(*cached, pending.len + BODY.len() as u64);
        let Lookup::Hit(source) = local.lookup(&key).await else {
            panic!("expected manifest hit");
        };
        assert_eq!(source.content_type, MEDIA_TYPE);
        assert_eq!(source.len, BODY.len() as u64);
        let range = axum::body::to_bytes(source.into_range(1..3), 2)
            .await
            .unwrap();
        assert_eq!(&range[..], &BODY[1..3]);
        assert!(fs::metadata(&manifest).unwrap().modified().unwrap() > old);
        assert!(!local.remove(1, &mut cached));
        assert_eq!(*cached, pending.len);
        assert!(!blob.exists());
        assert!(manifest.exists());
        fs::remove_dir_all(config.dir).unwrap();
    }

    #[tokio::test]
    async fn unknown_version_survives_refill_and_collection() {
        let (config, tmp, key) = setup();
        let target = config.dir.join("manifests/sha256").join(&key.hex);
        fs::create_dir_all(target.parent().unwrap()).unwrap();
        let future = b"RPMF\x02";
        fs::write(&target, future).unwrap();
        let local = Local::open(&config, &tmp, TaskTracker::new()).unwrap();
        assert!(matches!(local.lookup(&key).await, Lookup::Miss));
        local
            .publish_manifest(&key, MEDIA_TYPE, Bytes::from_static(BODY))
            .await
            .unwrap();
        let mut cached = local.cached_bytes.lock().await;
        local.remove(u64::MAX, &mut cached);
        assert_eq!(*cached, future.len() as u64);
        assert_eq!(fs::read(&target).unwrap(), future);
        assert!(fs::read_dir(&tmp).unwrap().next().is_none());
        fs::remove_dir_all(config.dir).unwrap();
    }

    #[tokio::test]
    async fn racing_repairs_charge_one_complete_manifest() {
        let (config, tmp, key) = setup();
        let target = config.dir.join("manifests/sha256").join(&key.hex);
        fs::create_dir_all(target.parent().unwrap()).unwrap();
        fs::write(&target, b"RPMF\x01").unwrap();
        let local = Local::open(&config, &tmp, TaskTracker::new()).unwrap();
        assert!(matches!(local.lookup(&key).await, Lookup::Miss));
        let mut writers = tokio::task::JoinSet::new();
        for _ in 0..16 {
            let local = local.clone();
            let key = key.clone();
            writers.spawn(async move {
                local
                    .publish_manifest(&key, MEDIA_TYPE, Bytes::from_static(BODY))
                    .await
            });
        }
        while let Some(result) = writers.join_next().await {
            result.unwrap().unwrap();
        }
        let published = fs::read(&target).unwrap();
        assert_eq!(*local.cached_bytes.lock().await, published.len() as u64);
        local
            .publish_manifest(&key, "application/json", Bytes::from_static(BODY))
            .await
            .unwrap();
        assert_eq!(fs::read(&target).unwrap(), published);
        let Lookup::Hit(source) = local.lookup(&key).await else {
            panic!("expected repaired manifest");
        };
        let bytes = axum::body::to_bytes(source.into_body(), BODY.len())
            .await
            .unwrap();
        assert_eq!(&bytes[..], BODY);
        assert!(fs::read_dir(&tmp).unwrap().next().is_none());
        fs::remove_dir_all(config.dir).unwrap();
    }

    fn entries(spec: &[(u64, u64)]) -> Vec<Entry> {
        spec.iter()
            .map(|&(age_secs, size)| Entry {
                path: PathBuf::from(age_secs.to_string()),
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
