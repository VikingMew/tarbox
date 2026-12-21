mod layer;
mod mount;
mod publish;
mod snapshot;
use super::{
    config::mount_config::load,
    output::composition::{list, print},
};
use anyhow::{Context, Result, ensure};
use clap::{Args, Subcommand};
pub use layer::Layer;
pub use mount::Mount;
pub use publish::Publication;
pub use snapshot::Snapshot;
use sqlx::PgPool;
use std::{fs, path::PathBuf};
use tarbox::{
    composition::{
        catalog::{Catalog, Change, Publish},
        config::{MountConfig, describe},
    },
    storage::{
        LayerOperations, LayerRepository, MountEntryRepository, PublishedMountRepository,
        models::{mount_entry::*, published_mount::*},
    },
};
use uuid::Uuid;
pub async fn tenant(pool: &PgPool, name: &str) -> Result<Uuid> {
    sqlx::query_scalar("SELECT tenant_id FROM tenants WHERE tenant_id::text=$1 OR tenant_name=$1 ORDER BY (tenant_id::text=$1) DESC LIMIT 1")
 .bind(name).fetch_optional(pool).await?.context("Tenant not found")
}
async fn layer(c: &Catalog<'_>, m: Option<&str>, s: &str) -> Result<(String, Uuid)> {
    let rows=sqlx::query_as::<_,(String,Uuid)>("SELECT m.name,l.layer_id FROM layers l JOIN mount_entries m USING(tenant_id,mount_entry_id)
 WHERE l.tenant_id=$1 AND ($2::text IS NULL OR m.name=$2) AND (l.layer_id::text=$3 OR l.layer_name=$3)")
 .bind(c.tenant).bind(m).bind(s).fetch_all(c.pool).await?;
    ensure!(rows.len() == 1, "Missing or ambiguous layer");
    Ok(rows[0].clone())
}
pub async fn run(cmd: crate::Commands, url: &str, who: Option<String>) -> Result<()> {
    use crate::Commands::*;
    if let Mount { action: Some(self::Mount::Validate { config }), .. } = &cmd {
        println!("Valid configuration ({} mounts)", load(config)?.mounts.len());
        return Ok(());
    }
    let pool = PgPool::connect(url).await?;
    let t = match who {
        Some(w) => tenant(&pool, &w).await?,
        None if matches!(
            cmd,
            Layer(self::Layer::ListPublished { .. } | self::Layer::PublishInfo { .. })
        ) =>
        {
            Uuid::nil()
        }
        _ => anyhow::bail!("--tenant is required"),
    };
    let c = Catalog { pool: &pool, tenant: t };
    match cmd {
        Mount { action: Some(a), .. } => mount::mount(&c, a).await,
        Snapshot(s) => print(&c.snapshots(s.mount, &s.name, s.skip_unchanged).await?),
        Publish(p) | Layer(self::Layer::Publish(p)) => publish::publish(&c, p).await,
        Unpublish { mount } => c.unpublish(&mount).await,
        Layer(a) => layer::manage(&c, a).await,
        _ => unreachable!(),
    }
}
