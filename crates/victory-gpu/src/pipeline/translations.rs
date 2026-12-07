//! Runtime DXIL retention, inspired by KelboLive's larpcity/larp#2016.
//! Each shader serializes its own construction. The cache lock only covers
//! bookkeeping. A weak directory lets another pipeline share a live stage
//! even after its translation has fallen out of the LRU.
use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex, OnceLock, Weak};

use super::Translated;

type Key = [u8; 32];

struct Entry<T> {
    value: Weak<T>,
    bytes: u64,
    retained_at: Option<u64>,
}

pub(super) struct Cache<T> {
    entries: HashMap<Key, Entry<T>>,
    retained: BTreeMap<u64, (Key, Arc<T>)>,
    clock: u64,
    bytes: u64,
    budget: u64,
    hits: u64,
    misses: u64,
    evictions: u64,
}

pub(super) fn cache() -> std::sync::MutexGuard<'static, Cache<Translated>> {
    static CACHE: OnceLock<Mutex<Cache<Translated>>> = OnceLock::new();
    CACHE
        .get_or_init(|| {
            let budget = std::env::var_os("VICTORY_TRANSLATION_CACHE_MB")
                .map_or(0, |value| cache_budget(&value));
            Mutex::new(Cache::new(budget))
        })
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

fn cache_budget(value: &std::ffi::OsStr) -> u64 {
    match value.to_str().and_then(|s| s.trim().parse::<u64>().ok()) {
        Some(mib) => mib.saturating_mul(1 << 20),
        None => {
            tracing::warn!(?value, "invalid VICTORY_TRANSLATION_CACHE_MB, using permanent retention");
            0
        }
    }
}

impl<T> Cache<T> {
    fn new(budget: u64) -> Self {
        Self {
            entries: HashMap::new(),
            retained: BTreeMap::new(),
            clock: 0,
            bytes: 0,
            budget,
            hits: 0,
            misses: 0,
            evictions: 0,
        }
    }

    pub(super) fn get(&mut self, key: Key) -> Option<Arc<T>> {
        let Some((value, bytes)) = self
            .entries
            .get(&key)
            .and_then(|e| Some((e.value.upgrade()?, e.bytes)))
        else {
            self.misses += 1;
            return None;
        };
        self.hits += 1;
        if self.budget != 0 {
            self.retain(key, &value, bytes);
        }
        Some(value)
    }

    pub(super) fn retain(&mut self, key: Key, value: &Arc<T>, bytes: u64) {
        if let Some(old) = self.entries.get(&key)
            && let Some(stamp) = old.retained_at
        {
            self.retained.remove(&stamp);
            self.bytes -= old.bytes;
        }
        // An oversized stage lives solely by its leases. It cannot fit even
        // in an empty cache, so leave the other retained shaders alone.
        if self.budget != 0 && bytes > self.budget {
            self.entries.insert(
                key,
                Entry {
                    value: Arc::downgrade(value),
                    bytes,
                    retained_at: None,
                },
            );
            return;
        }
        self.clock += 1;
        self.entries.insert(
            key,
            Entry {
                value: Arc::downgrade(value),
                bytes,
                retained_at: Some(self.clock),
            },
        );
        self.retained.insert(self.clock, (key, value.clone()));
        self.bytes += bytes;
        while self.budget != 0 && self.bytes > self.budget {
            let (_, (oldest, _value)) = self.retained.pop_first().expect("nonempty retention");
            let entry = self.entries.get_mut(&oldest).expect("retained entry");
            entry.retained_at = None;
            self.bytes -= entry.bytes;
            self.evictions += 1;
        }
    }

    /// Count a translation once however many stages lease it. Weak directory
    /// entries for expired translations carry no DXIL or binding vectors.
    pub(super) fn live(&self) -> (u64, u64, usize) {
        let mut totals = (0, 0, 0);
        for entry in self.entries.values() {
            let owners = entry.value.strong_count();
            if owners > 0 {
                totals.0 += 1;
                totals.1 += entry.bytes;
                totals.2 += owners - usize::from(entry.retained_at.is_some());
            }
        }
        totals
    }
}

pub(super) fn memory() -> (u64, u64) {
    let cache = cache();
    let (live_entries, live_dxil_bytes, leases) = cache.live();
    let retained_entries = cache.retained.len();
    let retained_dxil_bytes = cache.bytes;
    let (budget_bytes, hits, misses, evictions) =
        (cache.budget, cache.hits, cache.misses, cache.evictions);
    drop(cache);
    tracing::info!(
        live_entries,
        live_dxil_bytes,
        leases,
        retained_entries,
        retained_dxil_bytes,
        budget_bytes,
        hits,
        misses,
        evictions,
        "shader translation cache"
    );
    (live_entries, live_dxil_bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn translation_cache_replacement() {
        for size in [2, 1, 4] {
            let mut c = Cache::new(3);
            let old = Arc::new(vec![7; 2]);
            let new = Arc::new(vec![8; size]);
            c.retain([0; 32], &old, 2);
            c.retain([1; 32], &Arc::new(vec![9]), 1);
            c.retain([0; 32], &new, size as u64);
            let fits = size <= 3;
            assert_eq!(c.bytes, if fits { 1 + size as u64 } else { 1 });
            assert_eq!(c.retained.len(), 1 + usize::from(fits));
            assert_eq!(Arc::strong_count(&old), 1);
            assert_eq!(old[0], 7);
            assert!(Arc::ptr_eq(&new, &c.get([0; 32]).unwrap()));
            drop(new);
            assert_eq!(c.get([0; 32]).is_some(), fits);
            assert!(c.get([1; 32]).is_some());
            assert_eq!(c.evictions, 0);
        }
    }

    #[test]
    fn translation_cache_budget_values() {
        for (text, bytes) in [(" 2 ", 2 << 20), ("0", 0), ("bad", 0), ("", 0)] {
            assert_eq!(cache_budget(text.as_ref()), bytes);
        }
    }

    #[test]
    fn translation_cache_leases_and_recency() {
        let mut c = Cache::new(2);
        let stage = Arc::new(vec![42u8]);
        c.retain([1; 32], &stage, 1);
        c.retain([2; 32], &Arc::new(vec![2]), 1);
        drop(c.get([1; 32]).unwrap());
        c.retain([3; 32], &Arc::new(vec![3]), 1);
        assert!(c.get([2; 32]).is_none());
        c.retain([4; 32], &Arc::new(vec![4]), 1);
        assert_eq!(c.live(), (3, 3, 1));
        assert!(Arc::ptr_eq(&stage, &c.get([1; 32]).unwrap()));
        assert_eq!(stage[0], 42);
        assert_eq!((c.hits, c.misses, c.evictions), (2, 1, 3));
    }

    #[test]
    fn translation_cache_oversized_and_unbounded() {
        for budget in [1, 0] {
            let mut c = Cache::new(budget);
            let stage = Arc::new(vec![7; 2]);
            c.retain([0; 32], &stage, 2);
            assert_eq!(c.live(), (1, 2, 1));
            drop(stage);
            assert_eq!(c.get([0; 32]).is_some(), budget == 0);
        }
    }
}
