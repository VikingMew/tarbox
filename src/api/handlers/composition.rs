use crate::api::{
    App, File, Json, Path, Query, State, StatusCode, Uuid, dto::composition::*, error::Error,
};
use crate::composition::{catalog::Catalog, config::describe};
use crate::storage::{
    models::{mount_entry::*, published_mount::*},
    *,
};
use anyhow::Context;
use serde_json::{Value, json};
type Reply = Result<Json<Value>, Error>;
fn catalog(s: &App, t: Uuid) -> anyhow::Result<Catalog<'_>> {
    anyhow::ensure!(t == s.tenant, "Access denied");
    Ok(Catalog { pool: &s.pool, tenant: t })
}
fn mounts(t: Uuid, rows: &[MountEntry]) -> Json<Value> {
    Json(
        json!({"tenant_id":t,"mounts_created":rows.len(),"mounts":rows.iter().map(describe).collect::<Vec<_>>()}),
    )
}
pub(in crate::api) async fn list(State(s): State<App>, Path(t): Path<Uuid>) -> Reply {
    Ok(mounts(t, &catalog(&s, t)?.mounts().list_mount_entries(t).await?))
}
pub(in crate::api) async fn set(
    State(s): State<App>,
    Path(t): Path<Uuid>,
    Json(config): Json<MountConfig>,
) -> Reply {
    let c = catalog(&s, t)?;
    Ok(mounts(t, &config.apply(c.pool, t, true).await?))
}
pub(in crate::api) async fn add(
    State(s): State<App>,
    Path(t): Path<Uuid>,
    Json(entry): Json<Entry>,
) -> Reply {
    let c = catalog(&s, t)?;
    let rows = MountConfig { mounts: vec![entry] }.apply(c.pool, t, false).await?;
    Ok(Json(describe(&rows[0])))
}
pub(in crate::api) async fn export(State(s): State<App>, Path(t): Path<Uuid>) -> Reply {
    let c = catalog(&s, t)?;
    let rows = c.mounts().list_mount_entries(t).await?;
    let tenant = TenantOperations::new(c.pool).get_by_id(t).await?.context("Tenant not found")?;
    Ok(Json(
        json!({"tenant_id":t,"tenant_name":tenant.tenant_name,"exported_at":crate::Timestamp::now(),"mounts":MountConfig::export(&rows).mounts}),
    ))
}
pub(in crate::api) async fn change(
    s: App,
    (t, id): (Uuid, Uuid),
    patch: UpdateMountEntry,
) -> Reply {
    let c = catalog(&s, t)?;
    c.owned(id).await?;
    Ok(Json(describe(&c.mounts().update_mount_entry(id, patch).await?)))
}
pub(in crate::api) async fn edit(
    State(s): State<App>,
    Path(ids): Path<(Uuid, Uuid)>,
    Json(p): Json<UpdateMountEntry>,
) -> Reply {
    change(s, ids, p).await
}
pub(in crate::api) async fn enable(State(s): State<App>, Path(ids): Path<(Uuid, Uuid)>) -> Reply {
    change(s, ids, UpdateMountEntry { enabled: Some(true), ..Default::default() }).await
}
pub(in crate::api) async fn disable(State(s): State<App>, Path(ids): Path<(Uuid, Uuid)>) -> Reply {
    change(s, ids, UpdateMountEntry { enabled: Some(false), ..Default::default() }).await
}
pub(in crate::api) async fn remove(
    State(s): State<App>,
    Path((t, id)): Path<(Uuid, Uuid)>,
) -> Result<StatusCode, Error> {
    let c = catalog(&s, t)?;
    c.owned(id).await?;
    c.mounts().delete_mount_entry(id).await?;
    Ok(StatusCode::NO_CONTENT)
}
pub(in crate::api) async fn snapshot(
    State(s): State<App>,
    Path((t, n)): Path<(Uuid, String)>,
    Json(p): Json<Snapshot>,
) -> Reply {
    let c = catalog(&s, t)?;
    let id = c.named(&n).await?.mount_entry_id;
    if p.name.trim().is_empty() || p.name.len() > 255 {
        return Err(anyhow::anyhow!("Invalid snapshot name").into());
    }
    let layers = LayerOperations::new(c.pool);
    let new = layers.create_snapshot(id, &p.name, p.description).await?;
    let saved = layers
        .get(t, new.parent_layer_id.context("No snapshot")?)
        .await?
        .context("Snapshot not found")?;
    Ok(Json(
        json!({"layer_id":saved.layer_id,"mount_entry_id":id,"mount_name":n,"name":saved.layer_name,"created_at":saved.created_at,"parent_layer_id":saved.parent_layer_id,"working_layer_id":new.layer_id}),
    ))
}
pub(in crate::api) async fn restore(
    State(s): State<App>,
    Path((t, n)): Path<(Uuid, String)>,
    Json(p): Json<Restore>,
) -> Reply {
    let c = catalog(&s, t)?;
    Ok(Json(json!(LayerOperations::new(c.pool).restore_mount(t, &n, p.layer_id).await?)))
}
pub(in crate::api) async fn batch(
    State(s): State<App>,
    Path(t): Path<Uuid>,
    Json(p): Json<Snapshot>,
) -> Reply {
    let rows = catalog(&s, t)?.snapshots(p.mounts, &p.name, p.skip_unchanged).await?;
    Ok(Json(json!({"snapshots":rows})))
}
pub(in crate::api) async fn publish(
    State(s): State<App>,
    Path((t, n)): Path<(Uuid, String)>,
    Json(p): Json<Publish>,
) -> Reply {
    let c = catalog(&s, t)?;
    let published = c.publish(&n, p).await?;
    Ok(Json(c.info(&published).await?))
}
pub(in crate::api) async fn unpublish(
    State(s): State<App>,
    Path((t, n)): Path<(Uuid, String)>,
) -> Result<StatusCode, Error> {
    catalog(&s, t)?.unpublish(&n).await?;
    Ok(StatusCode::NO_CONTENT)
}
pub(in crate::api) async fn own(State(s): State<App>, Path(t): Path<Uuid>) -> Reply {
    let rows = catalog(&s, t)?
        .list(PublishedMountFilter { owner_tenant_id: Some(t), scope: None })
        .await?;
    Ok(Json(json!({"tenant_id":t,"published_mounts":rows})))
}
pub(in crate::api) async fn all(
    State(s): State<App>,
    Query(f): Query<PublishedMountFilter>,
) -> Reply {
    let rows = catalog(&s, s.tenant)?.list(f).await?;
    Ok(Json(json!({"published_layers":rows})))
}
pub(in crate::api) async fn info(State(s): State<App>, Path(n): Path<String>) -> Reply {
    let c = catalog(&s, s.tenant)?;
    let p = c.pubs().get_published_by_name(&n).await?.context("Publication not found")?;
    Ok(Json(c.info(&p).await?))
}
pub(in crate::api) async fn update(
    State(s): State<App>,
    Path((t, id)): Path<(Uuid, Uuid)>,
    Json(req): Json<Change>,
) -> Reply {
    let c = catalog(&s, t)?;
    let l = LayerOperations::new(c.pool).get(t, id).await?.context("Layer not found")?;
    let p = c
        .pubs()
        .get_publish_info(l.mount_entry_id.context("Mount not found")?)
        .await?
        .filter(|p| match p.target {
            PublishTarget::Layer(target) => target == id,
            PublishTarget::WorkingLayer => l.is_working,
        })
        .context("Publication not found")?;
    let row = c.change(&p, req).await?;
    Ok(Json(c.info(&row).await?))
}
pub(in crate::api) async fn resolve(
    State(s): State<App>,
    Path(t): Path<Uuid>,
    Query(q): Query<File>,
) -> Reply {
    Ok(Json(catalog(&s, t)?.resolve(&q.path).await?))
}

