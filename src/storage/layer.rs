use anyhow::Result;
use async_trait::async_trait;
use sqlx::PgPool;
use uuid::Uuid;

use crate::types::{LayerId, TenantId};

use super::models::{CreateLayerEntryInput, CreateLayerInput, Layer, LayerEntry, LayerStatus};
use super::traits::LayerRepository;

pub struct LayerOperations<'a> {
    pool: &'a PgPool,
}

impl<'a> LayerOperations<'a> {
    pub async fn create_csi_snapshot(&self, tenant: Uuid, name: &str) -> Result<Layer> {
        let mut tx = self.pool.begin().await?;
        let layer = Self::capture(&mut tx, tenant, name).await?;
        tx.commit().await?;
        Ok(layer)
    }

    pub(crate) async fn capture(
        conn: &mut sqlx::PgConnection,
        tenant: Uuid,
        name: &str,
    ) -> Result<Layer> {
        // Wait for any quota-guarded writer before capturing its contents.
        sqlx::query("SELECT tenant_id FROM tenants WHERE tenant_id=$1 AND quota_bytes IS NOT NULL FOR NO KEY UPDATE")
            .bind(tenant).fetch_one(&mut *conn).await?;
        // Snapshot size is the logical file size at creation, not a layer delta.
        Ok(sqlx::query_as("INSERT INTO layers (tenant_id,parent_layer_id,layer_name,description,created_by,is_readonly,snapshot_bytes)
          SELECT c.tenant_id,c.current_layer_id,$2,'Snapshot: ' || $2,'csi-driver',true,
            (SELECT COALESCE(sum(size),0)::bigint FROM inodes WHERE tenant_id=$1 AND inode_type='file')
          FROM tenant_current_layer c JOIN layers l ON l.tenant_id=c.tenant_id AND l.layer_id=c.current_layer_id
          WHERE c.tenant_id=$1 AND l.mount_entry_id IS NULL
          ON CONFLICT (tenant_id,layer_name) DO UPDATE SET layer_name=EXCLUDED.layer_name WHERE layers.snapshot_bytes IS NOT NULL
          RETURNING layer_id,tenant_id,parent_layer_id,layer_name,description,file_count,snapshot_bytes AS total_size,status,is_readonly,tags,created_at,created_by,mount_entry_id,is_working")
          .bind(tenant).bind(name).fetch_one(conn).await?)
    }

    pub async fn csi_snapshots(
        &self,
        tenant: Option<Uuid>,
        id: Option<Uuid>,
    ) -> Result<Vec<Layer>> {
        Ok(sqlx::query_as("SELECT layer_id,tenant_id,parent_layer_id,layer_name,description,file_count,snapshot_bytes AS total_size,status,is_readonly,tags,created_at,created_by,mount_entry_id,is_working FROM layers
        WHERE snapshot_bytes IS NOT NULL AND ($1::uuid IS NULL OR tenant_id=$1) AND ($2::uuid IS NULL OR layer_id=$2) ORDER BY created_at,layer_id")
        .bind(tenant).bind(id).fetch_all(self.pool).await?)
    }

    pub async fn delete_csi_snapshot(&self, tenant: Uuid, id: Uuid) -> Result<()> {
        sqlx::query(
            "DELETE FROM layers WHERE tenant_id=$1 AND layer_id=$2 AND snapshot_bytes IS NOT NULL",
        )
        .bind(tenant)
        .bind(id)
        .execute(self.pool)
        .await?;
        Ok(())
    }

    pub fn new(pool: &'a PgPool) -> Self {
        Self { pool }
    }
    async fn insert_layer(
        executor: impl sqlx::PgExecutor<'_>,
        input: CreateLayerInput,
    ) -> Result<Layer> {
        let layer_id = Uuid::new_v4();

        let layer = sqlx::query_as::<_, Layer>(
            r#"
            INSERT INTO layers (
                layer_id, tenant_id, parent_layer_id, layer_name, description,
                status, is_readonly, tags, created_by, mount_entry_id, is_working
            )
            VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11)
            RETURNING layer_id, tenant_id, parent_layer_id, layer_name, description,
                      file_count, total_size, status, is_readonly, tags,
                      created_at, created_by, mount_entry_id, is_working
            "#,
        )
        .bind(layer_id)
        .bind(input.tenant_id)
        .bind(input.parent_layer_id)
        .bind(&input.layer_name)
        .bind(&input.description)
        .bind(LayerStatus::Active)
        .bind(false) // is_readonly
        .bind(&input.tags)
        .bind(&input.created_by)
        .bind(input.mount_entry_id)
        .bind(input.is_working)
        .fetch_one(executor)
        .await?;

        tracing::info!(
            layer_id = %layer_id,
            tenant_id = %input.tenant_id,
            layer_name = %input.layer_name,
            "Created new layer"
        );

        Ok(layer)
    }
}

#[async_trait]
impl<'a> LayerRepository for LayerOperations<'a> {
    async fn create(&self, input: CreateLayerInput) -> Result<Layer> {
        anyhow::ensure!(
            input.mount_entry_id.is_none() && !input.is_working,
            "Use the mount chain API for mount layers"
        );
        Self::insert_layer(self.pool, input).await
    }

