use anyhow::Result;
use serde_json::Value;
use sqlx::{ConnectOptions, PgPool};
use tarbox::{
    Timestamp,
    audit::{AuditConfig, Writer, query::*},
    fs::FileSystem,
    storage::*,
};
use uuid::Uuid;
async fn setup(p: &PgPool) -> Result<Uuid> {
    Ok(TenantOperations::new(p)
        .create(CreateTenantInput { tenant_name: "demo".into() })
        .await?
        .tenant_id)
}
fn event(t: Uuid, id: i64) -> CreateAuditLogInput {
    CreateAuditLogInput {
        tenant_id: t,
        inode_id: Some(id),
        operation: "read".into(),
        uid: 1,
        gid: 1,
        pid: None,
        path: format!("/{id}"),
        success: true,
        error_code: None,
        error_message: None,
        bytes_read: Some(512),
        bytes_written: None,
        duration_ms: Some(1),
        text_changes: None,
        is_native_mount: false,
        native_source_path: None,
        metadata: None,
    }
}
#[sqlx::test]
async fn queue_backpressure_flush_and_shutdown(p: PgPool) -> Result<()> {
    let t = setup(&p).await?;
    let writer = Writer::with_config(
        &p,
        AuditConfig { queue_size: 2, batch_size: 64, ..Default::default() },
    )?;
    for i in 0..2048 {
        writer.record(event(t, i)).await?;
    }
    writer.flush().await?;
    writer.record_sync(event(t, 2048)).await?;
    assert!(writer.healthy());
    assert!(writer.prometheus()?.contains("tarbox_audit_batch_size_count"));
    writer.shutdown().await?;
    assert!(!writer.healthy());
    assert!(writer.record(event(t, 0)).await.is_err());
    let counts: (i64, i64) =
        sqlx::query_as("SELECT count(*),count(distinct inode_id) FROM audit_logs")
            .fetch_one(&p)
            .await?;
    assert_eq!(counts, (2049, 2049));
    Ok(())
}
#[sqlx::test]
async fn rollback_includes_namespace_and_content(p: PgPool) -> Result<()> {
    let t = setup(&p).await?;
    let fs = FileSystem::new(&p, t).await?;
    fs.create_file("/data").await?;
    fs.write_file("/data", b"original").await?;
    sqlx::query("ALTER TABLE audit_logs ADD CONSTRAINT injected CHECK(NOT success OR operation='read') NOT VALID").execute(&p).await?;
    assert!(fs.create_file("/new").await.is_err());
    assert!(fs.create_directory("/newdir").await.is_err());
    assert!(fs.write_file("/data", b"other").await.is_err());
    assert!(fs.copy_file("/data", "/dest").await.is_err());
    assert!(fs.rename_file("/data", "/renamed").await.is_err());
    assert!(fs.delete_file("/data").await.is_err());
    assert_eq!(fs.read_file("/data").await?, b"original");
    for path in ["/new", "/dest", "/newdir", "/renamed"] {
        assert!(fs.resolve_path(path).await.is_err());
    }
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM audit_logs WHERE NOT success")
        .fetch_one(&p)
        .await?;
    assert_eq!(count, 6);
    Ok(())
}
#[sqlx::test]
async fn rules_sampling_and_analysis(p: PgPool) -> Result<()> {
    let t = setup(&p).await?;
    let config = AuditConfig::parse(&format!(
        r#"[audit]
level="none"
[[audit.rules]]
path="/d/*"
level="full"
tenant_id="{t}"
rate=0.0
"#
    ))?;
    let writer = Writer::with_config(&p, config)?;
    let fs = FileSystem::with_writer(&p, t, writer.clone()).await?;
    let start = Timestamp::now() - time::Duration::minutes(1);
    fs.create_directory("/d").await?;
    fs.create_file("/d/a").await?;
    fs.write_file("/d/a", b"a\nb\nc\n").await?;
    fs.write_file("/d/a", b"b\nc\nd\n").await?;
    fs.read_file("/d/a").await?;
    for _ in 0..11 {
        assert!(fs.read_file("/d/b").await.is_err());
    }
    let end = Timestamp::now() + time::Duration::minutes(1);
    let input = QueryAuditLogsInput {
        tenant_id: t,
        start_time: None,
        end_time: None,
        operation: None,
        uid: None,
        path_pattern: None,
        success: None,
        limit: None,
    };
    let query = || {
        AuditQueryBuilder::from_input(input.clone())
            .time_range(start, end)
            .operation("write")
            .path("/d/%")
            .text_file_only(true)
            .ascending(true)
    };
    let rows = query().execute(&p, None).await?;
    assert_eq!(rows.len(), 2);
    let diff = rows[1].text_changes.as_ref().unwrap();
    assert_eq!(diff["lines_added"], 1);
    assert_eq!(diff["lines_deleted"], 1);
    assert_eq!(diff["lines_modified"], 0);
    assert_eq!(query().execute(&p, Some((rows[0].created_at, rows[0].log_id))).await?.len(), 1);
    let q =
        AggregateQuery::new(t, start, end).group_by(Group::Path).time_bucket(Some(Bucket::Hour));
    assert_eq!(q.anomalies(&p).await?[0]["failures"], 11);
    assert_eq!(q.execute(&p).await?[0]["count"], 11);
    let n: i64 = sqlx::query_scalar("SELECT count(*) FROM audit_logs").fetch_one(&p).await?;
    assert_eq!(n, 14);
    Ok(())
}
#[sqlx::test]
async fn smart_sampler(p: PgPool) -> Result<()> {
    let t = setup(&p).await?;
    let writer =
        Writer::with_config(&p, AuditConfig::parse("[audit.sampling]\nsmart_window_ms=5000")?)?;
    let fs = FileSystem::with_writer(&p, t, writer.clone()).await?;
    fs.create_file("/a").await?;
    for _ in 0..10 {
        fs.read_file("/a").await?;
    }
    writer.flush().await?;
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM audit_logs WHERE operation='read'")
            .fetch_one(&p)
            .await?,
        2
    );
    Ok(())
}
#[sqlx::test]
async fn command_line(p: PgPool) -> Result<()> {
    let t = setup(&p).await?;
    let dir = tempfile::tempdir()?;
    AuditLogOperations::new(&p).create(event(t, 123)).await?;
    let run = |args: &str| -> Result<String> {
        let out = std::process::Command::new(env!("CARGO_BIN_EXE_tarbox"))
            .current_dir(dir.path())
            .env("DATABASE_URL", p.connect_options().to_url_lossy().to_string())
            .env("RUST_LOG", "off")
            .args(["--tenant", "demo", "audit"])
            .args(args.split_whitespace())
            .output()?;
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        Ok(String::from_utf8(out.stdout)?)
    };
    assert!(run("--limit 1")?.contains("/123"));
    assert!(run("query --path /123 --time-range 24h")?.contains("/123"));
    assert!(run("stats --group-by path --time-range 24h")?.contains("/123"));
    run("export --format csv --output a.csv")?;
    run("export --format json --output a.json")?;
    assert!(std::fs::read_to_string(dir.path().join("a.csv"))?.contains("/123"));
    assert_eq!(
        serde_json::from_slice::<Value>(&std::fs::read(dir.path().join("a.json"))?)?[0]["path"],
        "/123"
    );
    assert_eq!(run("cleanup --before 2020-01-01T00:00:00Z --dry-run")?.trim(), "0");
    Ok(())
}

