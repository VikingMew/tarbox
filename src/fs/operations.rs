use crate::audit::{Details, Writer};
use crate::composition::io::{self as mounts, Op};
use sqlx::PgPool;
use tracing::{debug, info};

use crate::fs::error::{FsError, FsResult};
use crate::fs::path::{normalize_path, path_components, split_path};
use crate::layer::{CowHandler, LayerManager};
use crate::storage::{
    CreateInodeInput, DataBlock, Inode, InodeOperations, InodeType, TenantOperations,
    TenantRepository, UpdateInodeInput,
};
use crate::types::{InodeId, LayerId, TenantId};

// Note: BLOCK_SIZE is defined here for future use if needed
// const BLOCK_SIZE: usize = 4096;

pub struct FileSystem<'a> {
    pub(crate) pool: &'a PgPool,
    pub(crate) tenant_id: TenantId,
    pub(crate) root_inode_id: InodeId,
    pub(crate) audit: Writer,
}

impl<'a> FileSystem<'a> {
    pub async fn new(pool: &'a PgPool, tenant_id: TenantId) -> FsResult<Self> {
        Self::with_writer(
            pool,
            tenant_id,
            Writer::with_config(pool, crate::audit::AuditConfig::load()?)?,
        )
        .await
    }
    pub async fn with_writer(
        pool: &'a PgPool,
        tenant_id: TenantId,
        audit: Writer,
    ) -> FsResult<Self> {
        let tenant_ops = TenantOperations::new(pool);
        let tenant = tenant_ops
            .get_by_id(tenant_id)
            .await?
            .ok_or_else(|| FsError::PathNotFound("tenant not found".to_string()))?;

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

        Ok(Self { pool, tenant_id, root_inode_id: tenant.root_inode_id, audit })
    }

