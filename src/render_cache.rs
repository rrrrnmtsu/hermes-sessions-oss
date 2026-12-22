//! In-memory cache of the wrapped rows of finished conversation cells, keyed
//! by a fingerprint of the cell's content and how it is drawn (width,
//! expanded, markdown). Markdown parsing and wrapping a long finished
//! transcript every frame is the main redraw cost; a cell whose content
//! changes gets a new key, so nothing is ever invalidated by hand. Running
//! or streaming cells are not cached. Nothing here touches the disk.
//!
//! Drawing takes `&App`, so the cache lives per thread rather than on the
//! app; tests on parallel threads each get their own.
use ratatui::text::Line;
use std::cell::RefCell;
use std::collections::HashMap;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::rc::Rc;

/// Entries kept before the cache starts over.
const MAX_ENTRIES: usize = 4096;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Key {
    pub content: u64,
    pub width: u16,
    pub expand: bool,
    pub markdown: bool,
}

#[derive(Default)]
struct Cache {
    rows: HashMap<Key, Rc<Vec<Line<'static>>>>,
    hits: u64,
    misses: u64,
}

thread_local! {
    static CACHE: RefCell<Cache> = RefCell::new(Cache::default());
}

/// Fingerprint of anything hashable (a cell's content fields).
pub fn fingerprint(value: &impl Hash) -> u64 {
    let mut h = DefaultHasher::new();
    value.hash(&mut h);
    h.finish()
}

/// The rows for `key`, built by `build` on a miss. Shared, not copied: a
/// frame only clones the few rows it actually shows.
pub fn rows(key: Key, build: impl FnOnce() -> Vec<Line<'static>>) -> Rc<Vec<Line<'static>>> {
    if let Some(hit) = CACHE.with_borrow_mut(|c| {
        let hit = c.rows.get(&key).cloned();
        if hit.is_some() {
            c.hits += 1;
        }
        hit
    }) {
        return hit;
    }
    let built = Rc::new(build());
    CACHE.with_borrow_mut(|c| {
        c.misses += 1;
        if c.rows.len() >= MAX_ENTRIES {
            c.rows.clear();
        }
        c.rows.insert(key, Rc::clone(&built));
    });
    built
}

/// (hits, misses) since the last [`reset`].
pub fn stats() -> (u64, u64) {
    CACHE.with_borrow(|c| (c.hits, c.misses))
}

/// Empties the cache and its counters.
pub fn reset() {
    CACHE.with_borrow_mut(|c| *c = Cache::default());
}
