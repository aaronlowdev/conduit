use std::collections::HashMap;
use std::hash::Hash;

/// MultiMap is a hash map that can index an item by two keys
/// For example, after an item with key (a, b) is insert, `map.get1(a)` and
/// `map.get2(b)` both returns the item. Likewise the `remove1` and `remove2`.
pub struct MultiMap<K1, K2, V> {
    // k1 -> (k2, value)
    map1: HashMap<K1, (K2, V)>,
    // k2 -> k1
    map2: HashMap<K2, K1>,
}

impl<K1, K2, V> MultiMap<K1, K2, V> {
    pub fn new() -> Self {
        MultiMap {
            map1: HashMap::new(),
            map2: HashMap::new(),
        }
    }
}

#[allow(dead_code)]
impl<K1, K2, V> MultiMap<K1, K2, V>
where
    K1: Hash + Eq + Clone,
    K2: Hash + Eq + Clone,
{
    pub fn insert(&mut self, k1: K1, k2: K2, v: V) -> Result<(), (K1, K2, V)> {
        if self.map1.contains_key(&k1) || self.map2.contains_key(&k2) {
            return Err((k1, k2, v));
        }
        self.map2.insert(k2.clone(), k1.clone());
        self.map1.insert(k1, (k2, v));
        Ok(())
    }

    pub fn get1(&self, k1: &K1) -> Option<&V> {
        self.map1.get(k1).map(|(_, v)| v)
    }

    pub fn get1_mut(&mut self, k1: &K1) -> Option<&mut V> {
        self.map1.get_mut(k1).map(|(_, v)| v)
    }

    pub fn get2(&self, k2: &K2) -> Option<&V> {
        let k1 = self.map2.get(k2)?;
        self.map1.get(k1).map(|(_, v)| v)
    }

    pub fn get_mut2(&mut self, k2: &K2) -> Option<&mut V> {
        let k1 = self.map2.get(k2)?;
        self.map1.get_mut(k1).map(|(_, v)| v)
    }

    pub fn remove1(&mut self, k1: &K1) -> Option<V> {
        let (k2, v) = self.map1.remove(k1)?;
        self.map2.remove(&k2);
        Some(v)
    }

    pub fn remove2(&mut self, k2: &K2) -> Option<V> {
        let k1 = self.map2.remove(k2)?;
        self.map1.remove(&k1).map(|(_, v)| v)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_multi_map() {
        let mut m: MultiMap<u32, &str, String> = MultiMap::new();
        assert!(m.insert(1, "a", "one".into()).is_ok());
        assert!(m.insert(2, "b", "two".into()).is_ok());

        // Either key being taken rejects the insertion
        assert!(m.insert(1, "c", "x".into()).is_err());
        assert!(m.insert(3, "a", "x".into()).is_err());

        assert_eq!(m.get1(&1).map(String::as_str), Some("one"));
        assert_eq!(m.get2(&"b").map(String::as_str), Some("two"));
        assert!(m.get1(&3).is_none());
        assert!(m.get2(&"c").is_none());

        m.get1_mut(&1).unwrap().push('!');
        m.get_mut2(&"b").unwrap().push('?');
        assert_eq!(m.get2(&"a").map(String::as_str), Some("one!"));
        assert_eq!(m.get1(&2).map(String::as_str), Some("two?"));

        assert_eq!(m.remove1(&1).as_deref(), Some("one!"));
        assert!(m.get2(&"a").is_none());
        assert_eq!(m.remove2(&"b").as_deref(), Some("two?"));
        assert!(m.get1(&2).is_none());
        assert!(m.remove1(&1).is_none());

        // Keys can be reused after removal
        assert!(m.insert(1, "a", "again".into()).is_ok());
    }
}
