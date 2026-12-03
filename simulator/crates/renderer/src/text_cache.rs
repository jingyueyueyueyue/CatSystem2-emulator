use std::{
    collections::HashMap,
    sync::Arc,
};

use super::{
    GlyphMask, StyledTextGlyph, StyledTextRun, TextEncoding, TextLayoutSettings, TextToken,
};

const GLYPH_BYTES: usize = 8 * 1024 * 1024;
const GLYPH_ENTRIES: usize = 2048;
const LAYOUT_BYTES: usize = 2 * 1024 * 1024;
const LAYOUT_ENTRIES: usize = 16;

type GlyphKey = (char, u32, bool, bool);

#[derive(Debug, Default)]
pub(super) struct GlyphCache {
    entries: HashMap<GlyphKey, GlyphEntry>,
    oldest: Option<GlyphKey>,
    newest: Option<GlyphKey>,
    bytes: usize,
}

#[derive(Debug)]
struct GlyphEntry {
    glyph: Arc<GlyphMask>,
    previous: Option<GlyphKey>,
    next: Option<GlyphKey>,
}

impl GlyphCache {
    pub(super) fn get(&mut self, key: GlyphKey) -> Option<&Arc<GlyphMask>> {
        let entry = self.entries.get(&key)?;
        let (previous, next) = (entry.previous, entry.next);
        if self.newest != Some(key) {
            if let Some(previous) = previous {
                self.entries.get_mut(&previous).unwrap().next = next;
            } else {
                self.oldest = next;
            }
            if let Some(next) = next {
                self.entries.get_mut(&next).unwrap().previous = previous;
            }
            if let Some(newest) = self.newest {
                self.entries.get_mut(&newest).unwrap().next = Some(key);
            }
            let entry = self.entries.get_mut(&key).unwrap();
            entry.previous = self.newest;
            entry.next = None;
            self.newest = Some(key);
        }
        Some(&self.entries.get(&key).unwrap().glyph)
    }

    pub(super) fn insert(&mut self, key: GlyphKey, glyph: Arc<GlyphMask>) -> Arc<GlyphMask> {
        self.insert_bounded(key, glyph, GLYPH_BYTES, GLYPH_ENTRIES)
    }

    fn insert_bounded(
        &mut self,
        key: GlyphKey,
        glyph: Arc<GlyphMask>,
        max_bytes: usize,
        max_entries: usize,
    ) -> Arc<GlyphMask> {
        if let Some(existing) = self.get(key) {
            return Arc::clone(existing);
        }
        let bytes = glyph_bytes(&glyph);
        if bytes > max_bytes || max_entries == 0 {
            return glyph;
        }
        while self.entries.len() >= max_entries || self.bytes + bytes > max_bytes {
            let removed = self.entries.remove(&self.oldest.unwrap()).unwrap();
            self.oldest = removed.next;
            if let Some(oldest) = self.oldest {
                self.entries.get_mut(&oldest).unwrap().previous = None;
            } else {
                self.newest = None;
            }
            self.bytes -= glyph_bytes(&removed.glyph);
        }
        if let Some(newest) = self.newest {
            self.entries.get_mut(&newest).unwrap().next = Some(key);
        } else {
            self.oldest = Some(key);
        }
        self.entries.insert(key, GlyphEntry {
            glyph: Arc::clone(&glyph), previous: self.newest, next: None,
        });
        self.newest = Some(key);
        self.bytes += bytes;
        glyph
    }
}

fn glyph_bytes(mask: &GlyphMask) -> usize {
    size_of::<GlyphMask>() + mask.alpha.capacity()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct LayoutKey { tokens: u64, visible: usize, encoding: TextEncoding, settings: u64 }
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct LayoutIdentity { allocation: usize, visible: usize, encoding: TextEncoding, settings: u64 }

#[derive(Debug, Default)]
pub(super) struct LayoutCache {
    entries: Vec<Option<LayoutEntry>>,
    free: Vec<usize>,
    by_value: HashMap<LayoutKey, Vec<usize>>,
    by_identity: HashMap<LayoutIdentity, Vec<usize>>,
    oldest: Option<usize>,
    newest: Option<usize>,
    count: usize,
    bytes: usize,
}

#[derive(Debug)]
struct LayoutEntry {
    tokens: Arc<Vec<TextToken>>,
    key: LayoutKey,
    identity: LayoutIdentity,
    settings: TextLayoutSettings,
    run: Arc<StyledTextRun>,
    previous: Option<usize>,
    next: Option<usize>,
    bytes: usize,
}

fn layout_hash(value: &(impl std::hash::Hash + ?Sized)) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hash = std::collections::hash_map::DefaultHasher::new();
    value.hash(&mut hash);
    hash.finish()
}