    async fn get(&self, tenant_id: TenantId, layer_id: LayerId) -> Result<Option<Layer>> {
        let layer = sqlx::query_as::<_, Layer>(
            r#"
            SELECT layer_id, tenant_id, parent_layer_id, layer_name, description,
                   file_count, total_size, status, is_readonly, tags,
                   created_at, created_by, mount_entry_id, is_working
            FROM layers
            WHERE tenant_id = $1 AND layer_id = $2
            "#,
        )
        .bind(tenant_id)
        .bind(layer_id)
        .fetch_optional(self.pool)
        .await?;

        Ok(layer)
    }

    async fn list(&self, tenant_id: TenantId) -> Result<Vec<Layer>> {
        let layers = sqlx::query_as::<_, Layer>(
            r#"
            SELECT layer_id, tenant_id, parent_layer_id, layer_name, description,
                   file_count, total_size, status, is_readonly, tags,
                   created_at, created_by, mount_entry_id, is_working
            FROM layers
            WHERE tenant_id = $1
            ORDER BY created_at DESC
            "#,
        )
        .bind(tenant_id)
        .fetch_all(self.pool)
        .await?;

        Ok(layers)
    }

    async fn get_layer_chain(&self, tenant_id: TenantId, layer_id: LayerId) -> Result<Vec<Layer>> {
        let layers = sqlx::query_as::<_, Layer>(
            r#"
            WITH RECURSIVE layer_chain AS (
                SELECT layer_id, tenant_id, parent_layer_id, layer_name, description,
                       file_count, total_size, status, is_readonly, tags,
                       created_at, created_by, mount_entry_id, is_working, 0 as depth
                FROM layers
                WHERE layer_id = $2 AND tenant_id = $1

                UNION ALL

                SELECT l.layer_id, l.tenant_id, l.parent_layer_id, l.layer_name, l.description,
                       l.file_count, l.total_size, l.status, l.is_readonly, l.tags,
                       l.created_at, l.created_by, l.mount_entry_id, l.is_working, lc.depth + 1
                FROM layers l
                INNER JOIN layer_chain lc ON l.layer_id = lc.parent_layer_id
                WHERE l.tenant_id = $1
            )
            SELECT layer_id, tenant_id, parent_layer_id, layer_name, description,
                   file_count, total_size, status, is_readonly, tags,
                   created_at, created_by, mount_entry_id, is_working
            FROM layer_chain
            ORDER BY depth
            "#,
        )
        .bind(tenant_id)
        .bind(layer_id)
        .fetch_all(self.pool)
        .await?;

        Ok(layers)
    }

    async fn delete(&self, tenant_id: TenantId, layer_id: LayerId) -> Result<bool> {
        let result = sqlx::query(
            r#"
            DELETE FROM layers
            WHERE tenant_id = $1 AND layer_id = $2
            "#,
        )
        .bind(tenant_id)
        .bind(layer_id)
        .execute(self.pool)
        .await?;

        let deleted = result.rows_affected() > 0;

        if deleted {
            tracing::info!(
                layer_id = %layer_id,
                tenant_id = %tenant_id,
                "Deleted layer"
            );
        }

        Ok(deleted)
    }

