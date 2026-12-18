use sqlx::PgPool;
use tracing::{debug, info};

use crate::fs::error::{FsError, FsResult};
use crate::fs::path::{normalize_path, path_components, split_path};
use crate::layer::{CowHandler, LayerManager};
use crate::storage::{
    BlockOperations, CreateInodeInput, Inode, InodeOperations, InodeType, TenantOperations,
    TenantRepository, UpdateInodeInput,
};
use crate::types::{InodeId, LayerId, TenantId};

// Note: BLOCK_SIZE is defined here for future use if needed
// const BLOCK_SIZE: usize = 4096;

pub struct FileSystem<'a> {
    pub(crate) pool: &'a PgPool,
    pub(crate) tenant_id: TenantId,
    pub(crate) root_inode_id: InodeId,
    layer_manager: LayerManager<'a>,
    current_layer_id: LayerId,
}

impl<'a> FileSystem<'a> {
    pub async fn new(pool: &'a PgPool, tenant_id: TenantId) -> FsResult<Self> {
        let tenant_ops = TenantOperations::new(pool);
        let tenant = tenant_ops
            .get_by_id(tenant_id)
            .await?
            .ok_or_else(|| FsError::PathNotFound("tenant not found".to_string()))?;

        // The legacy write path only has a tenant-wide layer. Never silently
        // route a composed tenant into it, even in builds without composition.
        if sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS(SELECT 1 FROM mount_entries WHERE tenant_id=$1 AND enabled)",
        )
        .bind(tenant_id)
        .fetch_one(pool)
        .await
        .map_err(anyhow::Error::from)?
        {
            return Err(FsError::Storage(anyhow::anyhow!(
                "Composed filesystem I/O is not supported"
            )));
        }

        // Initialize layer manager and ensure base layer exists
        let layer_manager = LayerManager::new(pool, tenant_id);
        let _base_layer =
            layer_manager.initialize_base_layer().await.map_err(|e| FsError::Storage(e.into()))?;

        let current_layer =
            layer_manager.get_current_layer().await.map_err(|e| FsError::Storage(e.into()))?;

        info!(
            tenant_id = %tenant_id,
            layer_id = %current_layer.layer_id,
            layer_name = %current_layer.layer_name,
            "FileSystem initialized with layer"
        );

