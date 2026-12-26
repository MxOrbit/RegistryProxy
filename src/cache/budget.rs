use std::{
    io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use super::local::disk_usage;
use crate::config::CacheConfig;

pub(super) struct Budget {
    tmp: PathBuf,
    max_size: Option<u64>,
    min_free: Option<u64>,
    totals: Mutex<Totals>,
}

#[derive(Default)]
struct Totals {
    reserved: u64,
    unwritten: u64,
}

pub(super) struct Reservation {
    budget: Arc<Budget>,
    len: u64,
    remaining: u64,
}

impl Budget {
    pub(super) fn new(config: &CacheConfig) -> Arc<Self> {
        Arc::new(Self {
            tmp: config.dir.join("tmp"),
            max_size: config.temp_max_size,
            min_free: config.temp_min_free,
            totals: Mutex::default(),
        })
    }

    pub(super) fn reserve(self: &Arc<Self>, len: u64) -> io::Result<Option<Reservation>> {
        self.reserve_with(len, disk_usage)
    }

    fn reserve_with(
        self: &Arc<Self>,
        len: u64,
        usage: impl FnOnce(&Path) -> io::Result<(u64, u64)>,
    ) -> io::Result<Option<Reservation>> {
        let mut totals = self.totals.lock().unwrap();
        let Some(reserved) = totals.reserved.checked_add(len) else {
            return Ok(None);
        };
        if self.max_size.is_some_and(|max| reserved > max) {
            return Ok(None);
        }
        let unwritten = totals.unwritten + len;
        if let Some(min_free) = self.min_free {
            let (used, total) = usage(&self.tmp)?;
            let free_after = total
                .checked_sub(used)
                .and_then(|free| free.checked_sub(unwritten));
            if free_after.is_none_or(|free| free < min_free) {
                return Ok(None);
            }
        }
        totals.reserved = reserved;
        totals.unwritten = unwritten;
        Ok(Some(Reservation {
            budget: Arc::clone(self),
            len,
            remaining: len,
        }))
    }
}

impl Reservation {
    pub(super) fn written(&mut self, bytes: u64) {
        let mut totals = self.budget.totals.lock().unwrap();
        let written = bytes.min(self.remaining);
        self.remaining -= written;
        totals.unwritten -= written;
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        let mut totals = self.budget.totals.lock().unwrap();
        totals.reserved -= self.len;
        totals.unwritten -= self.remaining;
    }
}

#[cfg(test)]
mod tests {
    use std::{sync::Barrier, thread, time::Duration};

    use super::*;

    fn budget(max_size: Option<u64>, min_free: Option<u64>) -> Arc<Budget> {
        Budget::new(&CacheConfig {
            dir: PathBuf::from("/cache"),
            ha: None,
            temp_max_size: max_size,
            temp_min_free: min_free,
            threshold: None,
            ttl: None,
            gc_interval: Duration::from_secs(300),
        })
    }

    #[test]
    fn concurrent_reservations_hold_full_size_until_drop() {
        let budget = budget(Some(32), None);
        let start = Barrier::new(16);
        let mut reservations = thread::scope(|scope| {
            let workers: Vec<_> = (0..16)
                .map(|_| {
                    scope.spawn(|| {
                        start.wait();
                        budget.reserve(8).unwrap()
                    })
                })
                .collect();
            workers
                .into_iter()
                .filter_map(|worker| worker.join().unwrap())
                .collect::<Vec<_>>()
        });
        assert_eq!(reservations.len(), 4);
        for reservation in &mut reservations {
            reservation.written(8);
        }
        assert!(budget.reserve(1).unwrap().is_none());
        drop(reservations);
        assert!(budget.reserve(32).unwrap().is_some());
    }

    #[test]
    fn free_space_counts_only_unwritten_bytes_and_recovers() {
        let budget = budget(None, Some(10));
        let reserve = |len, used| budget.reserve_with(len, |_| Ok((used, 100))).unwrap();
        let mut first = reserve(60, 10).unwrap();
        first.written(10);
        first.written(15);
        assert!(reserve(21, 35).is_none());
        let second = reserve(20, 35).unwrap();
        first.written(u64::MAX);
        first.written(1);
        assert!(reserve(1, 70).is_none());
        drop(first);
        assert!(reserve(71, 0).is_none());
        drop(second);
        assert!(reserve(90, 0).is_some());
    }

    #[test]
    fn disk_errors_and_exhaustion_do_not_consume_budget() {
        let budget = budget(Some(10), Some(5));
        let failed = budget.reserve_with(10, |path| {
            assert_eq!(path, Path::new("/cache/tmp"));
            Err(io::ErrorKind::NotFound.into())
        });
        assert!(matches!(failed, Err(err) if err.kind() == io::ErrorKind::NotFound));
        assert!(budget.reserve_with(10, |_| Ok((1, 15))).unwrap().is_none());
        assert!(budget.reserve_with(10, |_| Ok((0, 15))).unwrap().is_some());
    }

    #[test]
    fn overflow_cannot_admit_or_leak_a_reservation() {
        let unlimited = budget(None, None);
        let mut full = unlimited.reserve(u64::MAX).unwrap().unwrap();
        assert!(unlimited.reserve(1).unwrap().is_none());
        full.written(u64::MAX);
        assert!(unlimited.reserve(1).unwrap().is_none());
        drop(full);
        assert!(unlimited.reserve(u64::MAX).unwrap().is_some());

        let limited = budget(None, Some(1));
        let reserve = |len| limited.reserve_with(len, |_| Ok((0, u64::MAX))).unwrap();
        assert!(reserve(u64::MAX).is_none());
        assert!(reserve(u64::MAX - 1).is_some());
    }
}