pub(in crate::api) async fn publish_layer(
    State(s): State<App>,
    Path((t, id)): Path<(Uuid, Uuid)>,
    Json(req): Json<LayerPublication>,
) -> Reply {
    let c = catalog(&s, t)?;
    let l = LayerOperations::new(c.pool).get(t, id).await?.context("Layer not found")?;
    let m = c.owned(l.mount_entry_id.context("Mount not found")?).await?;
    let p = c
        .publish(
            &m.name,
            Publish {
                publish_name: req.publish_name,
                description: req.description,
                scope: req.scope,
                allowed_tenants: req.allowed_tenants,
                target: if l.is_working { "working_layer" } else { "layer" }.into(),
                layer_id: (!l.is_working).then_some(id),
            },
        )
        .await?;
    Ok(Json(c.info(&p).await?))
}
pub(in crate::api) async fn withdraw(
    State(s): State<App>,
    Path((t, id)): Path<(Uuid, Uuid)>,
) -> Result<StatusCode, Error> {
    catalog(&s, t)?.withdraw_layer(id).await?;
    Ok(StatusCode::NO_CONTENT)
}
pub(in crate::api) async fn mount_layers(
    State(s): State<App>,
    Path((t, n)): Path<(Uuid, String)>,
) -> Reply {
    let c = catalog(&s, t)?;
    let m = c.named(&n).await?;
    let rows = LayerOperations::new(c.pool).get_mount_layers(m.mount_entry_id).await?;
    Ok(Json(
        json!({"mount_entry_id":m.mount_entry_id,"current_layer_id":m.current_layer_id,"layers":rows}),
    ))
}
