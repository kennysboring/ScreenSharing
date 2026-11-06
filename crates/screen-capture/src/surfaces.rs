//! One imported VA surface per PipeWire buffer.
//!
//! PipeWire hands out the same few buffers over and over (`add_buffer` once, then each frame
//! arrives in one of them), so each buffer's DMA-BUF is imported once and its surface reused
//! for every later frame in it. A buffer leaving the pool (`remove_buffer`) drops its surface;
//! a format change drops them all. Generic over the key (the `pw_buffer` address), the layout
//! (fd and DMA-BUF geometry) and the surface, so it is tested without VA or PipeWire.

use std::{collections::HashMap, hash::Hash};

pub struct SurfaceCache<K, L, S> {
    entries: HashMap<K, (L, S)>,
    hits: u64,
    misses: u64,
}

impl<K: Hash + Eq, L: PartialEq + Clone, S> Default for SurfaceCache<K, L, S> {
    fn default() -> Self {
        Self {
            entries: HashMap::new(),
            hits: 0,
            misses: 0,
        }
    }
}

impl<K: Hash + Eq, L: PartialEq + Clone, S> SurfaceCache<K, L, S> {
    pub fn new() -> Self {
        Self::default()
    }

    /// The surface of buffer `key`. Imported with `import` the first time the buffer is seen
    /// or when its layout changed (the old surface is dropped first); reused otherwise. A
    /// failed import leaves nothing cached for the buffer.
    pub fn get_or_import<E>(
        &mut self,
        key: K,
        layout: &L,
        import: impl FnOnce(&L) -> Result<S, E>,
    ) -> Result<&S, E> {
        let stale = self.entries.get(&key).is_some_and(|(l, _)| l != layout);
        if stale {
            self.entries.remove(&key);
        }
        let entry = match self.entries.entry(key) {
            std::collections::hash_map::Entry::Occupied(entry) => {
                self.hits += 1;
                entry.into_mut()
            }
            std::collections::hash_map::Entry::Vacant(entry) => {
                self.misses += 1;
                entry.insert((layout.clone(), import(layout)?))
            }
        };
        Ok(&entry.1)
    }

    /// The buffer left the pool (`remove_buffer`): drops its surface. Whether it had one.
    pub fn remove(&mut self, key: &K) -> bool {
        self.entries.remove(key).is_some()
    }

