//! Tenant-bound composition commands shared by HTTP and the local CLI.
use super::{ResolvedSource, SnapshotResult, config::describe, resolver::DefaultPathResolver};
use crate::storage::{
    models::{mount_entry::*, published_mount::*},
    *,
};
use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

pub struct Catalog<'a> {
    pub pool: &'a PgPool,
    pub tenant: Uuid,
}
#[derive(Deserialize)]
pub struct Publish {
    pub publish_name: String,
    pub description: Option<String>,
    pub target: String,
    pub layer_id: Option<Uuid>,
    pub scope: String,
    pub allowed_tenants: Option<Vec<Uuid>>,
}
#[derive(Deserialize, Default)]
pub struct Change {
    pub description: Option<String>,
    pub scope: Option<String>,
    pub allowed_tenants: Option<Vec<Uuid>>,
}
pub fn scope(kind: &str, allowed: Option<Vec<Uuid>>) -> Result<PublishScope> {
    match kind {
        "public" if allowed.as_ref().is_none_or(Vec::is_empty) => Ok(PublishScope::Public),
        "allow_list" => Ok(PublishScope::AllowList { tenants: allowed.unwrap_or_default() }),
        _ => anyhow::bail!("Invalid publication scope"),
    }
}
impl Catalog<'_> {
    pub fn mounts(&self) -> PgMountEntryRepository {
        PgMountEntryRepository::new(self.pool.clone())
    }
    pub fn pubs(&self) -> PgPublishedMountRepository {
        PgPublishedMountRepository::new(self.pool.clone())
    }
    pub async fn named(&self, name: &str) -> Result<MountEntry> {
        self.mounts().get_mount_entry_by_name(self.tenant, name).await?.context("Mount not found")
    }
    pub async fn owned(&self, id: Uuid) -> Result<MountEntry> {
        self.mounts()
            .get_mount_entry(id)
            .await?
            .filter(|m| m.tenant_id == self.tenant)
            .context("Mount not found")
    }
    pub async fn snapshots(
        &self,
        names: Vec<String>,
        label: &str,
        skip: bool,
    ) -> Result<Vec<SnapshotResult>> {
        ensure!(!label.trim().is_empty() && label.len() <= 255, "Invalid snapshot name");
        let names = if names.is_empty() {
            self.mounts()
                .list_mount_entries(self.tenant)
                .await?
                .into_iter()
                .filter(|m| m.enabled && m.current_layer_id.is_some())
                .map(|m| m.name)
                .collect()
        } else {
            names
        };
        LayerOperations::new(self.pool).batch_snapshot(self.tenant, &names, label, skip).await
    }
    pub async fn resolve(&self, path: &str) -> Result<Value> {
        let clean = super::io::clean(path)?;
        let r = DefaultPathResolver.resolve_stored(self.pool, self.tenant, clean.as_ref()).await?;
        let m = r.mount_entry;
        let (tenant, layer) = match r.source {
            ResolvedSource::Layer { tenant_id, layer_id, .. } => (Some(tenant_id), Some(layer_id)),
            ResolvedSource::WorkingLayer { .. } => (Some(self.tenant), m.current_layer_id),
            _ => (None, None),
        };
        Ok(
            json!({"path":clean,"resolved":{"mount_name":m.name,"mount_entry_id":m.mount_entry_id,"virtual_path":m.virtual_path,
 "source_type":describe(&m)["source_type"],"relative_path":r.relative_path,"mode":m.mode,"source_tenant_id":tenant,"source_layer_id":layer}}),
        )
    }
    pub async fn publish(&self, name: &str, req: Publish) -> Result<PublishedMount> {
        let m = self.named(name).await?;
        let target = match (req.target.as_str(), req.layer_id) {
            ("layer", Some(id)) => PublishTarget::Layer(id),
            ("working_layer", None) => PublishTarget::WorkingLayer,
            _ => anyhow::bail!("Invalid publication target"),
        };
        self.pubs()
            .publish_mount(PublishMountInput {
                mount_entry_id: m.mount_entry_id,
                target,
                scope: scope(&req.scope, req.allowed_tenants)?,
                publish_name: req.publish_name,
                description: req.description,
            })
            .await
    }
    pub async fn unpublish(&self, name: &str) -> Result<()> {
        let id = self.named(name).await?.mount_entry_id;
        ensure!(self.pubs().unpublish_mount(id).await?, "Publication not found");
        Ok(())
    }
    pub async fn withdraw_layer(&self, id: Uuid) -> Result<()> {
        let row=sqlx::query("DELETE FROM published_mounts p USING layers l
            WHERE p.tenant_id=$1 AND l.tenant_id=p.tenant_id AND l.mount_entry_id=p.mount_entry_id
            AND l.layer_id=$2 AND (p.layer_id=l.layer_id OR (p.target_type='working_layer' AND l.is_working))")
            .bind(self.tenant).bind(id).execute(self.pool).await?;
        ensure!(row.rows_affected() == 1, "Publication not found");
        Ok(())
    }
    pub async fn change(&self, p: &PublishedMount, c: Change) -> Result<PublishedMount> {
        ensure!(p.tenant_id == self.tenant, "Access denied");
        let scope = match c.scope.as_deref() {
            Some(k) => Some(scope(k, c.allowed_tenants)?),
            None => c.allowed_tenants.map(|tenants| PublishScope::AllowList { tenants }),
        };
        ensure!(scope.is_some() || c.description.is_some(), "Empty publication update");
        self.pubs()
            .update_publish(p.publish_id, UpdatePublishInput { description: c.description, scope })
            .await
    }
    pub async fn info(&self, p: &PublishedMount) -> Result<Value> {
        let owner = p.tenant_id == self.tenant;
        let allowed = match &p.scope {
            PublishScope::Public => None,
            PublishScope::AllowList { tenants } => {
                ensure!(owner || tenants.contains(&self.tenant), "Access denied");
                owner.then_some(tenants)
            }
        };
        let m =
            self.mounts().get_mount_entry(p.mount_entry_id).await?.context("Mount not found")?;
        ensure!(owner || m.enabled, "Access denied");
        let (target, layer) = match p.target {
            PublishTarget::Layer(id) => ("layer", Some(id)),
            PublishTarget::WorkingLayer => ("working_layer", None),
        };
        let details:Value=sqlx::query_scalar("SELECT jsonb_build_object('layer_id',layer_id,'layer_name',layer_name,'file_count',file_count,'total_size',total_size,'created_at',created_at) FROM layers WHERE layer_id=$1 AND mount_entry_id=$2")
 .bind(layer.or(m.current_layer_id)).bind(m.mount_entry_id).fetch_one(self.pool).await?;
        Ok(
            json!({"publish_id":p.publish_id,"mount_entry_id":p.mount_entry_id,"mount_name":m.name,"tenant_id":p.tenant_id,"publish_name":p.publish_name,
 "description":p.description,"target_type":target,"layer_id":layer,"scope":if matches!(p.scope,PublishScope::Public){"public"}else{"allow_list"},
 "allowed_tenants":allowed,"published_at":p.created_at,"layer_info":details}),
        )
    }
    pub async fn list(&self, filter: PublishedMountFilter) -> Result<Vec<Value>> {
        ensure!(matches!(filter.scope.as_deref(), None | Some("public" | "all")), "Invalid scope");
        let mut rows = vec![];
        for p in self.pubs().list_published_mounts(filter).await? {
            if p.tenant_id != self.tenant
                && self.pubs().resolve_published(&p.publish_name, self.tenant).await.is_err()
            {
                continue;
            }
            rows.push(self.info(&p).await?);
        }
        Ok(rows)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn public() {
        assert_eq!(scope("public", None).unwrap(), PublishScope::Public)
    }
    #[test]
    fn public_empty() {
        assert_eq!(scope("public", Some(vec![])).unwrap(), PublishScope::Public)
    }
    #[test]
    fn no_silent_public() {
        assert!(scope("public", Some(vec![Uuid::new_v4()])).is_err())
    }
    #[test]
    fn private_empty() {
        assert_eq!(scope("allow_list", None).unwrap(), PublishScope::AllowList { tenants: vec![] })
    }
    #[test]
    fn private_allowed() {
        let id = Uuid::new_v4();
        assert_eq!(
            scope("allow_list", Some(vec![id])).unwrap(),
            PublishScope::AllowList { tenants: vec![id] }
        )
    }
    #[test]
    fn unknown() {
        assert!(scope("any", None).is_err())
    }
    #[test]
    fn required_target() {
        assert!(
            serde_json::from_value::<Publish>(json!({"publish_name":"x","scope":"public"}))
                .is_err()
        )
    }
    #[test]
    fn required_scope() {
        assert!(
            serde_json::from_value::<Publish>(json!({"publish_name":"x","target":"working_layer"}))
                .is_err()
        )
    }
}