    async fn add_entry(&self, input: CreateLayerEntryInput) -> Result<LayerEntry> {
        let entry_id = Uuid::new_v4();

        let entry = sqlx::query_as::<_, LayerEntry>(
            r#"
            INSERT INTO layer_entries (
                entry_id, layer_id, tenant_id, inode_id, path,
                change_type, size_delta, text_changes
            )
            VALUES ($1, $2, $3, $4, $5, $6, $7, $8)
            ON CONFLICT (layer_id, path)
            DO UPDATE SET
                change_type = EXCLUDED.change_type,
                size_delta = EXCLUDED.size_delta,
                text_changes = EXCLUDED.text_changes,
                created_at = CURRENT_TIMESTAMP
            RETURNING entry_id, layer_id, tenant_id, inode_id, path,
                      change_type, size_delta, text_changes, created_at
            "#,
        )
        .bind(entry_id)
        .bind(input.layer_id)
        .bind(input.tenant_id)
        .bind(input.inode_id)
        .bind(&input.path)
        .bind(input.change_type)
        .bind(input.size_delta)
        .bind(&input.text_changes)
        .fetch_one(self.pool)
        .await?;

        tracing::debug!(
            entry_id = %entry_id,
            layer_id = %input.layer_id,
            path = %input.path,
            "Added/updated layer entry"
        );

        Ok(entry)
    }

    async fn list_entries(
        &self,
        tenant_id: TenantId,
        layer_id: LayerId,
    ) -> Result<Vec<LayerEntry>> {
        let entries = sqlx::query_as::<_, LayerEntry>(
            r#"
            SELECT entry_id, layer_id, tenant_id, inode_id, path,
                   change_type, size_delta, text_changes, created_at
            FROM layer_entries
            WHERE tenant_id = $1 AND layer_id = $2
            ORDER BY created_at
            "#,
        )
        .bind(tenant_id)
        .bind(layer_id)
        .fetch_all(self.pool)
        .await?;

        Ok(entries)
    }

    async fn get_current_layer(&self, tenant_id: TenantId) -> Result<Option<LayerId>> {
        let layer_id = sqlx::query_as::<_, (LayerId,)>(
            r#"
            SELECT current_layer_id
            FROM tenant_current_layer
            WHERE tenant_id = $1
            "#,
        )
        .bind(tenant_id)
        .fetch_optional(self.pool)
        .await?
        .map(|row| row.0);

        Ok(layer_id)
    }

    async fn set_current_layer(&self, tenant_id: TenantId, layer_id: LayerId) -> Result<()> {
        sqlx::query(
            r#"
            INSERT INTO tenant_current_layer (tenant_id, current_layer_id)
            VALUES ($1, $2)
            ON CONFLICT (tenant_id)
            DO UPDATE SET current_layer_id = $2, updated_at = CURRENT_TIMESTAMP
            "#,
        )
        .bind(tenant_id)
        .bind(layer_id)
        .execute(self.pool)
        .await?;

        tracing::info!(
            tenant_id = %tenant_id,
            layer_id = %layer_id,
            "Set current layer for tenant"
        );

        Ok(())
    }

    // Mount-level layer chains (Task 21)

    #[cfg(feature = "experimental-composition")]
    async fn create_initial_layers(
        &self,
        tenant_id: Uuid,
        mount_entry_id: Uuid,
    ) -> Result<(Layer, Layer)> {
        let mut tx = self.pool.begin().await?;
        sqlx::query_scalar::<_,Uuid>("SELECT mount_entry_id FROM mount_entries WHERE tenant_id=$1 AND mount_entry_id=$2 AND source_type='working_layer' AND current_layer_id IS NULL FOR UPDATE")
            .bind(tenant_id).bind(mount_entry_id).fetch_one(&mut *tx).await?;
        // Create base layer
        let base_layer = Self::insert_layer(
            &mut *tx,
            CreateLayerInput {
                tenant_id,
                parent_layer_id: None,
                layer_name: format!("base-{}", mount_entry_id),
                description: Some("Initial base layer".to_string()),
                tags: None,
                created_by: "system".to_string(),
                mount_entry_id: Some(mount_entry_id),
                is_working: false,
            },
        )
        .await?;

        // Create working layer
        let working_layer = Self::insert_layer(
            &mut *tx,
            CreateLayerInput {
                tenant_id,
                parent_layer_id: Some(base_layer.layer_id),
                layer_name: format!("working-{}", mount_entry_id),
                description: Some("Working layer".to_string()),
                tags: None,
                created_by: "system".to_string(),
                mount_entry_id: Some(mount_entry_id),
                is_working: true,
            },
        )
        .await?;

        sqlx::query("UPDATE mount_entries SET current_layer_id=$1 WHERE tenant_id=$2 AND mount_entry_id=$3 RETURNING mount_entry_id")
            .bind(working_layer.layer_id).bind(working_layer.tenant_id).bind(mount_entry_id).fetch_one(&mut *tx).await?;
        tx.commit().await?;
        tracing::info!(
            mount_entry_id = %mount_entry_id,
            base_layer_id = %base_layer.layer_id,
            working_layer_id = %working_layer.layer_id,
            "Created initial layer chain for mount"
        );

        Ok((base_layer, working_layer))
    }