impl LayoutCache {
    fn identity(tokens: &Arc<Vec<TextToken>>, visible: usize, encoding: TextEncoding,
        settings: &TextLayoutSettings) -> LayoutIdentity {
        LayoutIdentity { allocation: Arc::as_ptr(tokens) as usize, visible, encoding, settings: layout_hash(settings) }
    }

    fn touch(&mut self, slot: usize) -> Arc<StyledTextRun> {
        let entry = self.entries[slot].as_ref().unwrap();
        let (previous, next, run) = (entry.previous, entry.next, Arc::clone(&entry.run));
        if self.newest == Some(slot) { return run; }
        if let Some(previous) = previous { self.entries[previous].as_mut().unwrap().next = next; }
        else { self.oldest = next; }
        if let Some(next) = next { self.entries[next].as_mut().unwrap().previous = previous; }
        if let Some(newest) = self.newest { self.entries[newest].as_mut().unwrap().next = Some(slot); }
        let entry = self.entries[slot].as_mut().unwrap();
        entry.previous = self.newest;
        entry.next = None;
        self.newest = Some(slot);
        run
    }

    pub(super) fn get(&mut self, tokens: &Arc<Vec<TextToken>>, visible_tokens: usize,
        encoding: TextEncoding, settings: &TextLayoutSettings) -> Option<Arc<StyledTextRun>> {
        if visible_tokens > tokens.len() { return None; }
        let identity = Self::identity(tokens, visible_tokens, encoding, settings);
        // Every identity key is backed by a retained Arc. An allocator cannot
        // recycle its address while the index still contains that key.
        if let Some(slot) = self.by_identity.get(&identity).and_then(|slots| slots.iter().copied().find(|&slot|
            self.entries[slot].as_ref().is_some_and(|entry| entry.settings == *settings))) {
            return Some(self.touch(slot));
        }
        // Equal values from an independent allocation preserve the old cache
        // contract. Hash only this cold allocation; ordinary shared hits above
        // do not scan tokens or walk unrelated layout entries.
        let key = LayoutKey { tokens: layout_hash(&tokens[..visible_tokens]), visible: visible_tokens,
            encoding, settings: identity.settings };
        let slot = self.by_value.get(&key)?.iter().copied().find(|&slot|
            self.entries[slot].as_ref().is_some_and(|entry| entry.settings == *settings
                && entry.tokens[..visible_tokens] == tokens[..visible_tokens]))?;
        Some(self.touch(slot))
    }

    fn evict_oldest(&mut self) {
        let slot = self.oldest.unwrap();
        let entry = self.entries[slot].take().unwrap();
        self.oldest = entry.next;
        if let Some(next) = entry.next { self.entries[next].as_mut().unwrap().previous = None; }
        else { self.newest = None; }
        let slots = self.by_value.get_mut(&entry.key).unwrap();
        slots.retain(|&value| value != slot);
        if slots.is_empty() { self.by_value.remove(&entry.key); }
        let slots = self.by_identity.get_mut(&entry.identity).unwrap();
        slots.retain(|&value| value != slot);
        if slots.is_empty() { self.by_identity.remove(&entry.identity); }
        self.free.push(slot);
        self.bytes -= entry.bytes;
        self.count -= 1;
    }

