use super::*;
#[derive(Subcommand)]
pub enum Layer {
    /// Browse authorized publications. Without a tenant only public items are shown.
    ListPublished {
        #[arg(long)]
        scope: Option<String>,
        #[arg(long)]
        owner: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Inspect a publication.
    PublishInfo { name: String },
    /// Update an owned publication.
    PublishUpdate {
        name: String,
        #[arg(long)]
        description: Option<String>,
        #[arg(long)]
        scope: Option<String>,
    },
    /// Grant one tenant access to an allow-list publication.
    PublishAllow { name: String, grantee: String },
    /// Revoke one tenant's access.
    PublishRevoke { name: String, grantee: String },
    /// Publish a specific layer UUID or a named mount.
    Publish(Publication),
    /// Withdraw the publication of a layer.
    Unpublish {
        #[arg(long)]
        layer: Uuid,
    },
}

pub(super) async fn manage(c: &Catalog<'_>, cmd: Layer) -> Result<()> {
    use self::Layer::*;
    let n = match &cmd {
        ListPublished { owner, scope, json } => {
            let owner_tenant_id =
                if let Some(o) = owner { Some(tenant(c.pool, o).await?) } else { None };
            return list(c, PublishedMountFilter { owner_tenant_id, scope: scope.clone() }, *json)
                .await;
        }
        Unpublish { layer: id } => return c.withdraw_layer(*id).await,
        PublishInfo { name }
        | PublishUpdate { name, .. }
        | PublishAllow { name, .. }
        | PublishRevoke { name, .. } => name,
        Publish(_) => unreachable!(),
    };
    let repo = c.pubs();
    let p = repo.get_published_by_name(n).await?.context("Publication not found")?;
    if matches!(cmd, PublishInfo { .. }) {
        return print(&c.info(&p).await?);
    }
    ensure!(p.tenant_id == c.tenant, "Access denied");
    let grant = matches!(cmd, PublishAllow { .. });
    match cmd {
        PublishUpdate { description, scope, .. } => {
            let row = c.change(&p, Change { description, scope, allowed_tenants: None }).await?;
            print(&c.info(&row).await?)
        }
        PublishAllow { grantee, .. } | PublishRevoke { grantee, .. } => {
            ensure!(
                matches!(p.scope, PublishScope::AllowList { .. }),
                "Not an allow-list publication"
            );
            let id = tenant(c.pool, &grantee).await?;
            if grant {
                repo.add_allowed_tenant(p.publish_id, id).await
            } else {
                repo.remove_allowed_tenant(p.publish_id, id).await
            }
        }
        _ => unreachable!(),
    }
}
