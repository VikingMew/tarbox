//! Layer manager module.
//!
//! Provides high-level operations for managing layers in a layered filesystem.
//! This includes creating checkpoints, switching layers, and managing layer lifecycle.

use anyhow::Result;
use sqlx::PgPool;
use thiserror::Error;
use tracing::{debug, info};

use crate::storage::{
    ChangeType, CreateLayerEntryInput, CreateLayerInput, Layer, LayerOperations, LayerRepository,
};
use crate::types::{InodeId, LayerId, TenantId};

/// Errors that can occur during layer management operations.
#[derive(Error, Debug)]
pub enum LayerManagerError {
    #[error("Layer not found: {0}")]
    LayerNotFound(LayerId),

    #[error("No current layer set for tenant")]
    NoCurrentLayer,

    #[error("Cannot modify readonly layer: {0}")]
    ReadonlyLayer(LayerId),

    #[error("Layer has child layers and cannot be deleted: {0}")]
    HasChildLayers(LayerId),

    #[error("Cannot create layer from historical position without confirmation")]
    HistoricalLayerNeedsConfirmation { current_layer: LayerId, future_layers: Vec<Layer> },

    #[error("Invalid layer chain: {0}")]
    InvalidLayerChain(String),

    #[error("Storage error: {0}")]
    Storage(#[from] anyhow::Error),
}

impl From<sqlx::Error> for LayerManagerError {
    fn from(e: sqlx::Error) -> Self {
        Self::Storage(e.into())
    }
}

/// Result type for layer manager operations.
pub type LayerManagerResult<T> = Result<T, LayerManagerError>;

/// Layer manager for high-level layer operations.
pub struct LayerManager<'a> {
    pool: &'a PgPool,
    tenant_id: TenantId,
}

impl<'a> LayerManager<'a> {
    /// Create a new layer manager for a tenant.
    pub fn new(pool: &'a PgPool, tenant_id: TenantId) -> Self {
        Self { pool, tenant_id }
    }

