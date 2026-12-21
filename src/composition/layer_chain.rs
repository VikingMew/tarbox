use anyhow::{Result, anyhow, ensure};
use std::sync::Arc;
use uuid::Uuid;

use crate::storage::models::Layer;
use crate::storage::traits::{LayerRepository, MountEntryRepository};

/// Result of a snapshot operation
#[derive(Debug, Clone, serde::Serialize)]
pub struct SnapshotResult {
    pub mount_name: String,
    pub layer_id: Option<Uuid>,
    pub skipped: bool,
    pub reason: Option<String>,
}

/// Layer chain for a mount point
#[derive(Debug, Clone)]
pub struct LayerChain {
    pub mount_entry_id: Uuid,
    pub mount_name: String,
    pub layers: Vec<Layer>,
    pub working_layer: Layer,
}

/// Layer chain manager for mount-level operations
pub struct LayerChainManager {
    pub layer_repo: Arc<dyn LayerRepository>,
    pub mount_entry_repo: Arc<dyn MountEntryRepository>,
}

impl LayerChainManager {
    pub fn new(
        layer_repo: Arc<dyn LayerRepository>,
        mount_entry_repo: Arc<dyn MountEntryRepository>,
    ) -> Self {
        Self { layer_repo, mount_entry_repo }
    }

    /// Initialize layer chain for a new WorkingLayer mount
    ///
    /// Creates two layers:
    /// 1. Base layer (parent_layer_id = None, is_working = false)
    /// 2. Working layer (parent_layer_id = base.layer_id, is_working = true)
    pub async fn initialize_layer_chain(
        &self,
        tenant_id: Uuid,
        mount_entry_id: Uuid,
    ) -> Result<()> {
        let (_base_layer, _working_layer) =
            self.layer_repo.create_initial_layers(tenant_id, mount_entry_id).await?;

        Ok(())
    }

    /// Get the complete layer chain for a mount point
    pub async fn get_layer_chain(&self, mount_entry_id: Uuid) -> Result<LayerChain> {
        // Get mount entry
        let mount = self
            .mount_entry_repo
            .get_mount_entry(mount_entry_id)
            .await?
            .ok_or_else(|| anyhow!("Mount entry not found"))?;

        let rows = self.layer_repo.get_mount_layers(mount_entry_id).await?;
        let (layers, working_layer) =
            ancestry(rows, mount_entry_id, mount.tenant_id, mount.current_layer_id)?;
        Ok(LayerChain { mount_entry_id, mount_name: mount.name, layers, working_layer })
    }

    /// Snapshot a single mount point
    ///
    /// Converts the current working layer to a snapshot and creates a new working layer
    pub async fn snapshot(
        &self,
        tenant_id: Uuid,
        mount_name: &str,
        snapshot_name: &str,
        description: Option<String>,
    ) -> Result<Layer> {
        // Get mount entry
        let mount = self
            .mount_entry_repo
            .get_mount_entry_by_name(tenant_id, mount_name)
            .await?
            .ok_or_else(|| anyhow!("Mount '{}' not found", mount_name))?;

        ensure!(
            mount.tenant_id == tenant_id && mount.enabled && mount.current_layer_id.is_some(),
            "No active working layer"
        );
        ensure!(
            !snapshot_name.trim().is_empty() && snapshot_name.len() <= 255,
            "Invalid snapshot name"
        );

        // Create snapshot
        self.layer_repo.create_snapshot(mount.mount_entry_id, snapshot_name, description).await
    }

    /// Snapshot multiple mount points
    pub async fn snapshot_multiple(
        &self,
        tenant_id: Uuid,
        mount_names: &[String],
        snapshot_name: &str,
        skip_unchanged: bool,
    ) -> Result<Vec<SnapshotResult>> {
        self.layer_repo.batch_snapshot(tenant_id, mount_names, snapshot_name, skip_unchanged).await
    }

