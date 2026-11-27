//! Byte-bounded PDF caches. Least-recently-used entries are first;
//! shared values can outlive eviction while a viewport is displayed.

const MAX_ENTRIES: usize = 64;

pub(super) struct ByteCache<K, V> {
    entries: Vec<(K, V, usize)>,
    bytes: usize,
    limit: usize,
}

impl<K: PartialEq, V: Clone> ByteCache<K, V> {
    pub fn new(limit: usize) -> Self {
        Self {
            entries: Vec::new(),
            bytes: 0,
            limit,
        }
    }

    pub fn get(&mut self, key: &K) -> Option<V> {
        let index = self.entries.iter().position(|(k, _, _)| k == key)?;
        let entry = self.entries.remove(index);
        let value = entry.1.clone();
        self.entries.push(entry);
        Some(value)
    }

    pub fn insert(&mut self, key: K, value: V, bytes: usize) {
        if let Some(index) = self.entries.iter().position(|(k, _, _)| *k == key) {
            self.bytes -= self.entries.remove(index).2;
        }
        if bytes > self.limit {
            return;
        }
        while self.bytes > self.limit - bytes || self.entries.len() >= MAX_ENTRIES {
            self.bytes -= self.entries.remove(0).2;
        }
        self.entries.push((key, value, bytes));
        self.bytes += bytes;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn metadata_is_bounded_even_for_empty_values() {
        let mut cache = ByteCache::new(10);
        for key in 0..100 {
            cache.insert(key, (), 0);
        }
        assert_eq!(cache.entries.len(), 64);
        assert_eq!(cache.get(&0), None);
        assert_eq!(cache.get(&99), Some(()));
    }

    #[test]
    fn promotes_hits_accounts_replacements_and_skips_oversized_entries() {
        let mut cache = ByteCache::new(10);
        cache.insert(1, "first", 4);
        cache.insert(2, "second", 4);
        assert_eq!(cache.get(&1), Some("first"));
        cache.insert(3, "third", 4);
        assert_eq!(cache.get(&2), None);
        assert_eq!(cache.bytes, 8);
        cache.insert(1, "replacement", 6);
        assert_eq!(cache.bytes, 10);
        cache.insert(4, "oversized", 11);
        assert_eq!(cache.get(&4), None);
        assert_eq!(cache.bytes, 10);
        cache.insert(1, "too large replacement", 11);
        assert_eq!(cache.get(&1), None);
        assert_eq!(cache.bytes, 4);
    }
}
