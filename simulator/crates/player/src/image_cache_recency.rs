//! Bounded, indexed image-cache recency. Cache hits relink one node rather
//! than scanning every key; slots are reused after eviction.
use std::collections::{HashMap, VecDeque};

#[derive(Default)]
pub(super) struct ImageCacheRecency {
    positions: HashMap<String, usize>,
    nodes: Vec<Node>,
    free: Vec<usize>,
    newest: Option<usize>,
    oldest: Option<usize>,
}

struct Node {
    key: String,
    newer: Option<usize>,
    older: Option<usize>,
}

impl ImageCacheRecency {
    pub(super) fn touch(&mut self, key: &str) {
        let index = if let Some(&index) = self.positions.get(key) {
            if self.newest == Some(index) { return; }
            self.detach(index);
            index
        } else {
            let node = Node { key: key.to_owned(), newer: None, older: None };
            let index = if let Some(index) = self.free.pop() {
                self.nodes[index] = node;
                index
            } else {
                self.nodes.push(node);
                self.nodes.len() - 1
            };
            self.positions.insert(key.to_owned(), index);
            index
        };
        self.nodes[index].newer = None;
        self.nodes[index].older = self.newest;
        if let Some(newest) = self.newest {
            self.nodes[newest].newer = Some(index);
        } else {
            self.oldest = Some(index);
        }
        self.newest = Some(index);
    }

    pub(super) fn pop_oldest(&mut self) -> Option<String> {
        let index = self.oldest?;
        self.detach(index);
        let key = std::mem::take(&mut self.nodes[index].key);
        self.positions.remove(&key);
        self.free.push(index);
        Some(key)
    }

    fn detach(&mut self, index: usize) {
        let Node { newer, older, .. } = self.nodes[index];
        if let Some(newer) = newer {
            self.nodes[newer].older = older;
        } else {
            self.newest = older;
        }
        if let Some(older) = older {
            self.nodes[older].newer = newer;
        } else {
            self.oldest = newer;
        }
    }

    pub(super) fn snapshot(&self) -> VecDeque<String> {
        let mut result = VecDeque::with_capacity(self.positions.len());
        let mut index = self.newest;
        while let Some(current) = index {
            let node = &self.nodes[current];
            result.push_back(node.key.clone());
            index = node.older;
        }
        result
    }
}

impl From<VecDeque<String>> for ImageCacheRecency {
    fn from(keys: VecDeque<String>) -> Self {
        let mut recency = Self::default();
        for key in keys.into_iter().rev() { recency.touch(&key); }
        recency
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_deque_reference_through_refresh_eviction_and_restore() {
        let mut actual = ImageCacheRecency::default();
        let mut expected = VecDeque::new();
        let mut random = 0x1234_5678u32;
        for step in 0..10_000 {
            random = random.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            if random & 7 == 0 {
                assert_eq!(actual.pop_oldest(), expected.pop_back());
            } else {
                let key = format!("image/{}.hg3:0", (random >> 8) % 64);
                expected.retain(|candidate| candidate != &key);
                expected.push_front(key.clone());
                actual.touch(&key);
            }
            assert_eq!(actual.snapshot(), expected);
            if step % 127 == 0 { actual = actual.snapshot().into(); }
        }
        while !expected.is_empty() {
            assert_eq!(actual.pop_oldest(), expected.pop_back());
        }
        assert_eq!(actual.pop_oldest(), None);
    }

    #[test]
    fn evicted_slots_are_reused_without_growing_metadata() {
        let mut recency = ImageCacheRecency::default();
        for step in 0..10_000 {
            recency.touch(&format!("image/{step}.hg3:0"));
            assert_eq!(recency.nodes.len(), 1);
            assert!(recency.pop_oldest().is_some());
        }
        assert!(recency.positions.is_empty());
        assert_eq!(recency.free.len(), 1);
    }
}
