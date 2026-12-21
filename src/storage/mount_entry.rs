use crate::Timestamp;
use anyhow::{Result, anyhow};
use async_trait::async_trait;
use sqlx::PgPool;
use std::path::Path;
use uuid::Uuid;

use super::models::mount_entry::{
    CreateMountEntry, MountEntry, MountMode, MountSource, UpdateMountEntry,
};
use super::traits::MountEntryRepository;
use crate::composition::resolver::{DefaultPathResolver, PathResolver};

pub struct PgMountEntryRepository {
    pool: PgPool,
}

impl PgMountEntryRepository {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    async fn insert(
        c: &mut sqlx::PgConnection,
        tenant_id: Uuid,
        input: CreateMountEntry,
        enabled: bool,
    ) -> Result<Uuid> {
        let mount_entry_id = Uuid::new_v4();
        let now = Timestamp::now();

        // Extract source fields
        let (
            source_type,
            host_path,
            source_mount_id,
            source_layer_id,
            source_subpath,
            source_publish_name,
        ) = match &input.source {
            MountSource::Host { path } => {
                ("host", Some(path.to_string_lossy().to_string()), None, None, None, None)
            }
            MountSource::Layer { source_mount_id, layer_id, subpath } => (
                "layer",
                None,
                Some(*source_mount_id),
                *layer_id,
                subpath.as_ref().map(|p| p.to_string_lossy().to_string()),
                None,
            ),
            MountSource::Published { publish_name, subpath } => (
                "published",
                None,
                None,
                None,
                subpath.as_ref().map(|p| p.to_string_lossy().to_string()),
                Some(publish_name.clone()),
            ),
            MountSource::WorkingLayer => ("working_layer", None, None, None, None, None),
        };

        sqlx::query(
            r#"
            INSERT INTO mount_entries (
                mount_entry_id, tenant_id, name, virtual_path, is_file,
                source_type, host_path, source_mount_id, source_layer_id,
                source_subpath, source_publish_name, mode, enabled,
                metadata, created_at, updated_at
            ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16)
            "#,
        )
        .bind(mount_entry_id)
        .bind(tenant_id)
        .bind(&input.name)
        .bind(input.virtual_path.to_string_lossy().to_string())
        .bind(input.is_file)
        .bind(source_type)
        .bind(host_path)
        .bind(source_mount_id)
        .bind(source_layer_id)
        .bind(source_subpath)
        .bind(source_publish_name)
        .bind(input.mode.as_str())
        .bind(enabled)
        .bind(&input.metadata)
        .bind(now)
        .bind(now)
        .execute(&mut *c)
        .await?;

        Ok(mount_entry_id)
    }

    /// Replace configuration atomically. Reapplying a name retains its chain
    /// and publications. Refuse implicit replacement of an existing source.
    pub async fn apply(
        &self,
        t: Uuid,
        entries: Vec<(CreateMountEntry, bool)>,
        replace: bool,
    ) -> Result<Vec<MountEntry>> {
        let mut tx = self.pool.begin().await?;
        sqlx::query("SELECT 1 FROM tenants WHERE tenant_id=$1 FOR NO KEY UPDATE")
            .bind(t)
            .fetch_one(&mut *tx)
            .await?;
        let names: Vec<_> = entries.iter().map(|(e, _)| e.name.clone()).collect();
        anyhow::ensure!(
            names.iter().collect::<std::collections::HashSet<_>>().len() == names.len(),
            "Duplicate mount name"
        );
        if replace {
            sqlx::query("DELETE FROM mount_entries WHERE tenant_id=$1 AND NOT(name=ANY($2))")
                .bind(t)
                .bind(&names)
                .execute(&mut *tx)
                .await?;
        }
        let mut existing = sqlx::query("SELECT * FROM mount_entries WHERE tenant_id=$1 FOR UPDATE")
            .bind(t)
            .fetch_all(&mut *tx)
            .await?
            .iter()
            .map(Self::row_to_mount_entry)
            .collect::<Result<Vec<_>>>()?;
        let mut out = vec![];
        for (e, enabled) in entries {
            crate::composition::config::validate(&e)?;
            let old = existing.iter().position(|m| m.name == e.name);
            let id = if let Some(i) = old {
                let m = existing.remove(i);
                anyhow::ensure!(
                    replace && e.source == m.source && e.is_file == m.is_file,
                    "Mount name or source conflict"
                );
                DefaultPathResolver.validate_no_conflict(&existing, &e.virtual_path, e.is_file)?;
                sqlx::query("UPDATE mount_entries SET mode=$2,virtual_path=$3,enabled=$4,metadata=$5,updated_at=now() WHERE mount_entry_id=$1")
                    .bind(m.mount_entry_id).bind(e.mode.as_str()).bind(e.virtual_path.to_string_lossy().as_ref()).bind(enabled).bind(e.metadata).execute(&mut *tx).await?;
                m.mount_entry_id
            } else {
                DefaultPathResolver.validate_no_conflict(&existing, &e.virtual_path, e.is_file)?;
                Self::insert(&mut tx, t, e, enabled).await?
            };
            let mounted = Self::ready(&mut tx, id).await?;
            existing.push(mounted.clone());
            out.push(mounted);
        }
        tx.commit().await?;
        Ok(out)
    }

