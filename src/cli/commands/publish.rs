use super::*;
#[derive(Args)]
pub struct Publication {
    #[command(subcommand)]
    action: Option<PublicationAction>,
    #[arg(long, short)]
    mount: Option<String>,
    #[arg(long,value_parser=["layer","working_layer"])]
    target: Option<String>,
    #[arg(long)]
    layer: Option<String>,
    #[arg(long)]
    name: Option<String>,
    #[arg(long)]
    description: Option<String>,
    #[arg(long,default_value="public",value_parser=["public","allow_list"])]
    scope: String,
    #[arg(long, value_delimiter = ',')]
    allow: Vec<String>,
}
#[derive(Subcommand)]
enum PublicationAction {
    /// Show this tenant's publications.
    List {
        #[arg(long)]
        json: bool,
    },
}
pub(super) async fn publish(c: &Catalog<'_>, p: Publication) -> Result<()> {
    if let Some(PublicationAction::List { json }) = p.action {
        return list(
            c,
            PublishedMountFilter { scope: None, owner_tenant_id: Some(c.tenant) },
            json,
        )
        .await;
    }
    let mut ids = vec![];
    for n in p.allow {
        ids.push(tenant(c.pool, &n).await?)
    }
    let (m, layer_id) = if let Some(id) = p.layer {
        let (n, l) = layer(c, p.mount.as_deref(), &id).await?;
        (n, Some(l))
    } else {
        (p.mount.context("Provide --mount or --layer")?, None)
    };
    let target = p.target.unwrap_or_else(|| {
        if layer_id.is_some() { "layer".into() } else { "working_layer".into() }
    });
    let publication = c
        .publish(
            &m,
            Publish {
                publish_name: p.name.context("--name required")?,
                description: p.description,
                target,
                layer_id,
                scope: p.scope,
                allowed_tenants: Some(ids),
            },
        )
        .await?;
    print(&c.info(&publication).await?)
}