    #[cfg(feature = "experimental-composition")]
    async fn get_mount_layers(&self, mount_entry_id: Uuid) -> Result<Vec<Layer>> {
        let layers = sqlx::query_as::<_, Layer>(
            r#"
            SELECT layer_id, tenant_id, parent_layer_id, layer_name, description,
                   file_count, total_size, status, is_readonly, tags,
                   created_at, created_by, mount_entry_id, is_working
            FROM layers
            WHERE mount_entry_id = $1
            ORDER BY created_at
            "#,
        )
        .bind(mount_entry_id)
        .fetch_all(self.pool)
        .await?;

        Ok(layers)
    }

    #[cfg(feature = "experimental-composition")]
    async fn get_working_layer(&self, mount_entry_id: Uuid) -> Result<Option<Layer>> {
        let layer = sqlx::query_as::<_, Layer>(
            r#"
            SELECT layer_id, tenant_id, parent_layer_id, layer_name, description,
                   file_count, total_size, status, is_readonly, tags,
                   created_at, created_by, mount_entry_id, is_working
            FROM layers
            WHERE mount_entry_id = $1 AND is_working = true
            "#,
        )
        .bind(mount_entry_id)
        .fetch_optional(self.pool)
        .await?;

        Ok(layer)
    }

    #[cfg(feature = "experimental-composition")]
    async fn create_snapshot(
        &self,
        mount_entry_id: Uuid,
        name: &str,
        description: Option<String>,
    ) -> Result<Layer> {
        // Get current working layer
        let working_layer = self
            .get_working_layer(mount_entry_id)
            .await?
            .ok_or_else(|| anyhow::anyhow!("Working layer not found for mount"))?;

        let mut tx = self.pool.begin().await?;
        // Set working layer to snapshot (is_working = false)
        sqlx::query(
            r#"
            UPDATE layers
            SET is_working = false, is_readonly=true,
                layer_name = $2,
                description = $3
            WHERE layer_id = $1 AND tenant_id=$4 AND mount_entry_id=$5 AND is_working RETURNING layer_id
            "#,
        )
        .bind(working_layer.layer_id)
        .bind(name)
        .bind(description.as_deref()).bind(working_layer.tenant_id).bind(mount_entry_id)
        .fetch_one(&mut *tx)
        .await?;

        // Create new working layer
        let new_working_layer = Self::insert_layer(
            &mut *tx,
            CreateLayerInput {
                tenant_id: working_layer.tenant_id,
                parent_layer_id: Some(working_layer.layer_id),
                layer_name: format!("working-{}", mount_entry_id),
                description: Some("Working layer".to_string()),
                tags: None,
                created_by: "system".to_string(),
                mount_entry_id: Some(mount_entry_id),
                is_working: true,
            },
        )
        .await?;

        sqlx::query("UPDATE mount_entries SET current_layer_id=$1 WHERE tenant_id=$2 AND mount_entry_id=$3 RETURNING mount_entry_id")
            .bind(new_working_layer.layer_id).bind(working_layer.tenant_id).bind(mount_entry_id).fetch_one(&mut *tx).await?;
        tx.commit().await?;
        tracing::info!(
            mount_entry_id = %mount_entry_id,
            snapshot_name = %name,
            old_working_layer_id = %working_layer.layer_id,
            new_working_layer_id = %new_working_layer.layer_id,
            "Created snapshot for mount"
        );

        Ok(new_working_layer)
    }