        Ok(Self {
            pool,
            tenant_id,
            root_inode_id: tenant.root_inode_id,
            layer_manager,
            current_layer_id: current_layer.layer_id,
        })
    }

    pub async fn resolve_path(&self, path: &str) -> FsResult<Inode> {
        let normalized = normalize_path(path)?;

        if normalized == "/" {
            let inode_ops = InodeOperations::new(self.pool);
            return inode_ops
                .get(self.tenant_id, self.root_inode_id)
                .await?
                .ok_or_else(|| FsError::PathNotFound("/".to_string()));
        }

        let components = path_components(&normalized)?;
        let mut current_inode_id = self.root_inode_id;
        let inode_ops = InodeOperations::new(self.pool);

        for component in components {
            let inode = inode_ops
                .get_by_parent_and_name(self.tenant_id, current_inode_id, &component)
                .await?
                .ok_or_else(|| FsError::PathNotFound(normalized.clone()))?;

            current_inode_id = inode.inode_id;
        }

        inode_ops
            .get(self.tenant_id, current_inode_id)
            .await?
            .ok_or_else(|| FsError::PathNotFound(normalized))
    }

    pub async fn create_directory(&self, path: &str) -> FsResult<Inode> {
        let (parent_path, dirname) = split_path(path)?;

        let parent = self.resolve_path(&parent_path).await?;
        if parent.inode_type != InodeType::Dir {
            return Err(FsError::NotDirectory(parent_path));
        }

        let inode_ops = InodeOperations::new(self.pool);
        if inode_ops
            .get_by_parent_and_name(self.tenant_id, parent.inode_id, &dirname)
            .await?
            .is_some()
        {
            return Err(FsError::AlreadyExists(path.to_string()));
        }

        let inode = inode_ops
            .create(CreateInodeInput {
                tenant_id: self.tenant_id,
                parent_id: Some(parent.inode_id),
                name: dirname,
                inode_type: InodeType::Dir,
                mode: 0o755,
                uid: 0,
                gid: 0,
            })
            .await?;

        Ok(inode)
    }

    pub async fn list_directory(&self, path: &str) -> FsResult<Vec<Inode>> {
        let dir_inode = self.resolve_path(path).await?;

        if dir_inode.inode_type != InodeType::Dir {
            return Err(FsError::NotDirectory(path.to_string()));
        }

        let inode_ops = InodeOperations::new(self.pool);
        let children = inode_ops.list_children(self.tenant_id, dir_inode.inode_id).await?;

        Ok(children)
    }

    pub async fn remove_directory(&self, path: &str) -> FsResult<()> {
        let dir_inode = self.resolve_path(path).await?;

        if dir_inode.inode_type != InodeType::Dir {
            return Err(FsError::NotDirectory(path.to_string()));
        }

        let inode_ops = InodeOperations::new(self.pool);
        let children = inode_ops.list_children(self.tenant_id, dir_inode.inode_id).await?;

        if !children.is_empty() {
            return Err(FsError::DirectoryNotEmpty(path.to_string()));
        }

        inode_ops.delete(self.tenant_id, dir_inode.inode_id).await?;

        Ok(())
    }

    pub async fn create_file(&self, path: &str) -> FsResult<Inode> {
        let (parent_path, filename) = split_path(path)?;

        let parent = self.resolve_path(&parent_path).await?;
        if parent.inode_type != InodeType::Dir {
            return Err(FsError::NotDirectory(parent_path));
        }

        let inode_ops = InodeOperations::new(self.pool);
        if inode_ops
            .get_by_parent_and_name(self.tenant_id, parent.inode_id, &filename)
            .await?
            .is_some()
        {
            return Err(FsError::AlreadyExists(path.to_string()));
        }

        let inode = inode_ops
            .create(CreateInodeInput {
                tenant_id: self.tenant_id,
                parent_id: Some(parent.inode_id),
                name: filename,
                inode_type: InodeType::File,
                mode: 0o644,
                uid: 0,
                gid: 0,
            })
            .await?;

        Ok(inode)
    }

    pub async fn write_file(&self, path: &str, data: &[u8]) -> FsResult<()> {
        let inode = self.resolve_path(path).await?;

        if inode.inode_type != InodeType::File {
            return Err(FsError::IsDirectory(path.to_string()));
        }

        debug!(
            path = %path,
            size = data.len(),
            inode_id = inode.inode_id,
            layer_id = %self.current_layer_id,
            "Writing file via COW"
        );

        // Serialize quota checks through the metadata update. NOWAIT avoids
        // exhausting the pool with writers waiting for the same tenant.
        let mut quota_guard = self.pool.begin().await.map_err(anyhow::Error::from)?;
        let quota=sqlx::query_scalar::<_,i64>("SELECT quota_bytes FROM tenants WHERE tenant_id=$1 AND quota_bytes IS NOT NULL FOR NO KEY UPDATE NOWAIT")
            .bind(self.tenant_id).fetch_optional(&mut *quota_guard).await.map_err(anyhow::Error::from)?;
        let _guard = if let Some(limit) = quota {
            let other=sqlx::query_scalar::<_,i64>("SELECT COALESCE(SUM(size),0)::bigint FROM inodes WHERE tenant_id=$1 AND inode_type='file' AND inode_id<>$2")
                .bind(self.tenant_id).bind(inode.inode_id).fetch_one(&mut *quota_guard).await.map_err(anyhow::Error::from)?;
            if data.len() as i64 > limit - other {
                return Err(FsError::Storage(anyhow::anyhow!("Tenant quota exceeded")));
            }
            Some(quota_guard)
        } else {
            drop(quota_guard);
            None
        };

        // Read old data for diff calculation
        let old_data = self.read_file_internal(inode.inode_id).await.ok();
        // Treat empty data as None (file just created)
        let old_data_opt = old_data.as_ref().filter(|d| !d.is_empty());

        // Use CowHandler to write file
        let cow = CowHandler::new(self.pool, self.tenant_id, self.current_layer_id);
        let result = cow
            .write_file(inode.inode_id, data, old_data_opt.map(|v| v.as_slice()))
            .await
            .map_err(FsError::Storage)?;

        info!(
            path = %path,
            is_text = result.is_text,
            change_type = ?result.change_type,
            size_delta = result.size_delta,
            "File written via COW"
        );

        // Record change to current layer
        self.layer_manager
            .record_change(
                inode.inode_id,
                path,
                result.change_type,
                Some(result.size_delta),
                result.text_changes.map(|tc| tc.to_json()),
            )
            .await
            .map_err(|e| FsError::Storage(e.into()))?;

        // Update inode metadata
        let inode_ops = InodeOperations::new(self.pool);
        inode_ops
            .update(
                self.tenant_id,
                inode.inode_id,
                UpdateInodeInput {
                    size: Some(data.len() as i64),
                    mode: None,
                    uid: None,
                    gid: None,
                    atime: None,
                    mtime: Some(chrono::Utc::now()),
                    ctime: None,
                },
            )
            .await?;

        Ok(())
    }

    /// Internal helper to read file data without path resolution
    async fn read_file_internal(&self, inode_id: InodeId) -> FsResult<Vec<u8>> {
        // Try reading as text file first
        let cow = CowHandler::new(self.pool, self.tenant_id, self.current_layer_id);
        if let Ok(Some(text_content)) = cow.read_text_file(inode_id, self.current_layer_id).await {
            return Ok(text_content.into_bytes());
        }

        // Fall back to binary blocks
        let block_ops = BlockOperations::new(self.pool);
        let blocks = block_ops.list(self.tenant_id, inode_id).await?;

        let mut data = Vec::new();
        for block in blocks {
            data.extend_from_slice(&block.data);
        }

        Ok(data)
    }

    pub async fn read_file(&self, path: &str) -> FsResult<Vec<u8>> {
        let inode = self.resolve_path(path).await?;

        if inode.inode_type != InodeType::File {
            return Err(FsError::IsDirectory(path.to_string()));
        }

        debug!(
            path = %path,
            inode_id = inode.inode_id,
            layer_id = %self.current_layer_id,
            "Reading file"
        );

        // Try reading as text file first
        let cow = CowHandler::new(self.pool, self.tenant_id, self.current_layer_id);
        if let Ok(Some(text_content)) =
            cow.read_text_file(inode.inode_id, self.current_layer_id).await
        {
            debug!(path = %path, size = text_content.len(), "Read from text_blocks");
            return Ok(text_content.into_bytes());
        }

        // Fall back to binary blocks
        let block_ops = BlockOperations::new(self.pool);
        let blocks = block_ops.list(self.tenant_id, inode.inode_id).await?;

        let mut data = Vec::with_capacity(inode.size as usize);
        for block in blocks {
            data.extend_from_slice(&block.data);
        }

        debug!(path = %path, size = data.len(), "Read from data_blocks");
        Ok(data)
    }

    /// Move a regular file to an unused path, retaining its inode and contents.
    pub async fn rename_file(&self, from: &str, to: &str) -> FsResult<()> {
        let inode = self.resolve_path(from).await?;
        if inode.inode_type != InodeType::File {
            return Err(FsError::IsDirectory(from.into()));
        }
        let (parent, name) = split_path(to)?;
        let dest = self.resolve_path(&parent).await?;
        if dest.inode_type != InodeType::Dir {
            return Err(FsError::NotDirectory(parent));
        }
        let mut tx = self.pool.begin().await.map_err(anyhow::Error::from)?;
        sqlx::query("UPDATE inodes SET parent_id=$3,name=$4,ctime=now() WHERE tenant_id=$1 AND inode_id=$2 AND parent_id=$5 AND name=$6 RETURNING inode_id")
            .bind(self.tenant_id).bind(inode.inode_id).bind(dest.inode_id).bind(name).bind(inode.parent_id).bind(inode.name)
            .fetch_one(&mut *tx).await.map_err(|e|match &e{
                sqlx::Error::Database(db) if db.is_unique_violation()=>FsError::AlreadyExists(to.into()),
                _=>FsError::Storage(e.into())
            })?;
        sqlx::query("UPDATE layer_entries SET path=$4 WHERE tenant_id=$1 AND layer_id=$2 AND inode_id=$3 AND path=$5")
            .bind(self.tenant_id).bind(self.current_layer_id).bind(inode.inode_id).bind(to).bind(from).execute(&mut *tx).await.map_err(anyhow::Error::from)?;
        tx.commit().await.map_err(anyhow::Error::from)?;
        Ok(())
    }

    pub async fn delete_file(&self, path: &str) -> FsResult<()> {
        let inode = self.resolve_path(path).await?;

        if inode.inode_type == InodeType::Dir {
            return Err(FsError::IsDirectory(path.to_string()));
        }

        let block_ops = BlockOperations::new(self.pool);
        block_ops.delete(self.tenant_id, inode.inode_id).await?;

        let inode_ops = InodeOperations::new(self.pool);
        inode_ops.delete(self.tenant_id, inode.inode_id).await?;

        Ok(())
    }

    pub async fn stat(&self, path: &str) -> FsResult<Inode> {
        self.resolve_path(path).await
    }

    pub async fn chmod(&self, path: &str, mode: i32) -> FsResult<()> {
        let inode = self.resolve_path(path).await?;

        let inode_ops = InodeOperations::new(self.pool);
        inode_ops
            .update(
                self.tenant_id,
                inode.inode_id,
                UpdateInodeInput {
                    size: None,
                    mode: Some(mode),
                    uid: None,
                    gid: None,
                    atime: None,
                    mtime: None,
                    ctime: Some(chrono::Utc::now()),
                },
            )
            .await?;

        Ok(())
    }

    pub async fn chown(&self, path: &str, uid: i32, gid: i32) -> FsResult<()> {
        let inode = self.resolve_path(path).await?;

        let inode_ops = InodeOperations::new(self.pool);
        inode_ops
            .update(
                self.tenant_id,
                inode.inode_id,
                UpdateInodeInput {
                    size: None,
                    mode: None,
                    uid: Some(uid),
                    gid: Some(gid),
                    atime: None,
                    mtime: None,
                    ctime: Some(chrono::Utc::now()),
                },
            )
            .await?;

        Ok(())
    }
}
