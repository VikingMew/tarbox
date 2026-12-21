//! Text blocks are immutable. Metadata and paths are scoped by a tenant
//! generation obtained from PostgreSQL before each lookup.
use moka::sync::Cache;
use std::{
    sync::{Arc, LazyLock},
    time::Duration,
};
use uuid::Uuid;

pub type TextCache = Cache<(Uuid, Uuid), Arc<str>>;

pub fn text_cache() -> TextCache {
    Cache::builder()
        .max_capacity(32 * 1024 * 1024)
        .weigher(|_, line: &Arc<str>| {
            u32::try_from(line.len()).unwrap_or(u32::MAX).saturating_add(128)
        })
        .time_to_idle(Duration::from_secs(300))
        .build()
}
pub(crate) static TEXT: LazyLock<TextCache> = LazyLock::new(text_cache);

use crate::storage::Inode;
type PathKey = (Uuid, Uuid, String);
type InodeKey = (Uuid, Uuid, i64);

static PATHS: LazyLock<Cache<PathKey, i64>> = LazyLock::new(|| {
    Cache::builder()
        .max_capacity(8 * 1024 * 1024)
        .weigher(|key: &PathKey, _: &i64| key.2.len() as u32 + 128)
        .time_to_idle(Duration::from_secs(60))
        .build()
});
static INODES: LazyLock<Cache<InodeKey, Inode>> = LazyLock::new(|| {
    Cache::builder().max_capacity(16384).time_to_idle(Duration::from_secs(60)).build()
});

pub(crate) fn resolve(tenant: Uuid, generation: Uuid, path: &str) -> Option<Inode> {
    let id = PATHS.get(&(tenant, generation, path.to_owned()))?;
    INODES.get(&(tenant, generation, id))
}

pub(crate) fn remember(generation: Uuid, path: String, inode: &Inode) {
    INODES.insert((inode.tenant_id, generation, inode.inode_id), inode.clone());
    PATHS.insert((inode.tenant_id, generation, path), inode.inode_id);
}

pub(crate) fn flush() {
    TEXT.invalidate_all();
    PATHS.invalidate_all();
    INODES.invalidate_all();
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn isolate_and_flush() {
        let c = text_cache();
        let key = (Uuid::new_v4(), Uuid::new_v4());
        c.insert(key, "text".into());
        assert!(c.get(&(Uuid::new_v4(), key.1)).is_none());
        assert_eq!(c.get(&key).as_deref(), Some("text"));
        c.invalidate_all();
        assert!(c.get(&key).is_none());
    }
}
