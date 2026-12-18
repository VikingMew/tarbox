use crate::storage::{Layer, LayerOperations};
use anyhow::{Context, Result};
use std::sync::Arc;
use uuid::Uuid;

/// Manages volume snapshots using Tarbox layers
#[derive(Clone)]
pub struct SnapshotManager<'a> {
    layer_ops: Arc<LayerOperations<'a>>,
}

impl<'a> SnapshotManager<'a> {
    pub fn new(layer_ops: Arc<LayerOperations<'a>>) -> Self {
        Self { layer_ops }
    }

    /// Create snapshot for a tenant
    ///
    /// Creates a new layer on top of current layer
    pub async fn create_snapshot(&self, tenant_id: Uuid, snapshot_name: &str) -> Result<Layer> {
        self.layer_ops.create_csi_snapshot(tenant_id, snapshot_name).await
    }

    pub async fn delete_snapshot(&self, tenant_id: Uuid, snapshot_id: Uuid) -> Result<()> {
        self.layer_ops.delete_csi_snapshot(tenant_id, snapshot_id).await
    }

    pub async fn delete_by_id(&self, id: Uuid) -> Result<()> {
        if let Some(layer) = self.layer_ops.csi_snapshots(None, Some(id)).await?.first() {
            self.delete_snapshot(layer.tenant_id, id).await?;
        }
        Ok(())
    }

    pub async fn list_snapshots(&self, tenant_id: Uuid) -> Result<Vec<Layer>> {
        self.layer_ops.csi_snapshots(Some(tenant_id), None).await
    }

    pub async fn filter(&self, tenant: Option<Uuid>, id: Option<Uuid>) -> Result<Vec<Layer>> {
        self.layer_ops.csi_snapshots(tenant, id).await
    }

    /// Snapshot data is materialized into a new tenant when cloning.
    /// Simply changing the active layer would expose unrelated live inodes.
    pub async fn restore_from_snapshot(&self, tenant_id: Uuid, snapshot_id: Uuid) -> Result<()> {
        self.get_snapshot(tenant_id, snapshot_id).await?.context("Snapshot not found")?;
        anyhow::bail!("In-place restore is unsupported. Create a volume from this snapshot.")
    }

    pub async fn get_snapshot(&self, tenant: Uuid, id: Uuid) -> Result<Option<Layer>> {
        Ok(self.layer_ops.csi_snapshots(Some(tenant), Some(id)).await?.pop())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Integration tests require database
    // These are basic unit tests for structure validation

    #[tokio::test]
    async fn test_snapshot_manager_creation() {
        let pool = sqlx::PgPool::connect_lazy("postgresql://test").unwrap();
        let layer_ops = Arc::new(LayerOperations::new(&pool));
        let _manager = SnapshotManager::new(layer_ops);
    }
}