    pub(super) fn insert(&mut self, tokens: &Arc<Vec<TextToken>>, visible_tokens: usize,
        encoding: TextEncoding, settings: &TextLayoutSettings, run: Arc<StyledTextRun>) -> Arc<StyledTextRun> {
        if visible_tokens > tokens.len() { return run; }
        if let Some(existing) = self.get(tokens, visible_tokens, encoding, settings) { return existing; }
        let bytes = size_of::<LayoutEntry>() + 128
            + tokens.capacity().saturating_mul(size_of::<TextToken>())
            + size_of_val(settings.break_before.as_slice()) + size_of_val(settings.break_after.as_slice())
            + run.glyphs.capacity().saturating_mul(size_of::<StyledTextGlyph>());
        let bytes = run.glyphs().iter().fold(bytes, |total, glyph| total.saturating_add(glyph.glyph.alpha.capacity()));
        if bytes > LAYOUT_BYTES { return run; }
        while self.count >= LAYOUT_ENTRIES || self.bytes + bytes > LAYOUT_BYTES { self.evict_oldest(); }
        let identity = Self::identity(tokens, visible_tokens, encoding, settings);
        let key = LayoutKey { tokens: layout_hash(&tokens[..visible_tokens]), visible: visible_tokens,
            encoding, settings: identity.settings };
        let slot = self.free.pop().unwrap_or_else(|| { self.entries.push(None); self.entries.len() - 1 });
        self.entries[slot] = Some(LayoutEntry { tokens: Arc::clone(tokens), key, identity,
            settings: settings.clone(), run: Arc::clone(&run), previous: self.newest, next: None, bytes });
        if let Some(newest) = self.newest { self.entries[newest].as_mut().unwrap().next = Some(slot); }
        else { self.oldest = Some(slot); }
        self.newest = Some(slot);
        self.by_value.entry(key).or_default().push(slot);
        self.by_identity.entry(identity).or_default().push(slot);
        self.bytes += bytes;
        self.count += 1;
        run
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn byte_eviction_preserves_recent_glyphs_and_live_leases() {
        let mut cache = GlyphCache::default();
        let first = ('A', 10, false, false);
        let second = ('B', 10, false, false);
        let third = ('C', 10, false, false);
        let small = Arc::new(GlyphMask::from_alpha(2, 2, vec![73; 4]).unwrap());
        let large = Arc::new(GlyphMask::from_alpha(2, 4, vec![120; 8]).unwrap());
        let cap = glyph_bytes(&small) + glyph_bytes(&large);
        cache.insert_bounded(first, Arc::clone(&small), cap, 3);
        let leased = cache.insert_bounded(second, Arc::clone(&small), cap, 3);
        assert!(Arc::ptr_eq(cache.get(first).unwrap(), &small));
        cache.insert_bounded(third, Arc::clone(&large), cap, 3);
        assert!(cache.get(second).is_none());
        assert!(Arc::ptr_eq(cache.get(first).unwrap(), &small));
        assert!(Arc::ptr_eq(cache.get(third).unwrap(), &large));
        assert_eq!(leased.alpha(), &[73; 4]);
        assert_eq!(cache.bytes, cap);
    }

    #[test]
    fn lru_relinks_head_middle_tail_and_evicts_multiple_entries() {
        let mut cache = GlyphCache::default();
        let glyph = Arc::new(GlyphMask::from_alpha(2, 2, vec![73; 4]).unwrap());
        let keys = ['A', 'B', 'C', 'D', 'E'].map(|character| (character, 10, false, false));
        let unit = glyph_bytes(&glyph);
        for key in &keys[..3] { cache.insert_bounded(*key, glyph.clone(), unit * 3, 3); }
        cache.get(keys[0]); // B, C, A
        cache.get(keys[2]); // B, A, C
        cache.get(keys[2]); // newest is already in place
        cache.insert_bounded(keys[3], glyph.clone(), unit * 3, 3); // A, C, D
        assert!(cache.get(keys[1]).is_none());
        assert_eq!(cache.oldest, Some(keys[0]));
        let large = Arc::new(GlyphMask::from_alpha(2, 4, vec![88; 8]).unwrap());
        cache.insert_bounded(keys[4], large.clone(), glyph_bytes(&large), 3);
        assert_eq!(cache.entries.len(), 1);
        assert_eq!(cache.oldest, Some(keys[4]));
        assert_eq!(cache.newest, Some(keys[4]));
        assert_eq!(cache.bytes, glyph_bytes(&large));
        assert!(Arc::ptr_eq(cache.get(keys[4]).unwrap(), &large));
    }

    #[test]
    fn layout_index_lru_eviction_reuses_slots_without_stale_identities() {
        let mut cache = LayoutCache::default();
        let settings = TextLayoutSettings::default();
        let tokens: Vec<_> = (0..LAYOUT_ENTRIES + 2).map(|id|
            Arc::new(vec![TextToken::Control(id as u8)])).collect();
        let runs: Vec<_> = tokens.iter().map(|_| Arc::new(StyledTextRun::default())).collect();
        for id in 0..LAYOUT_ENTRIES {
            cache.insert(&tokens[id], 1, TextEncoding::Unicode, &settings, runs[id].clone());
        }
        cache.get(&tokens[0], 1, TextEncoding::Unicode, &settings);
        cache.get(&tokens[3], 1, TextEncoding::Unicode, &settings);
        for id in LAYOUT_ENTRIES..LAYOUT_ENTRIES + 2 {
            cache.insert(&tokens[id], 1, TextEncoding::Unicode, &settings, runs[id].clone());
        }
        assert_eq!(cache.count, LAYOUT_ENTRIES);
        assert_eq!(cache.entries.len(), LAYOUT_ENTRIES);
        assert!(cache.get(&tokens[1], 1, TextEncoding::Unicode, &settings).is_none());
        assert!(cache.get(&tokens[2], 1, TextEncoding::Unicode, &settings).is_none());
        assert!(Arc::ptr_eq(&cache.get(&tokens[0], 1, TextEncoding::Unicode, &settings).unwrap(), &runs[0]));
        let mut current = cache.oldest;
        let mut visited = Vec::new();
        while let Some(slot) = current {
            assert!(!visited.contains(&slot)); visited.push(slot);
            current = cache.entries[slot].as_ref().unwrap().next;
        }
        assert_eq!(visited.len(), cache.count);
        while cache.count != 0 { cache.evict_oldest(); }
        assert!(cache.by_value.is_empty() && cache.by_identity.is_empty());
        assert!(cache.oldest.is_none() && cache.newest.is_none());
        assert_eq!(cache.bytes, 0);
    }

    #[test]
    fn layout_hash_collision_requires_exact_tokens_and_settings() {
        let tokens = Arc::new(vec![TextToken::Control(1)]);
        let other = Arc::new(vec![TextToken::Control(2)]);
        let mut cache = LayoutCache::default();
        let settings = TextLayoutSettings::default();
        cache.insert(&tokens, 1, TextEncoding::Unicode, &settings, Arc::default());
        let collision = LayoutKey { tokens: layout_hash(other.as_slice()), visible: 1,
            encoding: TextEncoding::Unicode, settings: layout_hash(&settings) };
        cache.by_value.entry(collision).or_default().push(0);
        assert!(cache.get(&other, 1, TextEncoding::Unicode, &settings).is_none());
        assert!(cache.get(&tokens, 2, TextEncoding::Unicode, &settings).is_none());
    }

    #[test]
    fn layout_cache_shares_tokens_and_keeps_prefix_and_value_keys_distinct() {
        let tokens = Arc::new(vec![TextToken::Newline, TextToken::Continue, TextToken::Control(3)]);
        let equivalent = Arc::new(tokens.as_ref().clone());
        let mut cache = LayoutCache::default();
        let settings = TextLayoutSettings::default();
        let run = Arc::new(StyledTextRun::default());
        cache.insert(&tokens, 2, TextEncoding::Unicode, &settings, run.clone());
        assert!(Arc::ptr_eq(&cache.entries[0].as_ref().unwrap().tokens, &tokens));
        assert!(Arc::ptr_eq(&cache.get(&tokens, 2, TextEncoding::Unicode, &settings).unwrap(), &run));
        assert!(Arc::ptr_eq(&cache.get(&equivalent, 2, TextEncoding::Unicode, &settings).unwrap(), &run));
        assert!(cache.get(&tokens, 1, TextEncoding::Unicode, &settings).is_none());
        assert!(cache.get(&tokens, 3, TextEncoding::Unicode, &settings).is_none());
        assert!(cache.get(&tokens, 2, TextEncoding::Cp932, &settings).is_none());
        let different = Arc::new(vec![TextToken::Newline, TextToken::Control(7), TextToken::Control(3)]);
        assert!(cache.get(&different, 2, TextEncoding::Unicode, &settings).is_none());
        let moved = TextLayoutSettings { width: 100, ..settings.clone() };
        assert!(cache.get(&tokens, 2, TextEncoding::Unicode, &moved).is_none());
    }
}