    /// Snapshot all WorkingLayer mounts for a tenant
    pub async fn snapshot_all(
        &self,
        tenant_id: Uuid,
        snapshot_name: &str,
        skip_unchanged: bool,
    ) -> Result<Vec<SnapshotResult>> {
        // Get all mounts for tenant
        let mounts = self.mount_entry_repo.list_mount_entries(tenant_id).await?;

        // Filter to WorkingLayer mounts
        let working_layer_mounts: Vec<String> = mounts
            .into_iter()
            .filter(|m| m.enabled && m.current_layer_id.is_some())
            .map(|m| m.name)
            .collect();

        if working_layer_mounts.is_empty() {
            return Ok(vec![]);
        }

        self.snapshot_multiple(tenant_id, &working_layer_mounts, snapshot_name, skip_unchanged)
            .await
    }

    /// Check if a mount point has uncommitted changes
    pub async fn has_changes(&self, mount_entry_id: Uuid) -> Result<bool> {
        // Get working layer
        let working_layer = self
            .layer_repo
            .get_working_layer(mount_entry_id)
            .await?
            .ok_or_else(|| anyhow!("Working layer not found"))?;

        // Check if working layer has any entries
        ensure!(
            working_layer.mount_entry_id == Some(mount_entry_id) && working_layer.is_working,
            "Invalid working layer"
        );
        Ok(working_layer.file_count > 0)
    }
}

