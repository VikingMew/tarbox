use std::sync::Arc;
use tarbox::{
    csi::{
        ControllerService, SnapshotManager, TenantMapper,
        proto::{controller_server::Controller, *},
    },
    fs::FileSystem,
    storage::*,
    wasi::{OpenFlags, WasiAdapter, WasiConfig},
};
use tonic::Request;
use uuid::Uuid;

#[tokio::test]
async fn snapshot_quota_and_offset_isolation() -> anyhow::Result<()> {
    let pool = Box::leak(Box::new(sqlx::PgPool::connect(&std::env::var("DATABASE_URL")?).await?));
    sqlx::migrate!().run(&*pool).await?;
    let tenants = Arc::new(TenantOperations::new(pool));
    let layers = Arc::new(LayerOperations::new(pool));
    let mapper = Arc::new(TenantMapper::new(tenants.clone(), layers.clone()));
    let snapshots = Arc::new(SnapshotManager::new(layers.clone()));
    let controller = ControllerService::new(mapper.clone(), snapshots.clone(), tenants.clone());
    let first = mapper.create_tenant_from_pvc("a", &Uuid::new_v4().to_string(), 5).await?;
    let other = mapper.create_tenant_from_pvc("b", &Uuid::new_v4().to_string(), 6).await?;
    let fs = Arc::new(FileSystem::new(pool, first).await?);
    fs.create_file("/file").await?;
    fs.write_file("/file", b"abcde").await?;
    fs.create_file("/second").await?;
    assert!(fs.write_file("/second", b"x").await.is_err());
    let wasi = WasiAdapter::new(fs.clone(), first, WasiConfig::default());
    let fd = wasi.fd_open("/file", OpenFlags::read_write()).await?;
    wasi.fd_seek(fd, 1, 0)?;
    wasi.fd_write(fd, b"X").await?;
    assert_eq!(fs.read_file("/file").await?, b"aXcde");
    let snapshot = controller
        .create_snapshot(Request::new(CreateSnapshotRequest {
            name: "snapshot".into(),
            source_volume_id: first.to_string(),
            ..Default::default()
        }))
        .await?
        .into_inner()
        .snapshot
        .unwrap();
    assert_eq!(snapshot.size_bytes, 5);
    let id = Uuid::parse_str(&snapshot.snapshot_id)?;
    snapshots.delete_snapshot(other, id).await?;
    assert!(snapshots.get_snapshot(other, id).await?.is_none());
    assert!(snapshots.get_snapshot(first, id).await?.is_some());
    for bytes in [12, 8] {
        let actual = controller
            .controller_expand_volume(Request::new(ControllerExpandVolumeRequest {
                volume_id: first.to_string(),
                capacity_range: Some(CapacityRange { required_bytes: bytes, limit_bytes: 0 }),
                ..Default::default()
            }))
            .await?
            .into_inner();
        assert_eq!(actual.capacity_bytes, 12);
    }
    assert_eq!(tenants.get_by_id(other).await?.unwrap().quota_bytes, Some(6));
    assert_eq!(tenants.get_by_id(first).await?.unwrap().quota_bytes, Some(12));
    wasi.fd_seek(fd, 7, 0)?;
    wasi.fd_write(fd, b"Z").await?;
    let append = wasi.fd_open("/file", OpenFlags::write_only().with_append()).await?;
    wasi.fd_write(append, b"!").await?;
    assert_eq!(wasi.fd_seek(append, 0, 1)?, 9);
    assert_eq!(fs.read_file("/file").await?, b"aXcde\0\0Z!");
    assert_eq!(snapshots.list_snapshots(first).await?[0].total_size, 5);
    use tarbox::storage::tenant::VolumeSource;
    assert_eq!(mapper.volume_usage(&first.to_string()).await?, (12, 9));
    let restored =
        tenants.provision(Uuid::new_v4().to_string(), 12, Some(VolumeSource::Snapshot(id))).await?;
    let copied = tenants
        .provision(Uuid::new_v4().to_string(), 12, Some(VolumeSource::Volume(first)))
        .await?;
    let base = layers.get_current_layer(first).await?.unwrap();
    for target in [id, id, base] {
        controller
            .delete_snapshot(Request::new(DeleteSnapshotRequest {
                snapshot_id: target.to_string(),
                ..Default::default()
            }))
            .await?;
    }
    assert!(layers.get(first, id).await?.is_none());
    assert!(layers.get(first, base).await?.is_some());
    tenants.delete(first).await?;
    assert_eq!(FileSystem::new(pool, restored).await?.read_file("/file").await?, b"aXcde");
    assert_eq!(FileSystem::new(pool, copied).await?.read_file("/file").await?, b"aXcde\0\0Z!");
    tenants.delete(restored).await?;
    tenants.delete(copied).await?;
    tenants.delete(other).await?;
    pool.close().await;
    Ok(())
}
