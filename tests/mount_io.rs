use sqlx::PgPool;
use tarbox::{
    fs::{FileSystem, FsError},
    storage::{models::mount_entry::*, models::published_mount::*, *},
};
use uuid::Uuid;
async fn tenant(p: &PgPool) -> anyhow::Result<Uuid> {
    Ok(TenantOperations::new(p)
        .create(CreateTenantInput { tenant_name: Uuid::new_v4().to_string() })
        .await?
        .tenant_id)
}
fn mount(name: &str, source: MountSource, mode: MountMode) -> CreateMountEntry {
    CreateMountEntry {
        name: name.into(),
        virtual_path: format!("/{name}").into(),
        source,
        mode,
        is_file: false,
        metadata: None,
    }
}
fn work(name: &str) -> CreateMountEntry {
    mount(name, MountSource::WorkingLayer, MountMode::ReadWrite)
}
async fn setup(p: &PgPool) -> anyhow::Result<(FileSystem<'_>, Uuid, Vec<MountEntry>)> {
    let t = tenant(p).await?;
    let fs = FileSystem::new(p, t).await?;
    let rows = PgMountEntryRepository::new(p.clone())
        .set_mount_entries(t, vec![work("a"), work("b")])
        .await?;
    Ok((fs, t, rows))
}
#[sqlx::test]
async fn tree_and_restore(p: PgPool) -> anyhow::Result<()> {
    let (fs, t, rows) = setup(&p).await?;
    assert_eq!(fs.list_directory("/").await?.len(), 2);
    fs.create_directory("/a/d").await?;
    fs.create_file("/a/d/f").await?;
    fs.write_file("/a/d/f", b"v1").await?;
    assert_eq!(fs.list_directory("/a/d").await?[0].size, 2);
    assert!(fs.read_file("/b/d/f").await.is_err());
    let layers = LayerOperations::new(&p);
    let names = ["a".into(), "b".into()];
    let x = layers.batch_snapshot(t, &names, "snap", false).await?;
    assert_eq!(x.len(), 2);
    let id = rows[0].current_layer_id.unwrap();
    assert!(x.iter().any(|s| s.layer_id == Some(id)));
    assert!(layers.batch_snapshot(t, &names, "empty", true).await?.iter().all(|s| s.skipped));
    fs.write_file("/a/d/f", b"v2").await?;
    fs.rename_file("/a/d", "/a/moved").await?;
    assert_eq!(fs.read_checkpoint("/a/d/f", id).await?, b"v1");
    assert_eq!(fs.read_file("/a/moved/f").await?, b"v2");
    fs.delete_file("/a/moved/f").await?;
    fs.remove_directory("/a/moved").await?;
    layers.restore_mount(t, "a", id).await?;
    assert_eq!(fs.read_file("/a/d/f").await?, b"v1");
    assert!(layers.restore_mount(t, "b", id).await.is_err());
    Ok(())
}
#[sqlx::test]
async fn publication_cow(p: PgPool) -> anyhow::Result<()> {
    let (fs, _, rows) = setup(&p).await?;
    let t = tenant(&p).await?;
    let pubrepo = PgPublishedMountRepository::new(p.clone());
    let id = rows[0].mount_entry_id;
    let published = pubrepo
        .publish_mount(PublishMountInput {
            mount_entry_id: id,
            publish_name: "live".into(),
            description: None,
            target: PublishTarget::WorkingLayer,
            scope: PublishScope::AllowList { tenants: vec![t] },
        })
        .await?;
    let src = MountSource::Published { publish_name: "live".into(), subpath: Some("/dir".into()) };
    fs.create_directory("/a/dir").await?;
    fs.create_file("/a/dir/file").await?;
    fs.write_file("/a/dir/file", b"original").await?;
    PgMountEntryRepository::new(p.clone())
        .set_mount_entries(
            t,
            vec![
                mount("ro", src.clone(), MountMode::ReadOnly),
                mount("cow", src, MountMode::CopyOnWrite),
            ],
        )
        .await?;
    let reader = FileSystem::new(&p, t).await?;
    assert_eq!(reader.read_file("/cow/file").await?, b"original");
    assert!(matches!(reader.write_file("/ro/file", b"x").await, Err(FsError::ReadOnly)));
    reader.write_file("/cow/file", b"private").await?;
    assert_eq!(fs.read_file("/a/dir/file").await?, b"original");
    LayerOperations::new(&p).create_snapshot(id, "frozen", None).await?;
    fs.write_file("/a/dir/file", b"next").await?;
    assert_eq!(reader.read_file("/ro/file").await?, b"next");
    assert_eq!(reader.read_file("/cow/file").await?, b"private");
    reader.delete_file("/cow/file").await?;
    assert!(reader.read_file("/cow/file").await.is_err());
    assert!(reader.list_directory("/cow").await?.is_empty());
    pubrepo.remove_allowed_tenant(published.publish_id, t).await?;
    assert!(matches!(reader.read_file("/ro/file").await, Err(FsError::Denied)));
    Ok(())
}
#[sqlx::test]
async fn boundaries(p: PgPool) -> anyhow::Result<()> {
    let (fs, t, rows) = setup(&p).await?;
    fs.create_file("/a/file").await?;
    fs.write_file("/a/file", b"abc").await?;
    assert!(matches!(fs.rename_file("/a/file", "/b/file").await, Err(FsError::CrossDevice)));
    fs.copy_file("/a/file", "/b/file").await?;
    assert_eq!(fs.read_file("/b/file").await?, b"abc");
    let repo = PgMountEntryRepository::new(p.clone());
    repo.set_mount_entries(t, vec![work("a"), work("b")]).await?;
    assert_eq!(fs.read_file("/a/file").await?, b"abc");
    assert!(fs.read_file("/a/../b/file").await.is_err());
    for m in rows {
        repo.update_mount_entry(
            m.mount_entry_id,
            UpdateMountEntry { enabled: Some(false), ..Default::default() },
        )
        .await?;
    }
    assert!(fs.list_directory("/").await?.is_empty());
    assert!(fs.create_file("/escape").await.is_err());
    Ok(())
}