    async fn ready(c: &mut sqlx::PgConnection, id: Uuid) -> Result<MountEntry> {
        let row = sqlx::query("SELECT * FROM mount_entries WHERE mount_entry_id=$1")
            .bind(id)
            .fetch_one(&mut *c)
            .await?;
        let mut m = Self::row_to_mount_entry(&row)?;
        if m.enabled {
            crate::composition::io::validate_source(c, &m).await?;
        }
        if (matches!(m.source, MountSource::WorkingLayer) || m.mode == MountMode::CopyOnWrite)
            && m.current_layer_id.is_none()
        {
            super::LayerOperations::initialize(c, m.tenant_id, id).await?;
            m.current_layer_id = sqlx::query_scalar(
                "SELECT current_layer_id FROM mount_entries WHERE mount_entry_id=$1",
            )
            .bind(id)
            .fetch_one(c)
            .await?;
        }
        Ok(m)
    }

    /// Convert database row to MountEntry
    pub(crate) fn row_to_mount_entry(row: &sqlx::postgres::PgRow) -> Result<MountEntry> {
        use sqlx::Row;

        let mount_entry_id: Uuid = row.try_get("mount_entry_id")?;
        let tenant_id: Uuid = row.try_get("tenant_id")?;
        let name: String = row.try_get("name")?;
        let virtual_path: String = row.try_get("virtual_path")?;
        let is_file: bool = row.try_get("is_file")?;
        let source_type: String = row.try_get("source_type")?;
        let mode_str: String = row.try_get("mode")?;
        let enabled: bool = row.try_get("enabled")?;
        let current_layer_id: Option<Uuid> = row.try_get("current_layer_id")?;
        let metadata: Option<serde_json::Value> = row.try_get("metadata")?;
        let created_at = row.try_get("created_at")?;
        let updated_at = row.try_get("updated_at")?;

        // Parse source
        let source = match source_type.as_str() {
            "host" => {
                let host_path: String = row.try_get("host_path")?;
                MountSource::Host { path: host_path.into() }
            }
            "layer" => {
                let source_mount_id: Uuid = row.try_get("source_mount_id")?;
                let layer_id: Option<Uuid> = row.try_get("source_layer_id")?;
                let subpath: Option<String> = row.try_get("source_subpath")?;
                MountSource::Layer { source_mount_id, layer_id, subpath: subpath.map(Into::into) }
            }
            "published" => {
                let publish_name: String = row.try_get("source_publish_name")?;
                let subpath: Option<String> = row.try_get("source_subpath")?;
                MountSource::Published { publish_name, subpath: subpath.map(Into::into) }
            }
            "working_layer" => MountSource::WorkingLayer,
            _ => return Err(anyhow!("Unknown source type: {}", source_type)),
        };

        // Parse mode
        let mode = MountMode::parse_mode(&mode_str)
            .ok_or_else(|| anyhow!("Invalid mode: {}", mode_str))?;

        Ok(MountEntry {
            mount_entry_id,
            tenant_id,
            name,
            virtual_path: virtual_path.into(),
            source,
            mode,
            is_file,
            enabled,
            current_layer_id,
            metadata,
            created_at,
            updated_at,
        })
    }
}

#[async_trait]
impl MountEntryRepository for PgMountEntryRepository {
    async fn create_mount_entry(
        &self,
        tenant_id: Uuid,
        input: CreateMountEntry,
    ) -> Result<MountEntry> {
        Ok(self.apply(tenant_id, vec![(input, true)], false).await?.remove(0))
    }