    /// Get the layer operations instance.
    fn layer_ops(&self) -> LayerOperations<'a> {
        LayerOperations::new(self.pool)
    }

    /// Get the current active layer for the tenant.
    pub async fn get_current_layer(&self) -> LayerManagerResult<Layer> {
        let ops = self.layer_ops();
        let layer_id = ops
            .get_current_layer(self.tenant_id)
            .await?
            .ok_or(LayerManagerError::NoCurrentLayer)?;

        ops.get(self.tenant_id, layer_id).await?.ok_or(LayerManagerError::LayerNotFound(layer_id))
    }

    /// Get the current layer ID, or None if not set.
    pub async fn get_current_layer_id(&self) -> LayerManagerResult<Option<LayerId>> {
        Ok(self.layer_ops().get_current_layer(self.tenant_id).await?)
    }

    /// Initialize a base layer for the tenant if none exists.
    pub async fn initialize_base_layer(&self) -> LayerManagerResult<Layer> {
        let ops = self.layer_ops();

        // Check if there's already a current layer
        if let Some(layer_id) = ops.get_current_layer(self.tenant_id).await?
            && let Some(layer) = ops.get(self.tenant_id, layer_id).await?
        {
            debug!(tenant_id = %self.tenant_id, layer_id = %layer_id, "Base layer already exists");
            return Ok(layer);
        }

        info!(tenant_id = %self.tenant_id, "Initializing base layer");

        // Create base layer
        let layer = ops
            .create(CreateLayerInput {
                tenant_id: self.tenant_id,
                parent_layer_id: None,
                layer_name: "base".to_string(),
                description: Some("Initial base layer".to_string()),
                tags: None,
                created_by: "system".to_string(),
                mount_entry_id: None,
                is_working: false,
            })
            .await?;

        // Set as current layer
        ops.set_current_layer(self.tenant_id, layer.layer_id).await?;

        info!(tenant_id = %self.tenant_id, layer_id = %layer.layer_id, "Base layer created");

        Ok(layer)
    }

    /// Create a new checkpoint (layer) from the current state.
    ///
    /// This marks the current layer as readonly and creates a new writable layer.
    pub async fn create_checkpoint(
        &self,
        name: &str,
        description: Option<&str>,
    ) -> LayerManagerResult<Layer> {
        self.create_checkpoint_with_confirm(name, description, false).await
    }

    /// Create a new checkpoint with optional confirmation for historical layers.
    pub async fn create_checkpoint_with_confirm(
        &self,
        name: &str,
        description: Option<&str>,
        confirm_delete_future: bool,
    ) -> LayerManagerResult<Layer> {
        let t = self.tenant_id;
        let mut tx = self.pool.begin().await?;
        sqlx::query("SELECT 1 FROM tenants WHERE tenant_id=$1 FOR NO KEY UPDATE")
            .bind(t)
            .fetch_one(&mut *tx)
            .await?;
        let (id,readonly):(LayerId,bool)=sqlx::query_as("SELECT l.layer_id,l.is_readonly FROM tenant_current_layer c JOIN layers l
            ON l.tenant_id=c.tenant_id AND l.layer_id=c.current_layer_id WHERE c.tenant_id=$1 AND l.mount_entry_id IS NULL
            AND l.snapshot_bytes IS NULL AND l.created_by<>'squash' FOR UPDATE OF c,l")
            .bind(t).fetch_optional(&mut *tx).await?.ok_or(LayerManagerError::NoCurrentLayer)?;
        let future_layers=sqlx::query_as::<_,Layer>("WITH RECURSIVE children AS (
            SELECT l.*,1 depth FROM layers l WHERE tenant_id=$1 AND parent_layer_id=$2 AND snapshot_bytes IS NULL AND mount_entry_id IS NULL
            UNION ALL SELECT l.*,c.depth+1 FROM layers l JOIN children c ON l.parent_layer_id=c.layer_id
            WHERE l.tenant_id=$1 AND l.snapshot_bytes IS NULL AND l.mount_entry_id IS NULL)
            SELECT * FROM children ORDER BY depth").bind(t).bind(id).fetch_all(&mut *tx).await?;
        if !future_layers.is_empty() && !confirm_delete_future {
            return Err(LayerManagerError::HistoricalLayerNeedsConfirmation {
                current_layer: id,
                future_layers,
            });
        }
        for layer in future_layers.iter().rev() {
            sqlx::query("DELETE FROM layers WHERE tenant_id=$1 AND layer_id=$2")
                .bind(t)
                .bind(layer.layer_id)
                .execute(&mut *tx)
                .await?;
        }
        if !readonly {
            sqlx::query("SELECT seal_layer($1,$2)").bind(t).bind(id).execute(&mut *tx).await?;
            sqlx::query("UPDATE layers SET is_readonly=true WHERE tenant_id=$1 AND layer_id=$2")
                .bind(t)
                .bind(id)
                .execute(&mut *tx)
                .await?;
        }
        let new_layer = LayerOperations::insert_layer(
            &mut *tx,
            CreateLayerInput {
                tenant_id: t,
                parent_layer_id: Some(id),
                layer_name: name.to_owned(),
                description: description.map(str::to_owned),
                tags: None,
                created_by: "user".into(),
                mount_entry_id: None,
                is_working: false,
            },
        )
        .await?;
        sqlx::query("UPDATE tenant_current_layer SET current_layer_id=$2 WHERE tenant_id=$1")
            .bind(t)
            .bind(new_layer.layer_id)
            .execute(&mut *tx)
            .await?;
        sqlx::query("SELECT inherit_layer($1,$2,$3,$4)")
            .bind(t)
            .bind(id)
            .bind(new_layer.layer_id)
            .bind(readonly)
            .execute(&mut *tx)
            .await?;
        crate::audit::layer(&mut tx, self.tenant_id, new_layer.layer_id).await?;
        tx.commit().await?;
        Ok(new_layer)
    }

    /// Switch to a different layer.
    ///
    /// This changes the current layer to the specified layer.
    /// Future layers are preserved but become inaccessible until switching back.
    pub async fn switch_to_layer(&self, target_layer_id: LayerId) -> LayerManagerResult<Layer> {
        let ops = self.layer_ops();

        // Verify target layer exists and belongs to tenant
        let target_layer = ops
            .get(self.tenant_id, target_layer_id)
            .await?
            .ok_or(LayerManagerError::LayerNotFound(target_layer_id))?;

        // Update current layer
        ops.set_current_layer(self.tenant_id, target_layer_id).await?;

        Ok(target_layer)
    }

    /// List all layers for the tenant.
    pub async fn list_layers(&self) -> LayerManagerResult<Vec<Layer>> {
        Ok(self.layer_ops().list(self.tenant_id).await?)
    }

    /// Get the layer chain from a specific layer up to the root.
    pub async fn get_layer_chain(&self, layer_id: LayerId) -> LayerManagerResult<Vec<Layer>> {
        Ok(self.layer_ops().get_layer_chain(self.tenant_id, layer_id).await?)
    }

    /// Get layers that are "future" relative to the given layer.
    /// These are layers that have the given layer as an ancestor.
    pub async fn get_future_layers(&self, layer_id: LayerId) -> LayerManagerResult<Vec<Layer>> {
        Ok(sqlx::query_as::<_,Layer>("WITH RECURSIVE children AS (
            SELECT l.*,1 depth FROM layers l WHERE tenant_id=$1 AND parent_layer_id=$2
            UNION ALL SELECT l.*,c.depth+1 FROM layers l JOIN children c ON l.parent_layer_id=c.layer_id WHERE l.tenant_id=$1)
            SELECT * FROM children ORDER BY depth").bind(self.tenant_id).bind(layer_id).fetch_all(self.pool).await?)
    }

    /// Delete a layer.
    ///
    /// The layer must not have any child layers.
    pub async fn delete_layer(&self, layer_id: LayerId) -> LayerManagerResult<()> {
        let ops = self.layer_ops();

        // Check if layer exists
        let layer = ops
            .get(self.tenant_id, layer_id)
            .await?
            .ok_or(LayerManagerError::LayerNotFound(layer_id))?;

        // Check if layer has children
        let future_layers = self.get_future_layers(layer_id).await?;
        if !future_layers.is_empty() {
            return Err(LayerManagerError::HasChildLayers(layer_id));
        }

        // If this is the current layer, switch to parent
        if let Some(current_id) = ops.get_current_layer(self.tenant_id).await?
            && current_id == layer_id
        {
            if let Some(parent_id) = layer.parent_layer_id {
                ops.set_current_layer(self.tenant_id, parent_id).await?;
            } else {
                // Can't delete base layer if it's current and has no parent
                return Err(LayerManagerError::InvalidLayerChain(
                    "Cannot delete base layer".to_string(),
                ));
            }
        }

        // Delete the layer
        ops.delete(self.tenant_id, layer_id).await?;

        Ok(())
    }

    /// Get a specific layer by ID.
    pub async fn get_layer(&self, layer_id: LayerId) -> LayerManagerResult<Option<Layer>> {
        Ok(self.layer_ops().get(self.tenant_id, layer_id).await?)
    }

    /// Add an entry to the current layer recording a file change.
    pub async fn record_change(
        &self,
        inode_id: InodeId,
        path: &str,
        change_type: ChangeType,
        size_delta: Option<i64>,
        text_changes: Option<serde_json::Value>,
    ) -> LayerManagerResult<()> {
        let ops = self.layer_ops();

        let current_layer_id = ops
            .get_current_layer(self.tenant_id)
            .await?
            .ok_or(LayerManagerError::NoCurrentLayer)?;

        // Check if layer is readonly
        let layer = ops
            .get(self.tenant_id, current_layer_id)
            .await?
            .ok_or(LayerManagerError::LayerNotFound(current_layer_id))?;

        if layer.is_readonly {
            return Err(LayerManagerError::ReadonlyLayer(current_layer_id));
        }

        debug!(
            inode_id = inode_id,
            path = %path,
            change_type = ?change_type,
            layer_id = %current_layer_id,
            size_delta = ?size_delta,
            "Recording change to layer"
        );

        // Add entry
        ops.add_entry(CreateLayerEntryInput {
            layer_id: current_layer_id,
            tenant_id: self.tenant_id,
            inode_id,
            path: path.to_string(),
            change_type,
            size_delta,
            text_changes,
        })
        .await?;

        Ok(())
    }

    /// Get all entries for a layer.
    pub async fn get_layer_entries(
        &self,
        layer_id: LayerId,
    ) -> LayerManagerResult<Vec<crate::storage::LayerEntry>> {
        Ok(self.layer_ops().list_entries(self.tenant_id, layer_id).await?)
    }

    /// Check if the current layer is at a historical position.
    pub async fn is_at_historical_position(&self) -> LayerManagerResult<bool> {
        if let Some(current_id) = self.get_current_layer_id().await? {
            let future_layers = self.get_future_layers(current_id).await?;
            Ok(!future_layers.is_empty())
        } else {
            Ok(false)
        }
    }
}

impl LayerManager<'_> {
    /// Flatten consecutive sealed layers (oldest first) as a detached image.
    pub async fn squash(
        &self,
        ids: &[LayerId],
        name: &str,
        description: Option<&str>,
    ) -> LayerManagerResult<Layer> {
        if ids.len() < 2 || name.trim().is_empty() || name.len() > 255 {
            return Err(LayerManagerError::InvalidLayerChain(
                "Need a name and at least two sealed layers".into(),
            ));
        }
        let mut tx = self.pool.begin().await?;
        let t = self.tenant_id;
        sqlx::query("SELECT 1 FROM tenants WHERE tenant_id=$1 FOR NO KEY UPDATE")
            .bind(t)
            .fetch_one(&mut *tx)
            .await?;
        let mut prev = None;
        for &id in ids {
            let parent:Option<LayerId>=sqlx::query_scalar("SELECT parent_layer_id FROM layers JOIN layer_checkpoints USING(tenant_id,layer_id)
                WHERE tenant_id=$1 AND layer_id=$2 AND is_readonly FOR SHARE")
                .bind(t).bind(id).fetch_optional(&mut *tx).await?.ok_or(LayerManagerError::LayerNotFound(id))?;
            if prev.is_some() && parent != prev {
                return Err(LayerManagerError::InvalidLayerChain("Non-consecutive layers".into()));
            }
            prev = Some(id);
        }
        let src = ids[ids.len() - 1];
        let image=sqlx::query_as::<_,Layer>("INSERT INTO layers(tenant_id,layer_name,description,created_by,is_readonly,tags,file_count,total_size)
            SELECT $1,$2,$3,'squash',true,jsonb_build_object('sources',$4::uuid[]),count(*)::int,coalesce(sum((item).size),0)::bigint
            FROM csi_inodes WHERE snapshot_id=$5 AND (item).tenant_id=$1 AND (item).inode_type='file' RETURNING *")
            .bind(t).bind(name).bind(description).bind(ids).bind(src).fetch_one(&mut *tx).await?;
        sqlx::query("INSERT INTO layer_checkpoints(layer_id,tenant_id) VALUES($1,$2)")
            .bind(image.layer_id)
            .bind(t)
            .execute(&mut *tx)
            .await?;
        for sql in [
            "INSERT INTO csi_inodes SELECT $1,item FROM csi_inodes WHERE snapshot_id=$2 AND (item).tenant_id=$3",
            "INSERT INTO csi_blocks SELECT $1,item FROM csi_blocks WHERE snapshot_id=$2 AND (item).tenant_id=$3",
            "INSERT INTO csi_metadata SELECT $1,item FROM csi_metadata WHERE snapshot_id=$2 AND (item).tenant_id=$3",
            "INSERT INTO csi_lines SELECT $1,item,block_id FROM csi_lines WHERE snapshot_id=$2 AND (item).tenant_id=$3",
        ] {
            sqlx::query(sql).bind(image.layer_id).bind(src).bind(t).execute(&mut *tx).await?;
        }
        crate::audit::layer(&mut tx, self.tenant_id, image.layer_id).await?;
        tx.commit().await?;
        Ok(image)
    }

    /// Never move the active pointer or remove a writable tree via the HTTP API.
    pub async fn delete_image(&self, id: LayerId) -> LayerManagerResult<()> {
        let mut tx = self.pool.begin().await?;
        let deleted = sqlx::query(
            "DELETE FROM layers l USING layer_checkpoints k WHERE l.tenant_id=$1
            AND l.layer_id=$2 AND k.tenant_id=$1 AND k.layer_id=l.layer_id AND l.is_readonly
            AND NOT EXISTS(SELECT 1 FROM layers WHERE parent_layer_id=$2)
            AND NOT EXISTS(SELECT 1 FROM tenant_current_layer WHERE current_layer_id=$2)",
        )
        .bind(self.tenant_id)
        .bind(id)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        if deleted == 0 {
            return Err(LayerManagerError::InvalidLayerChain(
                "Image is missing, active, or still referenced".into(),
            ));
        }
        crate::audit::layer(&mut tx, self.tenant_id, id).await?;
        tx.commit().await?;
        Ok(())
    }
}
#[cfg(test)]
mod tests {
    // Tests would require database setup; see integration tests
}