#[sqlx::test]
async fn archive_only_complete_tenant_months(p: PgPool) -> Result<()> {
    let t = setup(&p).await?;
    sqlx::raw_sql("SELECT create_audit_log_partition('2020-01-01');SELECT create_audit_log_partition('2020-02-01');").execute(&p).await?;
    sqlx::query("INSERT INTO audit_logs(tenant_id,operation,uid,gid,path,created_at,log_date)
 VALUES($1,'read',1,1,'/a','2020-01-02','2020-01-02'),($1,'read',1,1,'/b','2020-02-02','2020-02-02'),(gen_random_uuid(),'read',1,1,'/c','2020-02-02','2020-02-02')").bind(t).execute(&p).await?;
    for preview in [true, false] {
        let rows: Vec<(String, i64)> =
            sqlx::query_as("SELECT * FROM archive_audit_months($1,'2021-01-01',$2)")
                .bind(t)
                .bind(preview)
                .fetch_all(&p)
                .await?;
        assert_eq!(rows, vec![("audit_logs_2020_01".into(), 1)]);
        let count: i64 =
            sqlx::query_scalar("SELECT count(*) FROM audit_logs").fetch_one(&p).await?;
        assert_eq!(count, if preview { 3 } else { 2 });
    }
    assert!(sqlx::query("TRUNCATE audit_logs_2020_01").execute(&p).await.is_err());
    assert!(sqlx::query("DELETE FROM audit_logs_2020_01").execute(&p).await.is_err());
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM audit_logs_2020_01")
            .fetch_one(&p)
            .await?,
        1
    );
    Ok(())
}

#[sqlx::test]
async fn mount_atomicity_and_text(p: PgPool) -> Result<()> {
    use tarbox::storage::models::mount_entry::*;
    let t = setup(&p).await?;
    let fs =
        FileSystem::with_writer(&p, t, Writer::with_level(&p, tarbox::audit::Level::Full)).await?;
    PgMountEntryRepository::new(p.clone())
        .create_mount_entry(
            t,
            CreateMountEntry {
                name: "data".into(),
                virtual_path: "/data".into(),
                source: MountSource::WorkingLayer,
                mode: MountMode::ReadWrite,
                is_file: false,
                metadata: None,
            },
        )
        .await?;
    fs.create_file("/data/a").await?;
    fs.write_file("/data/a", b"first\nsecond").await?;
    let d: Value =
        sqlx::query_scalar("SELECT text_changes FROM audit_logs WHERE operation='write'")
            .fetch_one(&p)
            .await?;
    assert_eq!(d["lines_added"], 2);
    sqlx::query("ALTER TABLE audit_logs ADD CONSTRAINT injected CHECK(NOT success OR operation<>'write') NOT VALID").execute(&p).await?;
    assert!(fs.write_file("/data/a", b"bad").await.is_err());
    assert_eq!(fs.read_file("/data/a").await?, b"first\nsecond");
    Ok(())
}

#[sqlx::test]
async fn timed_sample_and_flush_preserve_tail(p: PgPool) -> Result<()> {
    let t = setup(&p).await?;
    // Keep all three database reads in one window even under coverage instrumentation.
    let writer = Writer::with_config(
        &p,
        AuditConfig::parse("[audit]\nqueue_size=1\n[audit.sampling]\nsmart_window_ms=2000")?,
    )?;
    let fs = FileSystem::with_writer(&p, t, writer.clone()).await?;
    fs.create_file("/window").await?;
    for _ in 0..3 {
        fs.read_file("/window").await?;
    }
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            let n: i64 =
                sqlx::query_scalar("SELECT count(*) FROM audit_logs WHERE operation='read'")
                    .fetch_one(&p)
                    .await
                    .unwrap();
            if n >= 2 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await?;
    writer.flush().await?;
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM audit_logs WHERE operation='read'")
            .fetch_one(&p)
            .await?,
        2
    );
    Ok(())
}