    async fn get_mount_entry(&self, mount_entry_id: Uuid) -> Result<Option<MountEntry>> {
        let row = sqlx::query("SELECT * FROM mount_entries WHERE mount_entry_id = $1")
            .bind(mount_entry_id)
            .fetch_optional(&self.pool)
            .await?;

        match row {
            Some(r) => Ok(Some(Self::row_to_mount_entry(&r)?)),
            None => Ok(None),
        }
    }

    async fn get_mount_entry_by_name(
        &self,
        tenant_id: Uuid,
        name: &str,
    ) -> Result<Option<MountEntry>> {
        let row = sqlx::query("SELECT * FROM mount_entries WHERE tenant_id = $1 AND name = $2")
            .bind(tenant_id)
            .bind(name)
            .fetch_optional(&self.pool)
            .await?;

        match row {
            Some(r) => Ok(Some(Self::row_to_mount_entry(&r)?)),
            None => Ok(None),
        }
    }

    async fn get_mount_entry_by_path(
        &self,
        tenant_id: Uuid,
        path: &Path,
    ) -> Result<Option<MountEntry>> {
        let row =
            sqlx::query("SELECT * FROM mount_entries WHERE tenant_id = $1 AND virtual_path = $2")
                .bind(tenant_id)
                .bind(path.to_string_lossy().to_string())
                .fetch_optional(&self.pool)
                .await?;

        match row {
            Some(r) => Ok(Some(Self::row_to_mount_entry(&r)?)),
            None => Ok(None),
        }
    }

    async fn list_mount_entries(&self, tenant_id: Uuid) -> Result<Vec<MountEntry>> {
        let rows = sqlx::query("SELECT * FROM mount_entries WHERE tenant_id = $1 ORDER BY name")
            .bind(tenant_id)
            .fetch_all(&self.pool)
            .await?;

        rows.iter().map(Self::row_to_mount_entry).collect()
    }

    async fn update_mount_entry(
        &self,
        mount_entry_id: Uuid,
        input: UpdateMountEntry,
    ) -> Result<MountEntry> {
        let mut tx = self.pool.begin().await?;
        let row=sqlx::query("UPDATE mount_entries SET mode=coalesce($2,mode),enabled=coalesce($3,enabled),metadata=coalesce($4,metadata),updated_at=clock_timestamp() WHERE mount_entry_id=$1 RETURNING *")
        .bind(mount_entry_id).bind(input.mode.map(|v|v.as_str())).bind(input.enabled).bind(input.metadata).fetch_one(&mut *tx).await?;
        let m = Self::row_to_mount_entry(&row)?;
        crate::composition::config::mode(&m.source, m.mode)?;
        let m = Self::ready(&mut tx, mount_entry_id).await?;
        tx.commit().await?;
        Ok(m)
    }

    async fn delete_mount_entry(&self, mount_entry_id: Uuid) -> Result<bool> {
        let result = sqlx::query("DELETE FROM mount_entries WHERE mount_entry_id = $1")
            .bind(mount_entry_id)
            .execute(&self.pool)
            .await?;

        Ok(result.rows_affected() > 0)
    }

    async fn set_mount_entries(
        &self,
        tenant_id: Uuid,
        entries: Vec<CreateMountEntry>,
    ) -> Result<Vec<MountEntry>> {
        self.apply(tenant_id, entries.into_iter().map(|e| (e, true)).collect(), true).await
    }

    async fn check_path_conflict(
        &self,
        tenant_id: Uuid,
        path: &Path,
        is_file: bool,
        exclude_id: Option<Uuid>,
    ) -> Result<bool> {
        let existing = self.list_mount_entries(tenant_id).await?;

        // Filter out excluded entry
        let filtered: Vec<_> = if let Some(id) = exclude_id {
            existing.into_iter().filter(|e| e.mount_entry_id != id).collect()
        } else {
            existing
        };

        let resolver = DefaultPathResolver::new();
        match resolver.validate_no_conflict(&filtered, path, is_file) {
            Ok(_) => Ok(false),
            Err(_) => Ok(true),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_mount_mode_parsing() {
        assert_eq!(MountMode::parse_mode("ro"), Some(MountMode::ReadOnly));
        assert_eq!(MountMode::parse_mode("rw"), Some(MountMode::ReadWrite));
        assert_eq!(MountMode::parse_mode("cow"), Some(MountMode::CopyOnWrite));
        assert_eq!(MountMode::parse_mode("invalid"), None);
    }
}