#[sqlx::test]
async fn frozen_cow_lower(p: PgPool) -> anyhow::Result<()> {
    let (fs, t, rows) = setup(&p).await?;
    let repo = PgMountEntryRepository::new(p.clone());
    fs.create_file("/a/original").await?;
    fs.write_file("/a/original", b"first").await?;
    let src = MountSource::Layer {
        source_mount_id: rows[0].mount_entry_id,
        layer_id: None,
        subpath: None,
    };
    let m = repo.create_mount_entry(t, mount("c", src, MountMode::CopyOnWrite)).await?;
    let layers = LayerOperations::new(&p);
    layers.create_snapshot(m.mount_entry_id, "old", None).await?;
    fs.write_file("/a/original", b"updated").await?;
    let old = m.current_layer_id.unwrap();
    assert_eq!(fs.read_file("/c/original").await?, b"updated");
    assert_eq!(fs.read_checkpoint("/c/original", old).await?, b"first");
    layers.restore_mount(t, "c", old).await?;
    assert_eq!(fs.read_file("/c/original").await?, b"first");
    assert_eq!(fs.read_file("/a/original").await?, b"updated");
    Ok(())
}

macro_rules! chain {
    ($test:ident,|$fs:ident,$p:ident,$t:ident,$m:ident,$layers:ident|$body:block) => {
        #[sqlx::test]
        async fn $test($p: PgPool) -> anyhow::Result<()> {
            let ($fs, $t, $m) = setup(&$p).await?;
            let $layers = LayerOperations::new(&$p);
            $body;
            Ok(())
        }
    };
}
chain!(initial_chain, |_fs, _p, _t, m, l| {
    let rows = l.get_mount_layers(m[0].mount_entry_id).await?;
    assert_eq!(rows.len(), 2);
    assert!(rows[0].is_readonly);
    assert_eq!(rows[1].parent_layer_id, Some(rows[0].layer_id));
    assert_eq!(Some(rows[1].layer_id), m[0].current_layer_id);
});
chain!(by_path, |_fs, p, t, m, _l| {
    let repo = PgMountEntryRepository::new(p.clone());
    assert_eq!(
        repo.get_mount_entry_by_path(t, "/a".as_ref()).await?.unwrap().mount_entry_id,
        m[0].mount_entry_id
    );
    assert!(!repo.check_path_conflict(t, "/a".as_ref(), false, Some(m[0].mount_entry_id)).await?);
    assert!(repo.check_path_conflict(t, "/a/n".as_ref(), true, None).await?);
});
chain!(cascade, |_fs, p, _t, m, l| {
    let id = m[0].mount_entry_id;
    l.create_snapshot(id, "s", None).await?;
    PgMountEntryRepository::new(p.clone()).delete_mount_entry(id).await?;
    assert!(l.get_mount_layers(id).await?.is_empty());
});
chain!(only_touched_mount_dirty, |fs, _p, _t, m, l| {
    fs.create_directory("/a/new").await?;
    for (idx, row) in m.iter().enumerate() {
        let layer = l.get_working_layer(row.mount_entry_id).await?.unwrap();
        assert_eq!(layer.file_count, if idx == 0 { 1 } else { 0 });
    }
});
chain!(multiple_snapshots, |fs, _p, _t, m, l| {
    fs.create_file("/a/a").await?;
    for n in 0..4 {
        fs.write_file("/a/a", &[n]).await?;
        l.create_snapshot(m[0].mount_entry_id, &format!("v{n}"), None).await?;
    }
    for row in l.get_mount_layers(m[0].mount_entry_id).await? {
        if let Some(n) = row.layer_name.strip_prefix('v') {
            assert_eq!(fs.read_checkpoint("/a/a", row.layer_id).await?, vec![n.parse::<u8>()?]);
        }
    }
});
chain!(skip_after_delete, |fs, _p, t, m, l| {
    fs.create_file("/a/a").await?;
    l.create_snapshot(m[0].mount_entry_id, "first", None).await?;
    fs.delete_file("/a/a").await?;
    let rows = l.batch_snapshot(t, &["a".into()], "second", true).await?;
    assert!(!rows[0].skipped);
    assert!(fs.read_file("/a/a").await.is_err());
});
chain!(abort_mid_batch, |_fs, _p, t, mut_rows, l| {
    let mut rows = mut_rows;
    rows.sort_by_key(|m| m.mount_entry_id);
    l.create_snapshot(rows[1].mount_entry_id, "reserved", None).await?;
    assert!(l.batch_snapshot(t, &["a".into(), "b".into()], "reserved", false).await.is_err());
    assert_eq!(l.get_mount_layers(rows[0].mount_entry_id).await?.len(), 2);
});
chain!(repeated_selection, |_fs, _p, t, _m, l| {
    assert!(l.batch_snapshot(t, &["b".into(), "b".into()], "double", false).await.is_err());
});
chain!(disable_snapshot, |_fs, p, _t, m, l| {
    let id = m[0].mount_entry_id;
    PgMountEntryRepository::new(p.clone())
        .update_mount_entry(id, UpdateMountEntry { enabled: Some(false), ..Default::default() })
        .await?;
    assert!(l.create_snapshot(id, "blocked", None).await.is_err());
});
chain!(quota_rollback, |fs, p, t, m, l| {
    sqlx::query("UPDATE tenants SET quota_bytes=4 WHERE tenant_id=$1").bind(t).execute(&p).await?;
    fs.create_file("/a/f").await?;
    fs.write_file("/a/f", b"1234").await?;
    l.create_snapshot(m[0].mount_entry_id, "high", None).await?;
    fs.create_file("/b/f").await?;
    assert!(fs.write_file("/b/f", b"5").await.is_err());
    assert!(fs.read_file("/b/f").await?.is_empty());
});
chain!(per_mount_metadata, |fs, _p, _t, m, l| {
    fs.create_file("/a/file").await?;
    fs.write_file("/a/file", b"original").await?;
    l.create_snapshot(m[0].mount_entry_id, "s", None).await?;
    fs.chmod("/a/file", 0o600).await?;
    fs.chown("/a/file", 42, 43).await?;
    let st = fs.stat("/a/file").await?;
    assert_eq!((st.mode, st.uid, st.gid), (0o600, 42, 43));
    assert_eq!(fs.read_file("/a/file").await?, b"original");
});
chain!(wasi, |fs, _p, t, _m, _l| {
    use tarbox::wasi::*;
    fs.create_file("/a/f").await?;
    let adapter = WasiAdapter::new(std::sync::Arc::new(fs), t, WasiConfig::default());
    let fd = adapter.fd_open("/a/f", OpenFlags::read_write()).await?;
    adapter.fd_write(fd, b"work").await?;
    adapter.fd_seek(fd, 0, 0)?;
    let mut buf = [0; 4];
    adapter.fd_read(fd, &mut buf).await?;
    assert_eq!(&buf, b"work");
});
chain!(published_fixed, |fs, p, _t, m, l| {
    let t = tenant(&p).await?;
    let id = m[0].mount_entry_id;
    fs.create_file("/a/f").await?;
    fs.write_file("/a/f", b"pinned").await?;
    let head = l.create_snapshot(id, "pinned", None).await?.parent_layer_id.unwrap();
    let pubs = PgPublishedMountRepository::new(p.clone());
    pubs.publish_mount(PublishMountInput {
        mount_entry_id: id,
        publish_name: "fixed".into(),
        description: None,
        target: PublishTarget::Layer(head),
        scope: PublishScope::Public,
    })
    .await?;
    let src = MountSource::Published { publish_name: "fixed".into(), subpath: Some("f".into()) };
    let mut e = mount("alias", src, MountMode::ReadOnly);
    e.is_file = true;
    PgMountEntryRepository::new(p.clone()).create_mount_entry(t, e).await?;
    let other = FileSystem::new(&p, t).await?;
    fs.write_file("/a/f", b"live").await?;
    assert_eq!(other.read_file("/alias").await?, b"pinned");
    let meta: serde_json::Value = sqlx::query_scalar(
        "SELECT metadata FROM audit_logs WHERE tenant_id=$1 AND operation='read'",
    )
    .bind(t)
    .fetch_one(&p)
    .await?;
    assert_eq!(meta["mount"]["source_layer_id"], head.to_string());
    pubs.unpublish_mount(id).await?;
    assert!(matches!(other.read_file("/alias").await, Err(FsError::Denied)));
});
chain!(configuration_rollback, |fs, p, t, _m, _l| {
    fs.create_file("/b/keep").await?;
    let mut bad = work("replacement");
    bad.virtual_path = "/a/nested".into();
    assert!(
        PgMountEntryRepository::new(p.clone())
            .set_mount_entries(t, vec![work("a"), bad])
            .await
            .is_err()
    );
    fs.stat("/b/keep").await?;
});
chain!(direct_layer_subpath, |fs, p, t, m, _l| {
    fs.create_directory("/a/d").await?;
    fs.create_file("/a/d/data").await?;
    fs.write_file("/a/d/data", b"ok").await?;
    let spec: tarbox::composition::config::MountConfig = serde_json::from_value(
        serde_json::json!({"mounts":[{"path":"/view","source_type":"layer","source_mount_id":m[0].mount_entry_id,"source_subpath":"d","mode":"ro"}]}),
    )?;
    spec.apply(&p, t, false).await?;
    assert_eq!(fs.read_file("/view/data").await?, b"ok");
    assert!(fs.create_directory("/view/new").await.is_err());
});
chain!(readonly_guard, |fs, p, t, m, _l| {
    let repo = PgMountEntryRepository::new(p.clone());
    let e = mount(
        "v",
        MountSource::Layer { source_mount_id: m[0].mount_entry_id, layer_id: None, subpath: None },
        MountMode::ReadOnly,
    );
    let v = repo.create_mount_entry(t, e).await?;
    assert!(
        repo.update_mount_entry(
            v.mount_entry_id,
            UpdateMountEntry { mode: Some(MountMode::ReadWrite), ..Default::default() }
        )
        .await
        .is_err()
    );
    assert!(matches!(fs.chmod("/v", 0o755).await, Err(FsError::ReadOnly)));
});

