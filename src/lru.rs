//! Unified O(1) LRU caches built on `hashlink::LinkedHashMap`.

use std::borrow::Borrow;
use std::hash::Hash;

use hashlink::LinkedHashMap;

/// Entry-count-bounded O(1) LRU cache.
#[cfg_attr(
    not(all(target_family = "wasm", target_os = "unknown")),
    allow(dead_code)
)]
pub(crate) struct CountLru<K, V> {
    map: LinkedHashMap<K, V>,
    capacity: usize,
}

#[cfg_attr(
    not(all(target_family = "wasm", target_os = "unknown")),
    allow(dead_code)
)]
impl<K: Eq + Hash, V> CountLru<K, V> {
    pub(crate) fn new(capacity: usize) -> Self {
        Self {
            map: LinkedHashMap::new(),
            capacity: capacity.max(1),
        }
    }

    /// Look up `key` and promote it to most-recently-used.
    pub(crate) fn get<Q>(&mut self, key: &Q) -> Option<&V>
    where
        K: Borrow<Q>,
        Q: Eq + Hash + ?Sized,
    {
        self.map.to_back(key)?;
        self.map.get(key)
    }

    /// Look up `key` mutably and promote it to most-recently-used.
    pub(crate) fn get_mut<Q>(&mut self, key: &Q) -> Option<&mut V>
    where
        K: Borrow<Q>,
        Q: Eq + Hash + ?Sized,
    {
        self.map.to_back(key)?;
        self.map.get_mut(key)
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.map.is_empty()
    }

    /// Insert or overwrite `key`, promoting it to MRU and evicting LRU if over capacity.
    pub(crate) fn insert(&mut self, key: K, value: V) {
        if self.map.contains_key(&key) {
            self.map.insert(key, value);
            return;
        }
        while self.map.len() >= self.capacity {
            if self.map.pop_front().is_none() {
                break;
            }
        }
        self.map.insert(key, value);
    }

    pub(crate) fn remove<Q>(&mut self, key: &Q) -> Option<V>
    where
        K: Borrow<Q>,
        Q: Eq + Hash + ?Sized,
    {
        self.map.remove(key)
    }

    pub(crate) fn retain<F>(&mut self, mut keep: F)
    where
        F: FnMut(&K, &mut V) -> bool,
    {
        self.map.retain(|k, v| keep(k, v));
    }

    pub(crate) fn clear(&mut self) {
        self.map.clear();
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.map.len()
    }
}

/// Byte-budgeted O(1) LRU cache.
///
/// Retains at least 1 entry when inserting an item larger than `max_bytes` so
/// oversized single items remain usable instead of thrashing on every access.
#[cfg_attr(
    not(all(target_family = "wasm", target_os = "unknown")),
    allow(dead_code)
)]
pub(crate) struct ByteLru<K, V> {
    map: LinkedHashMap<K, (V, usize)>,
    total_bytes: usize,
    max_bytes: usize,
}

#[cfg_attr(
    not(all(target_family = "wasm", target_os = "unknown")),
    allow(dead_code)
)]
impl<K: Eq + Hash, V> ByteLru<K, V> {
    pub(crate) fn new(max_bytes: usize) -> Self {
        Self {
            map: LinkedHashMap::new(),
            total_bytes: 0,
            max_bytes: max_bytes.max(1024),
        }
    }

    pub(crate) fn set_max_bytes(&mut self, max_bytes: usize) {
        self.max_bytes = max_bytes.max(1024);
        self.evict_excess();
    }

    /// Look up `key` and promote it to most-recently-used.
    pub(crate) fn get_cloned<Q>(&mut self, key: &Q) -> Option<V>
    where
        K: Borrow<Q>,
        Q: Eq + Hash + ?Sized,
        V: Clone,
    {
        self.map.to_back(key)?;
        self.map.get(key).map(|(v, _)| v.clone())
    }

