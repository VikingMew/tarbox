use anyhow::Result;
use async_trait::async_trait;
use sqlx::PgPool;
use uuid::Uuid;

use crate::types::{InodeId, TenantId};

use super::models::{CreateTenantInput, Tenant};
use super::traits::TenantRepository;

#[derive(Clone, Copy)]
pub enum VolumeSource {
    Volume(Uuid),
    Snapshot(Uuid),
}

pub struct TenantOperations<'a> {
    pool: &'a PgPool,
}

impl<'a> TenantOperations<'a> {
    pub(crate) async fn insert_tenant(
        tx: &mut sqlx::PgConnection,
        input: CreateTenantInput,
    ) -> Result<Tenant> {
        let tenant_id = Uuid::new_v4();

        // Create tenant first with a placeholder root_inode_id
        // We'll update it after creating the root inode
        sqlx::query(
            r#"
            INSERT INTO tenants (tenant_id, tenant_name, root_inode_id)
            VALUES ($1, $2, 0)
            "#,
        )
        .bind(tenant_id)
        .bind(&input.tenant_name)
        .execute(&mut *tx)
        .await?;

        // Create root inode (let BIGSERIAL generate the ID)
        let root_inode = sqlx::query_as::<_, (InodeId,)>(
            r#"
            INSERT INTO inodes (tenant_id, parent_id, name, inode_type, mode, uid, gid, size)
            VALUES ($1, NULL, $2, $3, $4, $5, $6, $7)
            RETURNING inode_id
            "#,
        )
        .bind(tenant_id)
        .bind("/")
        .bind("dir")
        .bind(0o755_i32)
        .bind(0_i32)
        .bind(0_i32)
        .bind(4096_i64)
        .fetch_one(&mut *tx)
        .await?;

        let root_inode_id = root_inode.0;

        // Update tenant with the actual root_inode_id
        let tenant = sqlx::query_as::<_, Tenant>(
            r#"
            UPDATE tenants
            SET root_inode_id = $2
            WHERE tenant_id = $1
            RETURNING tenant_id, tenant_name, root_inode_id, quota_bytes, created_at, updated_at
            "#,
        )
        .bind(tenant_id)
        .bind(root_inode_id)
        .fetch_one(&mut *tx)
        .await?;

        Ok(tenant)
    }

    pub async fn provision(
        &self,
        name: String,
        capacity: i64,
        source: Option<VolumeSource>,
    ) -> Result<Uuid> {
        anyhow::ensure!(capacity > 0, "Capacity must be positive");
        let mut tx = self.pool.begin().await?;
        let source_id = source.map(|s| match s {
            VolumeSource::Volume(id) | VolumeSource::Snapshot(id) => id,
        });
        if let Some((id, existing, quota)) = sqlx::query_as::<_, (Uuid, Option<Uuid>, Option<i64>)>(
            "SELECT tenant_id,csi_source,quota_bytes FROM tenants WHERE tenant_name=$1",
        )
        .bind(&name)
        .fetch_optional(&mut *tx)
        .await?
        {
            anyhow::ensure!(
                quota.is_some() && existing == source_id,
                "Existing tenant conflicts with requested volume"
            );
            return Ok(id);
        }
        let tenant =
            Self::insert_tenant(&mut tx, CreateTenantInput { tenant_name: name }).await?.tenant_id;
        sqlx::query("UPDATE tenants SET quota_bytes=$2,csi_source=$3 WHERE tenant_id=$1")
            .bind(tenant)
            .bind(capacity)
            .bind(source_id)
            .execute(&mut *tx)
            .await?;
        let base=sqlx::query_scalar::<_,Uuid>("INSERT INTO layers(tenant_id,layer_name,created_by) VALUES ($1,'base','csi-driver') RETURNING layer_id").bind(tenant).fetch_one(&mut *tx).await?;
        sqlx::query("INSERT INTO tenant_current_layer(tenant_id,current_layer_id) VALUES($1,$2)")
            .bind(tenant)
            .bind(base)
            .execute(&mut *tx)
            .await?;
        if let Some(source) = source {
            let snapshot = match source {
                VolumeSource::Volume(owner) => {
                    super::LayerOperations::capture(&mut tx, owner, &Uuid::new_v4().to_string())
                        .await?
                        .layer_id
                }
                VolumeSource::Snapshot(id) => id,
            };
            sqlx::query("SELECT clone_csi_contents($1,$2,$3)")
                .bind(snapshot)
                .bind(tenant)
                .bind(base)
                .execute(&mut *tx)
                .await?;
            if let VolumeSource::Volume(owner) = source {
                sqlx::query("DELETE FROM layers WHERE tenant_id=$1 AND layer_id=$2 AND snapshot_bytes IS NOT NULL").bind(owner).bind(snapshot).execute(&mut *tx).await?;
            }
        }
        tx.commit().await?;
        Ok(tenant)
    }
    pub(crate) fn pool(&self) -> &PgPool {
        self.pool
    }