    /// The format changed: every surface is stale.
    pub fn clear(&mut self) {
        self.entries.clear();
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Frames whose buffer already had a surface.
    pub fn hits(&self) -> u64 {
        self.hits
    }

    /// Frames that needed an import (first frame of a buffer, changed layout), failed ones
    /// included. Stops growing once every buffer of the pool has been seen.
    pub fn misses(&self) -> u64 {
        self.misses
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{cell::RefCell, rc::Rc};

    /// fd and stride stand for the real DMA-BUF layout
    #[derive(Debug, Clone, PartialEq)]
    struct Layout {
        fd: i32,
        stride: u32,
    }

    /// A surface that records when it is dropped.
    struct Surface {
        id: u32,
        dropped: Rc<RefCell<Vec<u32>>>,
    }

    impl Drop for Surface {
        fn drop(&mut self) {
            self.dropped.borrow_mut().push(self.id);
        }
    }

    /// Counts imports and hands out surfaces with increasing ids.
    struct Importer {
        imports: u32,
        dropped: Rc<RefCell<Vec<u32>>>,
    }

    impl Importer {
        fn new() -> Self {
            Self {
                imports: 0,
                dropped: Rc::default(),
            }
        }

        fn import(&mut self, _: &Layout) -> Result<Surface, String> {
            self.imports += 1;
            Ok(Surface {
                id: self.imports,
                dropped: Rc::clone(&self.dropped),
            })
        }

        fn dropped(&self) -> Vec<u32> {
            self.dropped.borrow().clone()
        }
    }

    fn layout(fd: i32) -> Layout {
        Layout { fd, stride: 7680 }
    }

    #[test]
    fn test_each_buffer_is_imported_once_and_then_reused() {
        let mut cache = SurfaceCache::new();
        let mut importer = Importer::new();
        // Three buffers in the pool, frames cycling through them
        for frame in 0..30usize {
            let key = 0x1000 + frame % 3;
            let id = cache
                .get_or_import(key, &layout(key as i32), |l| importer.import(l))
                .unwrap()
                .id;
            assert_eq!(id as usize, frame % 3 + 1, "frame {frame}");
        }
        assert_eq!(importer.imports, 3);
        assert_eq!((cache.hits(), cache.misses()), (27, 3));
        assert_eq!(cache.len(), 3);
        assert!(importer.dropped().is_empty());
    }

    #[test]
    fn test_changed_layout_reimports_and_drops_the_old_surface() {
        let mut cache = SurfaceCache::new();
        let mut importer = Importer::new();
        cache
            .get_or_import(1usize, &layout(10), |l| importer.import(l))
            .unwrap();
        let wider = Layout {
            fd: 10,
            stride: 8192,
        };
        let id = cache
            .get_or_import(1, &wider, |l| importer.import(l))
            .unwrap()
            .id;
        assert_eq!(id, 2);
        assert_eq!(importer.dropped(), [1]);
        assert_eq!(cache.len(), 1);
        assert_eq!((cache.hits(), cache.misses()), (0, 2));
    }

    #[test]
    fn test_remove_drops_only_that_buffer() {
        let mut cache = SurfaceCache::new();
        let mut importer = Importer::new();
        for key in [1usize, 2] {
            cache
                .get_or_import(key, &layout(key as i32), |l| importer.import(l))
                .unwrap();
        }
        assert!(cache.remove(&1));
        assert!(!cache.remove(&1), "already gone");
        assert_eq!(importer.dropped(), [1]);

        // A buffer that comes back (same address after a new add_buffer) is imported again
        let id = cache
            .get_or_import(1, &layout(1), |l| importer.import(l))
            .unwrap()
            .id;
        assert_eq!(id, 3);
    }

    #[test]
    fn test_clear_drops_everything() {
        let mut cache = SurfaceCache::new();
        let mut importer = Importer::new();
        for key in [1usize, 2, 3] {
            cache
                .get_or_import(key, &layout(key as i32), |l| importer.import(l))
                .unwrap();
        }
        cache.clear();
        assert!(cache.is_empty());
        let mut dropped = importer.dropped();
        dropped.sort();
        assert_eq!(dropped, [1, 2, 3]);
    }

    #[test]
    fn test_failed_import_caches_nothing_and_is_retried() {
        let mut cache: SurfaceCache<usize, Layout, Surface> = SurfaceCache::new();
        let failed = cache.get_or_import(1, &layout(1), |_| Err("vaCreateSurfaces failed"));
        assert_eq!(failed.err(), Some("vaCreateSurfaces failed"));
        assert!(cache.is_empty());
        assert_eq!(cache.misses(), 1, "a failed import still counts as a miss");

        let mut importer = Importer::new();
        assert!(
            cache
                .get_or_import(1, &layout(1), |l| importer.import(l))
                .is_ok()
        );
        assert_eq!(importer.imports, 1);
    }

    #[test]
    fn test_failed_reimport_after_a_layout_change_leaves_no_stale_surface() {
        let mut cache = SurfaceCache::new();
        let mut importer = Importer::new();
        cache
            .get_or_import(1usize, &layout(1), |l| importer.import(l))
            .unwrap();
        let changed = layout(99);
        assert!(cache.get_or_import(1, &changed, |_| Err(())).is_err());
        assert!(
            cache.is_empty(),
            "the old surface must not survive for the new layout"
        );
        assert_eq!(importer.dropped(), [1]);
    }
}
