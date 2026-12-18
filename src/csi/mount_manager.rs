use crate::fuse::{MountOptions, backend::TarboxBackend, mount};
use crate::storage::{TenantOperations, TenantRepository};
use anyhow::{Context, Result};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use tokio::sync::Mutex;
use uuid::Uuid;

/// Handle for an active FUSE mount
pub struct MountHandle {
    pub tenant_id: Uuid,
    pub mount_path: PathBuf,
    read_only: bool,
    _session: fuser::BackgroundSession,
}

/// Manages FUSE mounts for CSI volumes
#[derive(Clone)]
pub struct MountManager<'a> {
    tenants: Arc<TenantOperations<'a>>,
    active_mounts: Arc<Mutex<HashMap<PathBuf, MountHandle>>>,
}

impl<'a> MountManager<'a> {
    pub fn new(tenants: Arc<TenantOperations<'a>>) -> Self {
        Self { tenants, active_mounts: Arc::new(Mutex::new(HashMap::new())) }
    }

    /// Mount a volume at the specified path
    ///
    /// Keep the session alive until the corresponding CSI unmount.
    pub async fn mount(
        &self,
        volume_id: &str,
        tenant_id: Uuid,
        target_path: PathBuf,
        read_only: bool,
    ) -> Result<()> {
        let mut mounts = self.active_mounts.lock().await;

        anyhow::ensure!(Uuid::parse_str(volume_id)? == tenant_id, "Volume tenant mismatch");
        let tenant = self.tenants.get_by_id(tenant_id).await?.context("Unknown volume tenant")?;
        anyhow::ensure!(tenant.quota_bytes.is_some(), "Not a CSI tenant");
        anyhow::ensure!(target_path.is_absolute(), "Absolute path required");
        if let Some(existing) = mounts.get(&target_path) {
            anyhow::ensure!(
                existing.tenant_id == tenant_id && existing.read_only == read_only,
                "Conflicting mount"
            );
            return Ok(());
        }
        tokio::fs::create_dir_all(&target_path).await?;
        let backend = TarboxBackend::new(Arc::new(self.tenants.pool().clone()), tenant_id).await?;
        let session = mount(
            Arc::new(backend),
            &target_path,
            MountOptions { read_only, ..Default::default() },
        )?;
        mounts.insert(
            target_path.clone(),
            MountHandle { tenant_id, mount_path: target_path, read_only, _session: session },
        );
        Ok(())
    }

    pub async fn unmount_path(&self, volume: &str, path: &std::path::Path) -> Result<()> {
        let mut mounts = self.active_mounts.lock().await;
        if let Some(handle) = mounts.get(path) {
            anyhow::ensure!(handle.tenant_id.to_string() == volume, "Volume mismatch");
            drop(mounts.remove(path));
            if path.exists() {
                tokio::fs::remove_dir(path).await?;
            }
        }
        Ok(())
    }

    pub async fn mounted_at(&self, volume: &str, path: &std::path::Path) -> Option<bool> {
        self.active_mounts
            .lock()
            .await
            .get(path)
            .filter(|h| h.tenant_id.to_string() == volume)
            .map(|h| h.read_only)
    }

    pub async fn is_mounted(&self, volume: &str) -> bool {
        self.active_mounts.lock().await.values().any(|h| h.tenant_id.to_string() == volume)
    }

    pub async fn cleanup_all(&self) {
        self.active_mounts.lock().await.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_mount_manager_creation() {
        let pool = sqlx::PgPool::connect_lazy("postgresql://test").unwrap();
        let manager = MountManager::new(Arc::new(TenantOperations::new(&pool)));
        assert!(!manager.is_mounted("test-volume").await);
    }
    #[tokio::test]
    async fn rejects_volume_tenant_mismatch_before_spawn() {
        let pool = sqlx::PgPool::connect_lazy("postgresql://test").unwrap();
        let manager = MountManager::new(Arc::new(TenantOperations::new(&pool)));
        assert!(
            manager
                .mount(&Uuid::new_v4().to_string(), Uuid::new_v4(), PathBuf::new(), false)
                .await
                .is_err()
        );
    }
}