    pub(crate) fn contains_key<Q>(&self, key: &Q) -> bool
    where
        K: Borrow<Q>,
        Q: Eq + Hash + ?Sized,
    {
        self.map.contains_key(key)
    }

    pub(crate) fn keys(&self) -> impl Iterator<Item = &K> {
        self.map.keys()
    }

    pub(crate) fn insert(&mut self, key: K, value: V, size_bytes: usize) {
        if let Some((_, prev_size)) = self.map.remove(&key) {
            self.total_bytes = self.total_bytes.saturating_sub(prev_size);
        }
        self.total_bytes = self.total_bytes.saturating_add(size_bytes);
        self.map.insert(key, (value, size_bytes));
        self.evict_excess();
    }

    pub(crate) fn retain<F>(&mut self, mut keep: F)
    where
        F: FnMut(&K) -> bool,
    {
        let mut total = self.total_bytes;
        self.map.retain(|k, (_, size)| {
            if keep(k) {
                true
            } else {
                total = total.saturating_sub(*size);
                false
            }
        });
        self.total_bytes = total;
    }

    pub(crate) fn clear(&mut self) {
        self.map.clear();
        self.total_bytes = 0;
    }

    #[cfg(test)]
    pub(crate) fn total_bytes(&self) -> usize {
        self.total_bytes
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.map.len()
    }

    fn evict_excess(&mut self) {
        while self.total_bytes > self.max_bytes && self.map.len() > 1 {
            if let Some((_, (_, removed_bytes))) = self.map.pop_front() {
                self.total_bytes = self.total_bytes.saturating_sub(removed_bytes);
            } else {
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn test_count_lru_promotes_on_get_and_retains() {
        let mut lru = CountLru::new(2);
        lru.insert("a", 1);
        lru.insert("b", 2);
        // Accessing "a" promotes it to MRU so "b" is evicted next.
        assert_eq!(lru.get(&"a"), Some(&1));
        lru.insert("c", 3);
        assert_eq!(lru.len(), 2);
        assert_eq!(lru.get(&"b"), None);
        assert_eq!(lru.get(&"a"), Some(&1));
        assert_eq!(lru.get(&"c"), Some(&3));

        lru.retain(|k, _| *k != "a");
        assert_eq!(lru.len(), 1);
        assert_eq!(lru.get(&"a"), None);
    }

    #[test]
    fn test_byte_lru_budget_accounting_prefix_retain_and_oversized() {
        let mut lru: ByteLru<PathBuf, u32> = ByteLru::new(1024);
        let a = PathBuf::from("/stores/a/p1.pack");
        let b = PathBuf::from("/stores/ab/p2.pack");
        let c = PathBuf::from("/stores/a/p3.pack");

        lru.insert(a.clone(), 1, 500);
        lru.insert(b.clone(), 2, 500);
        assert_eq!(lru.total_bytes(), 1000);

        // Promote a so inserting c evicts b.
        assert_eq!(lru.get_cloned(&a), Some(1));
        lru.insert(c.clone(), 3, 400);
        assert_eq!(lru.get_cloned(&b), None);
        assert_eq!(lru.total_bytes(), 900);

        // Component-wise Path::starts_with must NOT match /stores/ab when removing /stores/a.
        lru.insert(b.clone(), 2, 100);
        assert_eq!(lru.total_bytes(), 1000);
        let prefix = PathBuf::from("/stores/a");
        lru.retain(|k| !k.starts_with(&prefix));
        assert_eq!(lru.len(), 1);
        assert_eq!(lru.get_cloned(&b), Some(2));
        assert_eq!(lru.total_bytes(), 100);

        // Oversized single entry stays cached (len > 1 guard).
        lru.insert(PathBuf::from("/stores/huge.pack"), 9, 4096);
        assert_eq!(lru.len(), 1);
        assert_eq!(lru.total_bytes(), 4096);
    }
}