chain!(deleted_parent_masks_live_children, |fs, p, t, m, _l| {
    fs.create_directory("/a/d").await?;
    let src =
        MountSource::Layer { source_mount_id: m[0].mount_entry_id, layer_id: None, subpath: None };
    PgMountEntryRepository::new(p.clone())
        .create_mount_entry(t, mount("c", src, MountMode::CopyOnWrite))
        .await?;
    fs.remove_directory("/c/d").await?;
    fs.create_directory("/a/d/new").await?;
    fs.create_file("/a/d/new/file").await?;
    assert!(fs.read_file("/c/d/new/file").await.is_err());
    assert!(fs.list_directory("/c/d/new").await.is_err());
    assert!(fs.list_directory("/c").await?.is_empty());
});
chain!(single_file_listing, |fs, p, t, _m, _l| {
    let mut input = work("file");
    input.is_file = true;
    PgMountEntryRepository::new(p.clone()).create_mount_entry(t, input).await?;
    fs.write_file("/file", b"size").await?;
    assert_eq!(fs.list_directory("/").await?.iter().find(|i| i.name == "file").unwrap().size, 4);
});
chain!(snapshot_during_write, |fs, _p, _t, m, l| {
    fs.create_file("/a/file").await?;
    fs.write_file("/a/file", b"old").await?;
    let (write, snap) = tokio::join!(
        fs.write_file("/a/file", b"new"),
        l.create_snapshot(m[0].mount_entry_id, "race", None)
    );
    write?;
    snap?;
    let data = fs.read_checkpoint("/a/file", m[0].current_layer_id.unwrap()).await?;
    assert!(data == b"old" || data == b"new");
    assert_eq!(fs.read_file("/a/file").await?, b"new");
});
chain!(upgrade_empty_mount, |fs, p, t, m, l| {
    let id = Uuid::new_v4();
    sqlx::query("INSERT INTO mount_entries(mount_entry_id,tenant_id,name,virtual_path,source_type,mode) VALUES ($1,$2,'old','/old','working_layer','rw')")
        .bind(id).bind(t).execute(&p).await?;
    let upgrade = include_str!("../migrations/20261219000014_initialize_legacy_mounts.sql");
    sqlx::raw_sql(upgrade).execute(&p).await?;
    fs.create_file("/old/test").await?;
    fs.write_file("/old/test", b"saved").await?;
    sqlx::raw_sql(upgrade).execute(&p).await?;
    assert_eq!(fs.read_file("/old/test").await?, b"saved");
    assert_eq!(
        l.get_working_layer(m[0].mount_entry_id).await?.unwrap().layer_id,
        m[0].current_layer_id.unwrap()
    );
});