    #[cfg(feature = "experimental-composition")]
    async fn batch_snapshot(
        &self,
        tenant_id: Uuid,
        mount_names: &[String],
        name: &str,
        skip_unchanged: bool,
    ) -> Result<Vec<crate::composition::SnapshotResult>> {
        use crate::composition::SnapshotResult;

        let mut results = Vec::new();

        // For now, process sequentially (could be optimized with transactions)
        for mount_name in mount_names {
            // Get mount entry
            let mount_result = sqlx::query_as::<_, (Uuid, Uuid)>(
                "SELECT mount_entry_id, current_layer_id FROM mount_entries WHERE tenant_id = $1 AND name = $2"
            )
            .bind(tenant_id)
            .bind(mount_name)
            .fetch_optional(self.pool)
            .await;

            match mount_result {
                Ok(Some((mount_entry_id, _current_layer_id))) => {
                    // Check if working layer has changes
                    if skip_unchanged {
                        let working_layer = self.get_working_layer(mount_entry_id).await?;
                        if let Some(layer) = working_layer
                            && layer.file_count == 0
                        {
                            results.push(SnapshotResult {
                                mount_name: mount_name.clone(),
                                layer_id: None,
                                skipped: true,
                                reason: Some("No changes".to_string()),
                            });
                            continue;
                        }
                    }

                    // Create snapshot
                    match self.create_snapshot(mount_entry_id, name, None).await {
                        Ok(new_layer) => {
                            results.push(SnapshotResult {
                                mount_name: mount_name.clone(),
                                layer_id: Some(new_layer.layer_id),
                                skipped: false,
                                reason: None,
                            });
                        }
                        Err(e) => {
                            results.push(SnapshotResult {
                                mount_name: mount_name.clone(),
                                layer_id: None,
                                skipped: true,
                                reason: Some(format!("Error: {}", e)),
                            });
                        }
                    }
                }
                Ok(None) => {
                    results.push(SnapshotResult {
                        mount_name: mount_name.clone(),
                        layer_id: None,
                        skipped: true,
                        reason: Some("Mount not found".to_string()),
                    });
                }
                Err(e) => {
                    results.push(SnapshotResult {
                        mount_name: mount_name.clone(),
                        layer_id: None,
                        skipped: true,
                        reason: Some(format!("Database error: {}", e)),
                    });
                }
            }
        }

        Ok(results)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::{ChangeType, LayerStatus};

    #[test]
    fn test_layer_status_variants() {
        let active = LayerStatus::Active;
        let creating = LayerStatus::Creating;
        let deleting = LayerStatus::Deleting;
        let archived = LayerStatus::Archived;

        assert_eq!(format!("{:?}", active), "Active");
        assert_eq!(format!("{:?}", creating), "Creating");
        assert_eq!(format!("{:?}", deleting), "Deleting");
        assert_eq!(format!("{:?}", archived), "Archived");
    }

    #[test]
    fn test_change_type_variants() {
        let add = ChangeType::Add;
        let modify = ChangeType::Modify;
        let delete = ChangeType::Delete;

        assert_eq!(format!("{:?}", add), "Add");
        assert_eq!(format!("{:?}", modify), "Modify");
        assert_eq!(format!("{:?}", delete), "Delete");
    }

    #[test]
    fn test_create_layer_input_validation() {
        let tenant_id = uuid::Uuid::new_v4();
        let input = CreateLayerInput {
            tenant_id,
            parent_layer_id: None,
            layer_name: "base".to_string(),
            description: Some("Base layer".to_string()),
            created_by: "system".to_string(),
            tags: None,
            mount_entry_id: None,
            is_working: false,
        };

        assert_eq!(input.layer_name, "base");
        assert_eq!(input.created_by, "system");
        assert!(input.parent_layer_id.is_none());
        assert!(input.description.is_some());
        assert!(!input.is_working);
    }

    #[test]
    fn test_create_layer_entry_input() {
        let tenant_id = uuid::Uuid::new_v4();
        let layer_id = uuid::Uuid::new_v4();
        let inode_id = 123i64;

        let input = CreateLayerEntryInput {
            layer_id,
            tenant_id,
            inode_id,
            path: "/test.txt".to_string(),
            change_type: ChangeType::Add,
            size_delta: Some(1024),
            text_changes: None,
        };

        assert_eq!(input.path, "/test.txt");
        assert_eq!(input.size_delta.unwrap(), 1024);
        assert!(matches!(input.change_type, ChangeType::Add));
    }

    #[test]
    fn test_layer_entry_change_types() {
        let add_entry = CreateLayerEntryInput {
            layer_id: uuid::Uuid::new_v4(),
            tenant_id: uuid::Uuid::new_v4(),
            inode_id: 1,
            path: "/new.txt".to_string(),
            change_type: ChangeType::Add,
            size_delta: Some(100),
            text_changes: None,
        };

        let modify_entry =
            CreateLayerEntryInput { change_type: ChangeType::Modify, ..add_entry.clone() };

        let delete_entry = CreateLayerEntryInput {
            change_type: ChangeType::Delete,
            size_delta: Some(-100),
            ..add_entry.clone()
        };

        assert!(matches!(add_entry.change_type, ChangeType::Add));
        assert!(matches!(modify_entry.change_type, ChangeType::Modify));
        assert!(matches!(delete_entry.change_type, ChangeType::Delete));
    }
}