    pub async fn resolve_path(&self, path: &str) -> FsResult<Inode> {
        if let Some(r) = mounts::run(self, path, Op::Stat).await? {
            return Ok(r.inode);
        }

        let normalized = normalize_path(path)?;

        let generation: uuid::Uuid =
            sqlx::query_scalar("SELECT generation FROM inode_generations WHERE tenant_id=$1")
                .bind(self.tenant_id)
                .fetch_one(self.pool)
                .await
                .map_err(anyhow::Error::from)?;
        if let Some(inode) = crate::cache::resolve(self.tenant_id, generation, &normalized) {
            return Ok(inode);
        }
        // Resolve all components in a single MVCC snapshot. If a writer
        // commits after the generation lookup, the old key becomes unreachable.
        let components = path_components(&normalized)?;
        let inode = sqlx::query_as::<_, Inode>(
            "WITH RECURSIVE walk(id,depth) AS (
            SELECT $2::bigint,0 UNION ALL
            SELECT i.inode_id,w.depth+1 FROM walk w JOIN visible_inodes i ON i.tenant_id=$1
            AND i.parent_id=w.id AND i.name=($3::text[])[w.depth+1]
            WHERE w.depth<cardinality($3))
            SELECT i.* FROM walk w JOIN visible_inodes i ON i.tenant_id=$1 AND i.inode_id=w.id
            WHERE w.depth=cardinality($3)",
        )
        .bind(self.tenant_id)
        .bind(self.root_inode_id)
        .bind(components)
        .fetch_optional(self.pool)
        .await
        .map_err(anyhow::Error::from)?
        .ok_or_else(|| FsError::PathNotFound(normalized.clone()))?;
        crate::cache::remember(generation, normalized, &inode);
        Ok(inode)
    }

    pub async fn create_directory(&self, path: &str) -> FsResult<Inode> {
        self.audit
            .run(self.tenant_id, "mkdir", path, self.create_directory_inner(path), |i| Details {
                inode: Some(i.inode_id),
                ..Default::default()
            })
            .await
    }
    async fn create_directory_inner(&self, path: &str) -> FsResult<Inode> {
        if let Some(r) = mounts::run(self, path, Op::Create(true, &[])).await? {
            return Ok(r.inode);
        }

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
        self.audit
            .run(self.tenant_id, "list", path, self.list_directory_inner(path), |_| {
                Details::default()
            })
            .await
    }
    async fn list_directory_inner(&self, path: &str) -> FsResult<Vec<Inode>> {
        if let Some(r) = mounts::run(self, path, Op::List).await? {
            return Ok(r.children);
        }

        let dir_inode = self.resolve_path(path).await?;

        if dir_inode.inode_type != InodeType::Dir {
            return Err(FsError::NotDirectory(path.to_string()));
        }

        let children = sqlx::query_as::<_, Inode>(
            "SELECT * FROM visible_inodes WHERE tenant_id=$1 AND parent_id=$2 ORDER BY name",
        )
        .bind(self.tenant_id)
        .bind(dir_inode.inode_id)
        .fetch_all(self.pool)
        .await
        .map_err(anyhow::Error::from)?;

        Ok(children)
    }

    pub async fn remove_directory(&self, path: &str) -> FsResult<()> {
        self.audit
            .run(self.tenant_id, "rmdir", path, self.remove_directory_inner(path), |_| {
                Details::default()
            })
            .await
    }
    async fn remove_directory_inner(&self, path: &str) -> FsResult<()> {
        if mounts::run(self, path, Op::Delete(true)).await?.is_some() {
            return Ok(());
        }

        let dir_inode = self.resolve_path(path).await?;

        if dir_inode.inode_type != InodeType::Dir {
            return Err(FsError::NotDirectory(path.to_string()));
        }

        let children = sqlx::query_as::<_, Inode>(
            "SELECT * FROM visible_inodes WHERE tenant_id=$1 AND parent_id=$2 ORDER BY name",
        )
        .bind(self.tenant_id)
        .bind(dir_inode.inode_id)
        .fetch_all(self.pool)
        .await
        .map_err(anyhow::Error::from)?;

        if !children.is_empty() {
            return Err(FsError::DirectoryNotEmpty(path.to_string()));
        }

        InodeOperations::new(self.pool).delete(self.tenant_id, dir_inode.inode_id).await?;

        Ok(())
    }

    pub async fn create_file(&self, path: &str) -> FsResult<Inode> {
        self.audit
            .run(self.tenant_id, "create", path, self.create_file_inner(path), |i| Details {
                inode: Some(i.inode_id),
                ..Default::default()
            })
            .await
    }
    async fn create_file_inner(&self, path: &str) -> FsResult<Inode> {
        if let Some(r) = mounts::run(self, path, Op::Create(false, &[])).await? {
            return Ok(r.inode);
        }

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
        self.audit
            .run(self.tenant_id, "write", path, self.write_file_inner(path, data), Clone::clone)
            .await
            .map(|_| ())
    }
    async fn write_file_inner(&self, path: &str, data: &[u8]) -> FsResult<Details> {
        if let Some(r) = mounts::run(self, path, Op::Write(data)).await? {
            return Ok(r.details);
        }

        let inode = self.resolve_path(path).await?;

        if inode.inode_type != InodeType::File {
            return Err(FsError::IsDirectory(path.to_string()));
        }

        debug!(
            path = %path,
            size = data.len(),
            inode_id = inode.inode_id,
            "Writing file via COW"
        );

        let mut tx = self.pool.begin().await.map_err(anyhow::Error::from)?;
        let details = self.replace_content(&mut tx, path, inode.inode_id, data).await?;
        crate::audit::persist(&mut tx, self.tenant_id, details.clone()).await?;
        tx.commit().await.map_err(anyhow::Error::from)?;
        Ok(details)
    }

    pub async fn copy_file(&self, from: &str, to: &str) -> FsResult<()> {
        self.audit.run(self.tenant_id,"copy",from,async {
            let bytes=self.read_file(from).await?;
            if let Some(mut r)=mounts::run(self,to,Op::Create(false,&bytes)).await? {
                r.details.destination=Some(to.into());
                return Ok(r.details)
            }
            let (parent,name)=split_path(to)?;
            let dir=self.resolve_path(&parent).await?;
            if dir.inode_type!=InodeType::Dir{return Err(FsError::NotDirectory(parent))}
            let mut tx=self.pool.begin().await.map_err(anyhow::Error::from)?;
            sqlx::query("SELECT 1 FROM tenants WHERE tenant_id=$1 FOR NO KEY UPDATE")
                .bind(self.tenant_id).fetch_one(&mut *tx).await.map_err(anyhow::Error::from)?;
            let id:InodeId=sqlx::query_scalar("INSERT INTO inodes(tenant_id,parent_id,name,inode_type,mode,uid,gid)
                VALUES($1,$2,$3,'file',420,0,0) ON CONFLICT(tenant_id,parent_id,name) DO NOTHING RETURNING inode_id")
                .bind(self.tenant_id).bind(dir.inode_id).bind(name).fetch_optional(&mut *tx).await.map_err(anyhow::Error::from)?
                .ok_or_else(||FsError::AlreadyExists(to.into()))?;
            let mut details=self.replace_content(&mut tx,to,id,&bytes).await?;
            details.destination=Some(to.to_owned());
            crate::audit::persist(&mut tx,self.tenant_id,details.clone()).await?;
            tx.commit().await.map_err(anyhow::Error::from)?;
            Ok(details)
        },Clone::clone).await.map(|_|())
    }

    pub async fn read_checkpoint(&self, path: &str, layer: LayerId) -> FsResult<Vec<u8>> {
        self.audit.run(self.tenant_id,"read",path,async{
            if let Some(r)=mounts::run(self,path,Op::Checkpoint(layer)).await? {return Ok(r.bytes)}
            let parts=path_components(path)?;
            let mut tx=self.pool.begin().await.map_err(anyhow::Error::from)?;
            sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY")
                .execute(&mut *tx).await.map_err(anyhow::Error::from)?;
            let (id,size):(i64,i64)=sqlx::query_as("WITH RECURSIVE walk(id,depth) AS (
                SELECT $2::bigint,0 UNION ALL SELECT (s.item).inode_id,w.depth+1 FROM walk w
                JOIN csi_inodes s ON s.snapshot_id=$4 AND (s.item).tenant_id=$1
                AND (s.item).parent_id=w.id AND (s.item).name=($3::text[])[w.depth+1] WHERE w.depth<cardinality($3))
                SELECT w.id,(s.item).size FROM walk w JOIN csi_inodes s ON s.snapshot_id=$4 AND (s.item).tenant_id=$1
                AND (s.item).inode_id=w.id JOIN layer_checkpoints c ON c.tenant_id=$1 AND c.layer_id=s.snapshot_id
                WHERE w.depth=cardinality($3) AND (s.item).inode_type='file'")
                .bind(self.tenant_id).bind(self.root_inode_id).bind(parts).bind(layer)
                .fetch_optional(&mut *tx).await.map_err(anyhow::Error::from)?.ok_or_else(||FsError::PathNotFound(path.to_owned()))?;
            let data=self.read_in(&mut tx,id,layer,true).await?;
            if data.len() as i64!=size{return Err(FsError::Storage(anyhow::anyhow!("Checkpoint length mismatch")))}
            Ok(data)
        },|data|Details{read:Some(data.len() as i64),layer:Some(layer),..Default::default()}).await
    }

    async fn replace_content(
        &self,
        tx: &mut sqlx::PgConnection,
        path: &str,
        id: InodeId,
        data: &[u8],
    ) -> anyhow::Result<Details> {
        let tenant = self.tenant_id;
        // One connection and lock order for quota, layer selection and file.
        let limit = sqlx::query_scalar::<_, Option<i64>>(
            "SELECT quota_bytes FROM tenants WHERE tenant_id=$1 FOR NO KEY UPDATE",
        )
        .bind(tenant)
        .fetch_one(&mut *tx)
        .await?;
        let layer:LayerId=sqlx::query_scalar("SELECT c.current_layer_id FROM tenant_current_layer c JOIN layers l ON l.tenant_id=c.tenant_id AND l.layer_id=c.current_layer_id
            WHERE c.tenant_id=$1 AND NOT l.is_readonly AND l.mount_entry_id IS NULL FOR SHARE OF c,l")
            .bind(tenant).fetch_one(&mut *tx).await?;
        sqlx::query("SELECT 1 FROM inodes WHERE tenant_id=$1 AND inode_id=$2 FOR UPDATE")
            .bind(tenant)
            .bind(id)
            .fetch_one(&mut *tx)
            .await?;
        if let Some(limit) = limit {
            let other:i64=sqlx::query_scalar("SELECT COALESCE(SUM(size),0)::bigint FROM inodes WHERE tenant_id=$1 AND inode_type='file' AND inode_id<>$2")
                .bind(tenant).bind(id).fetch_one(&mut *tx).await?;
            anyhow::ensure!(data.len() as i64 <= limit - other, "Tenant quota exceeded");
        }
        let old_data = self.read_in(tx, id, layer, false).await?;
        let old_data_opt = (!old_data.is_empty()).then_some(old_data.as_slice());
        let cow = CowHandler::new(self.pool, tenant, layer);
        let result = cow.write_in(tx, id, data, old_data_opt).await?;
        info!(
            path = %path,
            is_text = result.is_text,
            change_type = ?result.change_type,
            size_delta = result.size_delta,
            "File written via COW"
        );

        let diff = result.text_changes.map(|tc| tc.to_json());
        let mut details = Details {
            layer: Some(layer),
            inode: Some(id),
            written: Some(data.len() as i64),
            ..Default::default()
        };
        if crate::audit::full() {
            details.before = Some(blake3::hash(&old_data).to_string());
            details.after = Some(blake3::hash(data).to_string());
            if self.audit.diff_enabled(old_data.len().max(data.len())) {
                details.diff = diff.clone();
            }
        }
        sqlx::query("INSERT INTO layer_entries(entry_id,layer_id,tenant_id,inode_id,path,change_type,size_delta,text_changes)
            VALUES(gen_random_uuid(),$1,$2,$3,$4,$5,$6,$7)
            ON CONFLICT(layer_id,path) DO UPDATE SET inode_id=excluded.inode_id,change_type=excluded.change_type,
            size_delta=excluded.size_delta,text_changes=excluded.text_changes,created_at=clock_timestamp()")
            .bind(layer).bind(tenant).bind(id).bind(path).bind(result.change_type).bind(result.size_delta).bind(diff)
            .execute(&mut *tx).await?;
        sqlx::query("UPDATE inodes SET size=$3,mtime=clock_timestamp(),ctime=clock_timestamp() WHERE tenant_id=$1 AND inode_id=$2")
            .bind(tenant).bind(id).bind(data.len() as i64).execute(&mut *tx).await?;
        Ok(details)
    }

    async fn read_file_internal(&self, inode_id: InodeId) -> FsResult<Vec<u8>> {
        let mut tx = self.pool.begin().await.map_err(anyhow::Error::from)?;
        sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY")
            .execute(&mut *tx)
            .await
            .map_err(anyhow::Error::from)?;
        let (layer,sealed):(LayerId,bool)=sqlx::query_as("SELECT c.current_layer_id,k.layer_id IS NOT NULL
            FROM tenant_current_layer c LEFT JOIN layer_checkpoints k ON k.tenant_id=c.tenant_id AND k.layer_id=c.current_layer_id
            WHERE c.tenant_id=$1").bind(self.tenant_id).fetch_one(&mut *tx).await.map_err(anyhow::Error::from)?;
        Ok(self.read_in(&mut tx, inode_id, layer, sealed).await?)
    }

    async fn read_in(
        &self,
        conn: &mut sqlx::PgConnection,
        inode_id: InodeId,
        layer: LayerId,
        sealed: bool,
    ) -> anyhow::Result<Vec<u8>> {
        let cow = CowHandler::new(self.pool, self.tenant_id, layer);
        let text = if sealed {
            cow.read_sealed(conn, inode_id, layer).await?
        } else {
            cow.read_text_in(conn, inode_id, layer).await?
        };
        if let Some(text) = text {
            return Ok(text.into_bytes());
        }
        let blocks = if sealed {
            sqlx::query_as::<_,DataBlock>("SELECT (item).* FROM csi_blocks WHERE snapshot_id=$3 AND (item).tenant_id=$1 AND (item).inode_id=$2 ORDER BY (item).block_index")
                .bind(self.tenant_id).bind(inode_id).bind(layer).fetch_all(conn).await?
        } else {
            sqlx::query_as::<_, DataBlock>(
                "SELECT * FROM data_blocks WHERE tenant_id=$1 AND inode_id=$2 ORDER BY block_index",
            )
            .bind(self.tenant_id)
            .bind(inode_id)
            .fetch_all(conn)
            .await?
        };
        let mut data = Vec::new();
        for (index, block) in blocks.into_iter().enumerate() {
            anyhow::ensure!(
                block.block_index as usize == index
                    && block.data.len() == block.size as usize
                    && crate::storage::block::compute_content_hash(&block.data)
                        == block.content_hash,
                "Corrupt binary block"
            );
            data.extend_from_slice(&block.data);
        }
        Ok(data)
    }

    pub async fn read_file(&self, path: &str) -> FsResult<Vec<u8>> {
        self.audit
            .run(self.tenant_id, "read", path, self.read_file_inner(path), |data| Details {
                read: Some(data.len() as i64),
                ..Default::default()
            })
            .await
    }
    async fn read_file_inner(&self, path: &str) -> FsResult<Vec<u8>> {
        if let Some(r) = mounts::run(self, path, Op::Read).await? {
            return Ok(r.bytes);
        }

        let inode = self.resolve_path(path).await?;

        if inode.inode_type != InodeType::File {
            return Err(FsError::IsDirectory(path.to_string()));
        }

        debug!(
            path = %path,
            inode_id = inode.inode_id,
            "Reading file"
        );

        self.read_file_internal(inode.inode_id).await
    }

    /// Move a regular file to an unused path, retaining its inode and contents.
    pub async fn rename_file(&self, from: &str, to: &str) -> FsResult<()> {
        self.audit
            .run(self.tenant_id, "rename", from, self.rename_file_inner(from, to), |_| Details {
                destination: Some(to.into()),
                ..Default::default()
            })
            .await
    }
    async fn rename_file_inner(&self, from: &str, to: &str) -> FsResult<()> {
        if mounts::run(self, from, Op::Rename(to)).await?.is_some() {
            return Ok(());
        }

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
        sqlx::query("UPDATE layer_entries SET path=$3 WHERE tenant_id=$1 AND layer_id=(SELECT current_layer_id FROM tenant_current_layer WHERE tenant_id=$1) AND inode_id=$2 AND path=$4")
            .bind(self.tenant_id).bind(inode.inode_id).bind(to).bind(from).execute(&mut *tx).await.map_err(anyhow::Error::from)?;
        crate::audit::persist(
            &mut tx,
            self.tenant_id,
            Details {
                destination: Some(to.into()),
                inode: Some(inode.inode_id),
                ..Default::default()
            },
        )
        .await?;
        tx.commit().await.map_err(anyhow::Error::from)?;
        Ok(())
    }

    pub async fn delete_file(&self, path: &str) -> FsResult<()> {
        self.audit
            .run(self.tenant_id, "delete", path, self.delete_file_inner(path), |_| {
                Details::default()
            })
            .await
    }
    async fn delete_file_inner(&self, path: &str) -> FsResult<()> {
        if mounts::run(self, path, Op::Delete(false)).await?.is_some() {
            return Ok(());
        }

        let inode = self.resolve_path(path).await?;

        if inode.inode_type == InodeType::Dir {
            return Err(FsError::IsDirectory(path.to_string()));
        }

        // The foreign key deletes blocks in the same statement as the inode.
        let inode_ops = InodeOperations::new(self.pool);
        inode_ops.delete(self.tenant_id, inode.inode_id).await?;

        Ok(())
    }

    pub async fn stat(&self, path: &str) -> FsResult<Inode> {
        self.audit
            .run(self.tenant_id, "stat", path, self.stat_inner(path), |i| Details {
                inode: Some(i.inode_id),
                ..Default::default()
            })
            .await
    }
    async fn stat_inner(&self, path: &str) -> FsResult<Inode> {
        self.resolve_path(path).await
    }

    pub async fn chmod(&self, path: &str, mode: i32) -> FsResult<()> {
        self.audit
            .run(self.tenant_id, "chmod", path, self.chmod_inner(path, mode), |_| {
                Details::default()
            })
            .await
    }
    async fn chmod_inner(&self, path: &str, mode: i32) -> FsResult<()> {
        if mounts::run(self, path, Op::Chmod(mode)).await?.is_some() {
            return Ok(());
        }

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
                    ctime: Some(crate::Timestamp::now()),
                },
            )
            .await?;

        Ok(())
    }

    pub async fn chown(&self, path: &str, uid: i32, gid: i32) -> FsResult<()> {
        self.audit
            .run(self.tenant_id, "chown", path, self.chown_inner(path, uid, gid), |_| {
                Details::default()
            })
            .await
    }
    async fn chown_inner(&self, path: &str, uid: i32, gid: i32) -> FsResult<()> {
        if mounts::run(self, path, Op::Chown(uid, gid)).await?.is_some() {
            return Ok(());
        }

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
                    ctime: Some(crate::Timestamp::now()),
                },
            )
            .await?;

        Ok(())
    }
}