    pub async fn usage(&self, tenant: Uuid) -> Result<(i64, i64)> {
        Ok(sqlx::query_as(
            "SELECT quota_bytes, (SELECT COALESCE(SUM(size),0)::bigint FROM inodes
             WHERE tenant_id=$1 AND inode_type='file') FROM tenants
             WHERE tenant_id=$1 AND quota_bytes IS NOT NULL",
        )
        .bind(tenant)
        .fetch_one(self.pool)
        .await?)
    }

    pub async fn expand_quota(&self, tenant: Uuid, bytes: i64) -> Result<Option<i64>> {
        anyhow::ensure!(bytes > 0, "Capacity must be positive");
        Ok(sqlx::query_scalar(
            "UPDATE tenants SET quota_bytes=GREATEST(quota_bytes,$2),updated_at=now()
            WHERE tenant_id=$1 AND quota_bytes IS NOT NULL RETURNING quota_bytes",
        )
        .bind(tenant)
        .bind(bytes)
        .fetch_optional(self.pool)
        .await?)
    }

    pub fn new(pool: &'a PgPool) -> Self {
        Self { pool }
    }
}

#[async_trait]
impl<'a> TenantRepository for TenantOperations<'a> {
    async fn create(&self, input: CreateTenantInput) -> Result<Tenant> {
        let mut tx = self.pool.begin().await?;
        let tenant = Self::insert_tenant(&mut tx, input).await?;
        tx.commit().await?;

        tracing::info!(
            tenant_id = %tenant.tenant_id,
            tenant_name = %tenant.tenant_name,
            root_inode_id = tenant.root_inode_id,
            "Created new tenant with root inode"
        );

        Ok(tenant)
    }

    async fn get_by_id(&self, tenant_id: TenantId) -> Result<Option<Tenant>> {
        let tenant = sqlx::query_as::<_, Tenant>(
            r#"
            SELECT tenant_id, tenant_name, root_inode_id, quota_bytes, created_at, updated_at
            FROM tenants
            WHERE tenant_id = $1
            "#,
        )
        .bind(tenant_id)
        .fetch_optional(self.pool)
        .await?;

        Ok(tenant)
    }

    async fn get_by_name(&self, tenant_name: &str) -> Result<Option<Tenant>> {
        let tenant = sqlx::query_as::<_, Tenant>(
            r#"
            SELECT tenant_id, tenant_name, root_inode_id, quota_bytes, created_at, updated_at
            FROM tenants
            WHERE tenant_name = $1
            "#,
        )
        .bind(tenant_name)
        .fetch_optional(self.pool)
        .await?;

        Ok(tenant)
    }

    async fn list(&self) -> Result<Vec<Tenant>> {
        let tenants = sqlx::query_as::<_, Tenant>(
            r#"
            SELECT tenant_id, tenant_name, root_inode_id, quota_bytes, created_at, updated_at
            FROM tenants
            ORDER BY created_at DESC
            "#,
        )
        .fetch_all(self.pool)
        .await?;

        Ok(tenants)
    }

    async fn delete(&self, tenant_id: TenantId) -> Result<bool> {
        let result = sqlx::query("DELETE FROM tenants WHERE tenant_id = $1")
            .bind(tenant_id)
            .execute(self.pool)
            .await?;

        let deleted = result.rows_affected() > 0;

        if deleted {
            tracing::info!(tenant_id = %tenant_id, "Deleted tenant");
        }

        Ok(deleted)
    }
}