// A restore can leave sibling branches. Timestamps alone cannot identify ancestry.
fn ancestry(
    rows: Vec<Layer>,
    mount: Uuid,
    tenant: Uuid,
    head: Option<Uuid>,
) -> Result<(Vec<Layer>, Layer)> {
    let head = head.ok_or_else(|| anyhow!("Missing head"))?;
    ensure!(rows.iter().filter(|l| l.is_working).count() == 1, "Expected one working layer");
    let mut by_id = std::collections::HashMap::new();
    for l in rows {
        ensure!(l.mount_entry_id == Some(mount) && l.tenant_id == tenant, "Foreign layer");
        ensure!(by_id.insert(l.layer_id, l).is_none(), "Duplicate layer");
    }
    let mut layers = Vec::new();
    let mut cursor = Some(head);
    while let Some(id) = cursor {
        let row = by_id.remove(&id).ok_or_else(|| anyhow!("Missing parent or cycle"))?;
        cursor = row.parent_layer_id;
        layers.push(row);
    }
    ensure!(
        layers.len() >= 2 && layers[0].is_working && !layers[0].is_readonly,
        "Invalid working head"
    );
    let working = layers[0].clone();
    layers.reverse();
    Ok((layers, working))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Timestamp;
    use crate::storage::models::LayerStatus;
    use crate::storage::models::mount_entry::{MountEntry, MountMode, MountSource};
    use crate::storage::traits::{MockLayerRepository, MockMountEntryRepository};
    use std::path::PathBuf;

    fn create_mock_layer(layer_id: Uuid, mount_entry_id: Uuid, is_working: bool) -> Layer {
        Layer {
            layer_id,
            tenant_id: Uuid::new_v4(),
            parent_layer_id: None,
            layer_name: "test".to_string(),
            description: None,
            file_count: 0,
            total_size: 0,
            status: LayerStatus::Active,
            is_readonly: false,
            tags: None,
            created_at: Timestamp::now(),
            created_by: "system".to_string(),
            mount_entry_id: Some(mount_entry_id),
            is_working,
        }
    }

    fn create_mock_mount(tenant_id: Uuid, name: &str, mount_id: Uuid) -> MountEntry {
        MountEntry {
            mount_entry_id: mount_id,
            tenant_id,
            name: name.to_string(),
            virtual_path: PathBuf::from(format!("/{}", name)),
            source: MountSource::WorkingLayer,
            mode: MountMode::ReadWrite,
            is_file: false,
            enabled: true,
            current_layer_id: Some(Uuid::new_v4()),
            metadata: None,
            created_at: Timestamp::now(),
            updated_at: Timestamp::now(),
        }
    }

    #[tokio::test]
    async fn test_initialize_layer_chain() {
        let tenant_id = Uuid::new_v4();
        let mount_id = Uuid::new_v4();

        let mut mock_layer_repo = MockLayerRepository::new();
        mock_layer_repo.expect_create_initial_layers().times(1).returning(move |_, _| {
            let base = create_mock_layer(Uuid::new_v4(), mount_id, false);
            let working = create_mock_layer(Uuid::new_v4(), mount_id, true);
            Ok((base, working))
        });

        let mock_mount_repo = MockMountEntryRepository::new();

        let manager = LayerChainManager::new(Arc::new(mock_layer_repo), Arc::new(mock_mount_repo));

        let result = manager.initialize_layer_chain(tenant_id, mount_id).await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_get_layer_chain() {
        let mount_name = "memory";
        let mut mock_layer_repo = MockLayerRepository::new();
        let (mount, layers) = fixture(2);
        let mount_id = mount.mount_entry_id;

        mock_layer_repo.expect_get_mount_layers().times(1).returning(move |_| Ok(layers.clone()));

        let mut mock_mount_repo = MockMountEntryRepository::new();
        mock_mount_repo
            .expect_get_mount_entry()
            .times(1)
            .returning(move |_| Ok(Some(mount.clone())));

        let manager = LayerChainManager::new(Arc::new(mock_layer_repo), Arc::new(mock_mount_repo));

        let result = manager.get_layer_chain(mount_id).await;
        assert!(result.is_ok());
        let chain = result.unwrap();
        assert_eq!(chain.mount_name, mount_name);
        assert_eq!(chain.layers.len(), 2);
        assert!(chain.working_layer.is_working);
    }

    #[tokio::test]
    async fn test_get_layer_chain_mount_not_found() {
        let mount_id = Uuid::new_v4();

        let mock_layer_repo = MockLayerRepository::new();
        let mut mock_mount_repo = MockMountEntryRepository::new();
        mock_mount_repo.expect_get_mount_entry().times(1).returning(|_| Ok(None));

        let manager = LayerChainManager::new(Arc::new(mock_layer_repo), Arc::new(mock_mount_repo));

        let result = manager.get_layer_chain(mount_id).await;
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("not found"));
    }

    #[tokio::test]
    async fn test_snapshot() {
        let tenant_id = Uuid::new_v4();
        let mount_id = Uuid::new_v4();
        let mount_name = "memory";

        let mut mock_layer_repo = MockLayerRepository::new();
        mock_layer_repo
            .expect_create_snapshot()
            .times(1)
            .returning(move |_, _, _| Ok(create_mock_layer(Uuid::new_v4(), mount_id, true)));

        let mut mock_mount_repo = MockMountEntryRepository::new();
        mock_mount_repo
            .expect_get_mount_entry_by_name()
            .times(1)
            .returning(move |_, _| Ok(Some(create_mock_mount(tenant_id, mount_name, mount_id))));

        let manager = LayerChainManager::new(Arc::new(mock_layer_repo), Arc::new(mock_mount_repo));

        let result = manager.snapshot(tenant_id, mount_name, "snap1", None).await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_snapshot_mount_not_found() {
        let tenant_id = Uuid::new_v4();

        let mock_layer_repo = MockLayerRepository::new();
        let mut mock_mount_repo = MockMountEntryRepository::new();
        mock_mount_repo.expect_get_mount_entry_by_name().times(1).returning(|_, _| Ok(None));

        let manager = LayerChainManager::new(Arc::new(mock_layer_repo), Arc::new(mock_mount_repo));

        let result = manager.snapshot(tenant_id, "nonexistent", "snap1", None).await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn test_has_changes_with_changes() {
        let mount_id = Uuid::new_v4();

        let mut mock_layer_repo = MockLayerRepository::new();
        mock_layer_repo.expect_get_working_layer().times(1).returning(move |_| {
            let mut layer = create_mock_layer(Uuid::new_v4(), mount_id, true);
            layer.file_count = 5;
            Ok(Some(layer))
        });

        let mock_mount_repo = MockMountEntryRepository::new();

        let manager = LayerChainManager::new(Arc::new(mock_layer_repo), Arc::new(mock_mount_repo));

        let result = manager.has_changes(mount_id).await;
        assert!(result.is_ok());
        assert!(result.unwrap());
    }

    #[tokio::test]
    async fn test_has_changes_no_changes() {
        let mount_id = Uuid::new_v4();

        let mut mock_layer_repo = MockLayerRepository::new();
        mock_layer_repo.expect_get_working_layer().times(1).returning(move |_| {
            let layer = create_mock_layer(Uuid::new_v4(), mount_id, true);
            Ok(Some(layer))
        });

        let mock_mount_repo = MockMountEntryRepository::new();

        let manager = LayerChainManager::new(Arc::new(mock_layer_repo), Arc::new(mock_mount_repo));

        let result = manager.has_changes(mount_id).await;
        assert!(result.is_ok());
        assert!(!result.unwrap());
    }

    fn fixture(n: usize) -> (MountEntry, Vec<Layer>) {
        let mut m = create_mock_mount(Uuid::new_v4(), "memory", Uuid::new_v4());
        let mut rows = vec![];
        let mut prev = None;
        for i in 0..n {
            let mut l = create_mock_layer(Uuid::new_v4(), m.mount_entry_id, i + 1 == n);
            l.tenant_id = m.tenant_id;
            l.parent_layer_id = prev;
            prev = Some(l.layer_id);
            rows.push(l);
        }
        m.current_layer_id = prev;
        (m, rows)
    }
    macro_rules! invalid_chain {
        ($test:ident,|$r:ident|$action:expr) => {
            #[test]
            fn $test() {
                let (m, mut $r) = fixture(3);
                $action;
                assert!(ancestry($r, m.mount_entry_id, m.tenant_id, m.current_layer_id).is_err());
            }
        };
    }
    invalid_chain!(empty, |r| r.clear());
    invalid_chain!(double_head, |r| r[1].is_working = true);
    invalid_chain!(missing_working, |r| r[2].is_working = false);
    invalid_chain!(wrong_tenant, |r| r[0].tenant_id = Uuid::new_v4());
    invalid_chain!(wrong_mount, |r| r[1].mount_entry_id = None);
    invalid_chain!(missing_parent, |r| r[2].parent_layer_id = Some(Uuid::new_v4()));
    invalid_chain!(cycle, |r| r[0].parent_layer_id = Some(r[1].layer_id));
    invalid_chain!(duplicate_id, |r| r.push(r[0].clone()));
    invalid_chain!(detached, |r| r[2].parent_layer_id = None);
    invalid_chain!(sealed_head, |r| r[2].is_readonly = true);
    #[test]
    fn ordered_history() {
        let (m, mut rows) = fixture(7);
        let base = rows[0].layer_id;
        rows.reverse();
        let (ordered, head) =
            ancestry(rows, m.mount_entry_id, m.tenant_id, m.current_layer_id).unwrap();
        assert_eq!(ordered.len(), 7);
        assert_eq!(ordered[0].layer_id, base);
        assert_eq!(Some(head.layer_id), m.current_layer_id);
    }
    #[test]
    fn restore_excludes_siblings() {
        let (m, mut rows) = fixture(4);
        rows[3].parent_layer_id = Some(rows[0].layer_id);
        assert_eq!(
            ancestry(rows, m.mount_entry_id, m.tenant_id, m.current_layer_id).unwrap().0.len(),
            2
        );
    }
    #[tokio::test]
    async fn inactive_snapshot() {
        let (mut m, _) = fixture(2);
        m.enabled = false;
        let t = m.tenant_id;
        let mut mounts = MockMountEntryRepository::new();
        mounts.expect_get_mount_entry_by_name().returning(move |_, _| Ok(Some(m.clone())));
        let service =
            LayerChainManager::new(Arc::new(MockLayerRepository::new()), Arc::new(mounts));
        assert!(service.snapshot(t, "memory", "v", None).await.is_err());
    }
    #[tokio::test]
    async fn snapshot_all_filters_inactive() {
        let (m, _) = fixture(2);
        let t = m.tenant_id;
        let mut disabled = m.clone();
        disabled.enabled = false;
        let mut mounts = MockMountEntryRepository::new();
        mounts
            .expect_list_mount_entries()
            .returning(move |_| Ok(vec![m.clone(), disabled.clone()]));
        let mut layers = MockLayerRepository::new();
        layers.expect_batch_snapshot().times(1).returning(move |tenant, names, name, skip| {
            assert_eq!(tenant, t);
            assert_eq!(names, ["memory"]);
            assert_eq!(name, "v");
            assert!(skip);
            Ok(vec![])
        });
        let service = LayerChainManager::new(Arc::new(layers), Arc::new(mounts));
        service.snapshot_all(t, "v", true).await.unwrap();
    }
}
