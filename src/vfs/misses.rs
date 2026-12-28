//! Share negative host lookups for the immutable System tree within a spawn
//! family. Data, plugin resolution and catalog entries always take precedence.
use super::{CheckedChild, Leaf, checked_child_info};
use crate::shared::SharedMapping;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::Path;
use std::sync::atomic::{AtomicU32, Ordering};

const SLOT: usize = 256;
const COUNT: usize = 65536;
pub(super) struct Misses(SharedMapping);

impl Misses {
    pub(super) fn new() -> Option<Self> {
        SharedMapping::create(SLOT * COUNT).ok().map(Self)
    }
    pub(super) fn open(name: &str) -> Option<Self> {
        SharedMapping::open(name, SLOT * COUNT).ok().map(Self)
    }
    pub(super) fn name(&self) -> &str {
        self.0.name()
    }

    pub(super) fn check(&self, root: &Path, rel: &str) -> Result<Option<CheckedChild>, i32> {
        if rel.len() > SLOT - 4 || !(rel.starts_with("System/") || rel.starts_with("usr/lib/")) {
            return checked_child_info(root, rel).map(Some);
        }
        let mut hash = DefaultHasher::new();
        rel.hash(&mut hash);
        for i in 0..4 {
            let slot = (hash.finish() as usize).wrapping_add(i) % COUNT;
            // Page-aligned zero section, one writer per slot. A writer that
            // exits during publication loses just this slot. After release
            // the exact path bytes stay immutable until the session ends.
            let ptr = unsafe { self.0.page_ptr(0).add(slot * SLOT) };
            let len = unsafe { AtomicU32::from_ptr(ptr.cast()) };
            let bytes = unsafe { ptr.add(4) };
            match len.load(Ordering::Acquire) as usize {
                0 => {
                    let result = checked_child_info(root, rel)?;
                    if matches!(result.leaf, Leaf::Missing)
                        && len
                            .compare_exchange(0, u32::MAX, Ordering::Relaxed, Ordering::Relaxed)
                            .is_ok()
                    {
                        unsafe { std::ptr::copy_nonoverlapping(rel.as_ptr(), bytes, rel.len()) };
                        len.store(rel.len() as u32, Ordering::Release);
                    }
                    return Ok(Some(result));
                }
                n if n == rel.len()
                    && unsafe { std::slice::from_raw_parts(bytes, n) } == rel.as_bytes() =>
                {
                    return Ok(None);
                }
                _ => {}
            }
        }
        checked_child_info(root, rel).map(Some)
    }
}

#[test]
fn only_system_misses_are_shared_and_new_sessions_start_empty() {
    let root = tempfile::tempdir().unwrap();
    let parent = Misses::new().unwrap();
    let child = Misses::open(parent.name()).unwrap();
    for (path, cached) in [
        ("System/absent", true),
        ("usr/lib/libA", true),
        ("Users/new", false),
    ] {
        assert!(
            parent
                .check(root.path(), path)
                .unwrap()
                .unwrap()
                .existing()
                .is_none()
        );
        assert_eq!(child.check(root.path(), path).unwrap().is_none(), cached);
        let file = root.path().join(path);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, b"new").unwrap();
        let next = Misses::new().unwrap();
        assert!(
            next.check(root.path(), path)
                .unwrap()
                .unwrap()
                .existing()
                .is_some()
        );
        if !cached {
            assert!(
                child
                    .check(root.path(), path)
                    .unwrap()
                    .unwrap()
                    .existing()
                    .is_some()
            );
        }
    }
    assert!(child.check(root.path(), "System/../oops").is_err());
}
