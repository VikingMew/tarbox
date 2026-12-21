use tarbox::{
    composition::{ResolvedSource, resolver::DefaultPathResolver},
    storage::{models::mount_entry::*, models::published_mount::*, *},
};
use uuid::Uuid;

#[tokio::test]
async fn published_chain_tracks_rotation_and_checks_access() -> anyhow::Result<()> {
    let pool = sqlx::PgPool::connect(&std::env::var("DATABASE_URL")?).await?;
    sqlx::migrate!().run(&pool).await?;
    let tenants = TenantOperations::new(&pool);
    let mounts = PgMountEntryRepository::new(pool.clone());
    let layers = LayerOperations::new(&pool);
    let publications = PgPublishedMountRepository::new(pool.clone());
    let create = || CreateTenantInput { tenant_name: Uuid::new_v4().to_string() };
    let owner = tenants.create(create()).await?.tenant_id;
    let reader = tenants.create(create()).await?.tenant_id;
    let entry = |name: &str, source| CreateMountEntry {
        name: name.into(),
        virtual_path: format!("/{name}").into(),
        source,
        mode: MountMode::ReadOnly,
        is_file: false,
        metadata: None,
    };
    let id = mounts
        .create_mount_entry(owner, entry("data", MountSource::WorkingLayer))
        .await?
        .mount_entry_id;
    assert!(layers.create_initial_layers(reader, id).await.is_err());
    let (_, working) = layers.create_initial_layers(owner, id).await?;
    let name = Uuid::new_v4().to_string();
    publications
        .publish_mount(PublishMountInput {
            mount_entry_id: id,
            publish_name: name.clone(),
            description: None,
            target: PublishTarget::WorkingLayer,
            scope: PublishScope::AllowList { tenants: vec![reader] },
        })
        .await?;
    assert!(publications.resolve_published(&name, Uuid::new_v4()).await.is_err());
    mounts
        .create_mount_entry(
            reader,
            entry("shared", MountSource::Published { publish_name: name, subpath: None }),
        )
        .await?;
    let resolver = DefaultPathResolver;
    let resolve = || resolver.resolve_stored(&pool, reader, "/shared/file".as_ref());
    assert!(
        matches!(resolve().await?.source,ResolvedSource::Layer{tenant_id,layer_id,..} if tenant_id==owner && layer_id==working.layer_id)
    );
    let next = layers.create_snapshot(id, "saved", None).await?;
    assert_eq!(next.parent_layer_id, Some(working.layer_id));
    assert!(
        matches!(resolve().await?.source,ResolvedSource::Layer{layer_id,..} if layer_id==next.layer_id)
    );
    let denied = mounts
        .create_mount_entry(
            reader,
            entry(
                "private",
                MountSource::Layer { source_mount_id: id, layer_id: None, subpath: None },
            ),
        )
        .await;
    assert!(denied.is_err());
    assert!(resolver.resolve_stored(&pool, reader, "/private/file".as_ref()).await.is_err());
    let fs = tarbox::fs::FileSystem::new(&pool, reader).await?;
    assert!(matches!(
        fs.read_file("/private/file").await,
        Err(tarbox::fs::FsError::PathNotFound(_))
    ));
    tenants.delete(reader).await?;
    tenants.delete(owner).await?;
    Ok(())
}
