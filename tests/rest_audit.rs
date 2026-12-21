use axum::{
    Router,
    body::{Body, to_bytes},
    http::Request,
};
use tarbox::{api::router, storage::*};
use tower::ServiceExt;
use uuid::Uuid;

async fn call(
    app: &Router,
    method: &str,
    url: &str,
    body: &str,
    status: u16,
) -> anyhow::Result<Vec<u8>> {
    let request = Request::builder()
        .method(method)
        .uri(url)
        .header("authorization", "Bearer test-key")
        .header("content-type", "application/json")
        .body(Body::from(body.to_owned()))?;
    let response = app.clone().oneshot(request).await?;
    assert_eq!(response.status(), status, "{url}");
    Ok(to_bytes(response.into_body(), 1024 * 1024).await?.to_vec())
}

#[tokio::test]
async fn tenant_audit_round_trip() -> anyhow::Result<()> {
    let pool = sqlx::PgPool::connect(&std::env::var("DATABASE_URL")?).await?;
    sqlx::migrate!().run(&pool).await?;
    let tenants = TenantOperations::new(&pool);
    let tenant = tenants
        .create(CreateTenantInput { tenant_name: Uuid::new_v4().to_string() })
        .await?
        .tenant_id;
    let app = tarbox::api::router_with_level(
        pool.clone(),
        tenant,
        "test-key",
        tarbox::audit::Level::Full,
    )?;
    assert!(router(pool.clone(), tenant, "").is_err());
    let request = Request::builder().uri("/audit/query").body(Body::empty())?;
    assert_eq!(app.clone().oneshot(request).await?.status(), 401);
    call(&app, "GET", "/audit/query?tenant_id=other", "", 400).await?;
    call(&app, "GET", "/fs/read?path=/a", "", 404).await?;
    call(&app, "POST", "/fs/create?path=/a", "", 200).await?;
    for data in ["first", "second"] {
        call(&app, "POST", "/fs/write?path=/a", data, 204).await?;
        assert_eq!(call(&app, "GET", "/fs/read?path=/a", "", 200).await?, data.as_bytes());
    }
    call(&app, "GET", "/fs/stat?path=/a", "", 200).await?;
    call(&app, "POST", "/fs/mkdir?path=/dir", "", 200).await?;
    call(&app, "GET", "/fs/list?path=/", "", 200).await?;
    call(&app, "DELETE", "/fs/remove?path=/dir", "", 204).await?;
    call(&app, "DELETE", "/fs/remove?path=/", "", 403).await?;
    call(&app, "POST", "/system/cache/flush", "", 204).await?;
    let layer: Layer =
        serde_json::from_slice(&call(&app, "GET", "/layers/current", "", 200).await?)?;
    for url in [
        "/layers".into(),
        format!("/layers/{}", layer.layer_id),
        format!("/layers/{}/changes", layer.layer_id),
    ] {
        call(&app, "GET", &url, "", 200).await?;
    }
    let other = tenants
        .create(CreateTenantInput { tenant_name: Uuid::new_v4().to_string() })
        .await?
        .tenant_id;
    let isolated = router(pool.clone(), other, "test-key")?;
    call(&isolated, "GET", &format!("/layers/{}", layer.layer_id), "", 404).await?;
    assert_eq!(call(&isolated, "GET", "/audit/query", "", 200).await?, b"[]");
    call(&isolated, "GET", "/fs/read?path=/a", "", 404).await?;
    tenants.delete(other).await?;
    call(&app, "POST", "/fs/rename", r#"{"from":"/a","to":"/b"}"#, 204).await?;
    call(&app, "DELETE", "/fs/remove?path=/b", "", 204).await?;
    let logs: Vec<AuditLog> = serde_json::from_slice(
        &call(&app, "GET", "/audit/query?operation=write&success=true", "", 200).await?,
    )?;
    assert_eq!(logs.len(), 2);
    let last = &logs[0];
    let cursor = format!(
        "/audit/query?operation=write&limit=1&before_time={}&before_id={}",
        last.created_at.micros_rfc3339(),
        last.log_id
    );
    let page: Vec<AuditLog> = serde_json::from_slice(&call(&app, "GET", &cursor, "", 200).await?)?;
    assert_eq!(page.len(), 1);
    assert_eq!(page[0].log_id, logs[1].log_id);
    call(&app, "GET", "/audit/query?before_id=1", "", 400).await?;
    assert_eq!(last.bytes_written, Some(6));
    let meta = last.metadata.as_ref().unwrap();
    assert_eq!(meta["actor"], "rest");
    {
        assert_eq!(meta["before_hash"], blake3::hash(b"first").to_string());
        assert_eq!(meta["after_hash"], blake3::hash(b"second").to_string());
        assert!(last.text_changes.is_some());
    }
    let stats: AuditStats = serde_json::from_slice(
        &call(
            &app,
            "GET",
            "/audit/stats?start_time=2000-01-01T00:00:00Z&end_time=2100-01-01T00:00:00Z",
            "",
            200,
        )
        .await?,
    )?;
    assert_eq!(stats.failed_operations, 1);
    assert_eq!(stats.total_bytes_written, 11);
    assert!(tenants.delete(tenant).await?);
    assert!(
        sqlx::query("DELETE FROM audit_logs WHERE tenant_id=$1")
            .bind(tenant)
            .execute(&pool)
            .await
            .is_err()
    );
    assert!(
        sqlx::query("UPDATE audit_logs SET uid=2 WHERE tenant_id=$1")
            .bind(tenant)
            .execute(&pool)
            .await
            .is_err()
    );
    Ok(())
}

#[tokio::test]
async fn cached_reads_preserve_bytes() -> anyhow::Result<()> {
    let pool = sqlx::PgPool::connect(&std::env::var("DATABASE_URL")?).await?;
    sqlx::migrate!().run(&pool).await?;
    let tenants = TenantOperations::new(&pool);
    let tenant = tenants
        .create(CreateTenantInput { tenant_name: Uuid::new_v4().to_string() })
        .await?
        .tenant_id;
    let fs = tarbox::fs::FileSystem::new(&pool, tenant).await?;
    fs.create_file("/a").await?;
    for data in
        [b"\n".as_slice(), b"\r\n", b"a\r\nb\r\n", b"a\r\nb\nc", b"a\rb\r", b"a\xffb", b"last"]
    {
        fs.write_file("/a", data).await?;
        for _ in 0..2 {
            assert_eq!(fs.read_file("/a").await?, data);
        }
    }
    tenants.delete(tenant).await?;
    Ok(())
}

#[sqlx::test]
async fn replacement_rollback(pool: sqlx::PgPool) -> anyhow::Result<()> {
    let t = TenantOperations::new(&pool)
        .create(CreateTenantInput { tenant_name: "rollback".into() })
        .await?
        .tenant_id;
    sqlx::query("UPDATE tenants SET quota_bytes=20000").execute(&pool).await?;
    let single = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .acquire_timeout(std::time::Duration::from_secs(2))
        .connect_with((*pool.connect_options()).clone())
        .await?;
    let fs = tarbox::fs::FileSystem::new(&single, t).await?;
    fs.create_file("/a").await?;
    let bin = vec![0xff; 9000];
    let text = b"before\r\nsecond\r\n";
    for (add, drop, old, next) in [
        (
            "ALTER TABLE data_blocks ADD CONSTRAINT inject CHECK(block_index<>1) NOT VALID",
            "ALTER TABLE data_blocks DROP CONSTRAINT inject",
            text.as_slice(),
            bin.as_slice(),
        ),
        (
            "ALTER TABLE text_line_map ADD CONSTRAINT inject CHECK(line_number<>1) NOT VALID",
            "ALTER TABLE text_line_map DROP CONSTRAINT inject",
            bin.as_slice(),
            text.as_slice(),
        ),
        (
            "ALTER TABLE layer_entries ADD CONSTRAINT inject CHECK(false) NOT VALID",
            "ALTER TABLE layer_entries DROP CONSTRAINT inject",
            text.as_slice(),
            bin.as_slice(),
        ),
        (
            "ALTER TABLE inodes ADD CONSTRAINT inject CHECK(size<>9000) NOT VALID",
            "ALTER TABLE inodes DROP CONSTRAINT inject",
            text.as_slice(),
            bin.as_slice(),
        ),
    ] {
        fs.write_file("/a", old).await?;
        sqlx::query(add).execute(&pool).await?;
        assert!(fs.write_file("/a", next).await.is_err(), "{add}");
        sqlx::query(drop).execute(&pool).await?;
        assert_eq!(fs.read_file("/a").await?, old);
        assert_eq!(fs.stat("/a").await?.size, old.len() as i64);
    }
    fs.write_file("/a", &bin).await?;
    assert!(fs.write_file("/a", &vec![0xff; 20001]).await.is_err());
    assert_eq!(fs.read_file("/a").await?, bin);
    single.close().await;
    Ok(())
}

#[sqlx::test]
async fn metadata_generations_follow_commits(pool: sqlx::PgPool) -> anyhow::Result<()> {
    use tarbox::fs::FileSystem;
    let t = TenantOperations::new(&pool)
        .create(CreateTenantInput { tenant_name: "generation".into() })
        .await?
        .tenant_id;
    let fs = FileSystem::new(&pool, t).await?;
    fs.create_directory("/parent").await?;
    let original = fs.create_file("/parent/name").await?;
    assert_eq!(fs.stat("/parent/name").await?.inode_id, original.inode_id);
    let other = sqlx::PgPool::connect_with((*pool.connect_options()).clone()).await?;
    let peer = FileSystem::new(&other, t).await?;
    peer.chmod("/parent/name", 0o600).await?;
    assert_eq!(fs.stat("/parent/name").await?.mode, 0o600);
    let mut tx = other.begin().await?;
    sqlx::query("UPDATE inodes SET name='renamed' WHERE name='parent'").execute(&mut *tx).await?;
    assert!(fs.stat("/parent/name").await.is_ok());
    tx.commit().await?;
    assert!(fs.stat("/parent/name").await.is_err());
    assert_eq!(fs.stat("/renamed/name").await?.inode_id, original.inode_id);
    peer.delete_file("/renamed/name").await?;
    let next = peer.create_file("/renamed/name").await?;
    assert_ne!(next.inode_id, original.inode_id);
    assert_eq!(fs.stat("/renamed/name").await?.inode_id, next.inode_id);
    other.close().await;
    Ok(())
}

#[sqlx::test]
async fn open_handle_tracks_sealed_layers(pool: sqlx::PgPool) -> anyhow::Result<()> {
    let t = TenantOperations::new(&pool)
        .create(CreateTenantInput { tenant_name: "images".into() })
        .await?
        .tenant_id;
    let fs = tarbox::fs::FileSystem::new(&pool, t).await?;
    let mgr = tarbox::layer::LayerManager::new(&pool, t);
    let base = mgr.get_current_layer().await?.layer_id;
    let bin = vec![0xff; 7500];
    fs.create_file("/a").await?;
    fs.create_file("/b").await?;
    fs.write_file("/a", b"old\r\n").await?;
    fs.write_file("/b", &bin).await?;
    assert!(mgr.create_checkpoint("base", None).await.is_err());
    assert!(!mgr.get_current_layer().await?.is_readonly);
    let child = mgr.create_checkpoint("child", None).await?;
    assert_eq!(fs.read_file("/a").await?, b"old\r\n");
    fs.delete_file("/a").await?;
    fs.write_file("/b", b"new").await?;
    fs.rename_file("/b", "/c").await?;
    mgr.switch_to_layer(base).await?;
    assert_eq!(fs.list_directory("/").await?.len(), 2);
    assert!(fs.stat("/c").await.is_err());
    assert_eq!(fs.read_file("/b").await?, bin);
    assert_eq!(fs.read_file("/a").await?, b"old\r\n");
    assert!(fs.write_file("/a", b"no").await.is_err());
    assert!(fs.delete_file("/b").await.is_err());
    mgr.switch_to_layer(child.layer_id).await?;
    assert_eq!(fs.read_file("/c").await?, b"new");
    mgr.switch_to_layer(base).await?;
    mgr.create_checkpoint_with_confirm("replacement", None, true).await?;
    assert_eq!(fs.read_file("/a").await?, b"old\r\n");
    assert_eq!(fs.read_file("/b").await?, bin);
    assert!(fs.stat("/c").await.is_err());
    Ok(())
}

#[sqlx::test]
async fn layer_http_and_stream(pool: sqlx::PgPool) -> anyhow::Result<()> {
    use tokio_stream::StreamExt;
    let tenant = TenantOperations::new(&pool)
        .create(CreateTenantInput { tenant_name: "http".into() })
        .await?
        .tenant_id;
    let app = router(pool.clone(), tenant, "test-key")?;
    let request = Request::get("/audit/stream?operation=write&uid=-1&success=true")
        .header("authorization", "Bearer test-key")
        .body(Body::empty())?;
    let response = app.clone().oneshot(request).await?;
    assert_eq!(response.status(), 200);
    let mut stream = response.into_body().into_data_stream();
    call(&app, "POST", "/fs/create?path=/item", "", 200).await?;
    call(&app, "POST", "/fs/write?path=/item", "old\n", 204).await?;
    let frame =
        tokio::time::timeout(std::time::Duration::from_secs(3), stream.next()).await?.unwrap()?;
    let event = std::str::from_utf8(&frame)?;
    assert!(event.contains("\"operation\":\"write\"") && event.contains("/item"), "{event}");
    drop(stream);
    let copy = r#"{"from":"/item","to":"/copy"}"#;
    call(&app, "POST", "/fs/copy", copy, 204).await?;
    call(&app, "POST", "/fs/copy", copy, 409).await?;
    assert_eq!(call(&app, "GET", "/files/content?path=/copy", "", 200).await?, b"old\n");
    let child: Layer = serde_json::from_slice(
        &call(&app, "POST", "/layers/checkpoint", r#"{"name":"next"}"#, 200).await?,
    )?;
    let base = child.parent_layer_id.unwrap();
    call(&app, "POST", "/fs/write?path=/item", "new\n", 204).await?;
    let path = format!("/files/content?layer_id={base}&path=/item");
    assert_eq!(call(&app, "GET", &path, "", 200).await?, b"old\n");
    let diff = call(&app, "GET", &format!("/files/diff?from={base}&path=/item"), "", 200).await?;
    assert!(std::str::from_utf8(&diff)?.contains("-old\n+new"));
    let history = call(&app, "GET", "/files/history?path=/item", "", 200).await?;
    assert!(std::str::from_utf8(&history)?.contains(&base.to_string()));
    call(&app, "POST", "/layers/checkpoint", r#"{"name":"third"}"#, 200).await?;
    let body =
        serde_json::json!({"layer_ids":[base,child.layer_id],"new_name":"combined"}).to_string();
    let image: Layer =
        serde_json::from_slice(&call(&app, "POST", "/layers/squash", &body, 200).await?)?;
    assert!(image.is_readonly);
    assert_eq!(
        call(
            &app,
            "GET",
            &format!("/files/content?layer_id={}&path=/item", image.layer_id),
            "",
            200
        )
        .await?,
        b"new\n"
    );
    call(&app, "DELETE", &format!("/layers/{}", image.layer_id), "", 204).await?;
    call(&app, "DELETE", &format!("/layers/{base}"), "", 409).await?;
    let switch = serde_json::json!({"layer_id":base}).to_string();
    call(&app, "POST", "/layers/switch", &switch, 200).await?;
    assert_eq!(call(&app, "GET", "/fs/read?path=/item", "", 200).await?, b"old\n");
    call(&app, "POST", "/layers/checkpoint", r#"{"name":"discard"}"#, 409).await?;
    for path in [
        "/openapi.json",
        "/audit/user-activity?uid=-1&time_range=24h",
        "/system/status",
        "/system/metrics",
    ] {
        call(&app, "GET", path, "", 200).await?;
    }
    let second = TenantOperations::new(&pool)
        .create(CreateTenantInput { tenant_name: "unrelated".into() })
        .await?
        .tenant_id;
    let other = router(pool.clone(), second, "test-key")?;
    call(&other, "GET", &path, "", 404).await?;
    call(&other, "POST", "/layers/switch", &switch, 404).await?;
    Ok(())
}

#[sqlx::test]
async fn admin_separation(pool: sqlx::PgPool) -> anyhow::Result<()> {
    let token = Uuid::new_v4().to_string();
    let app = tarbox::api::admin_router(pool.clone(), &token)?;
    let req = |method: &str, url: &str, data: &str| {
        Request::builder()
            .method(method)
            .uri(url)
            .header("authorization", format!("Bearer {token}"))
            .header("content-type", "application/json")
            .body(Body::from(data.to_owned()))
            .unwrap()
    };
    call(&app, "GET", "/tenants", "", 401).await?;
    let data = r#"{"name":"admin-example"}"#;
    let out = app.clone().oneshot(req("POST", "/tenants", data)).await?;
    assert_eq!(out.status(), 201);
    let t: Tenant = serde_json::from_slice(&to_bytes(out.into_body(), 8192).await?)?;
    let path = format!("/tenants/{}", t.tenant_id);
    for (method, url, body, status) in [
        ("GET", "/tenants", "", 200),
        ("GET", path.as_str(), "", 200),
        ("POST", "/tenants", data, 409),
        ("DELETE", &path, r#"{"name":"mismatch"}"#, 409),
        ("DELETE", &path, data, 204),
        ("GET", &path, "", 404),
    ] {
        assert_eq!(app.clone().oneshot(req(method, url, body)).await?.status(), status);
    }
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM audit_logs WHERE tenant_id=$1")
            .bind(t.tenant_id)
            .fetch_one(&pool)
            .await?,
        2
    );
    Ok(())
}

#[sqlx::test]
async fn upstream_identity_is_gateway_only(pool: sqlx::PgPool) -> anyhow::Result<()> {
    let tenant = TenantOperations::new(&pool)
        .create(CreateTenantInput { tenant_name: Uuid::new_v4().to_string() })
        .await?
        .tenant_id;
    let secret = "a-dedicated-test-file-gateway-secret";
    let gateway = tarbox::api::gateway_router(pool.clone(), tenant, secret)?;
    assert!(tarbox::api::gateway_router(pool.clone(), tenant, "short").is_err());
    let direct = router(pool.clone(), tenant, "test-key")?;
    let req = |token: &str, path: &str| {
        Request::post(format!("/fs/create?path={path}"))
            .header("authorization", format!("Bearer {token}"))
            .header("x-tarbox-issuer", "scheduler")
            .header("x-tarbox-tenant", tenant.to_string())
            .header("x-tarbox-subject", "agent-5")
            .body(Body::empty())
            .unwrap()
    };
    let mut missing = req(secret, "/bad");
    missing.headers_mut().remove("x-tarbox-subject");
    assert_eq!(gateway.clone().oneshot(missing).await?.status(), 403);
    assert_eq!(gateway.clone().oneshot(req("test-key", "/bad")).await?.status(), 401);
    assert_eq!(gateway.oneshot(req(secret, "/trusted")).await?.status(), 200);
    assert_eq!(direct.oneshot(req("test-key", "/direct")).await?.status(), 200);
    let identities:Vec<Option<String>>=sqlx::query_scalar("SELECT metadata#>>'{identity,upstream,subject}' FROM audit_logs WHERE tenant_id=$1 AND operation='create' ORDER BY path").bind(tenant).fetch_all(&pool).await?;
    assert_eq!(identities, vec![None, Some("agent-5".to_owned())]);
    Ok(())
}

#[sqlx::test]
async fn error_contract_and_analysis(pool: sqlx::PgPool) -> anyhow::Result<()> {
    let tenant = TenantOperations::new(&pool)
        .create(CreateTenantInput { tenant_name: "errors".into() })
        .await?
        .tenant_id;
    let app = router(pool.clone(), tenant, "test-key")?;
    call(&app, "POST", "/fs/create?path=/file", "", 200).await?;
    sqlx::query("UPDATE tenants SET quota_bytes=1").execute(&pool).await?;
    for (method, path, body, status) in [
        ("GET", "/fs/read?path=/missing", "", 404),
        ("GET", "/absent", "", 404),
        ("GET", "/fs/mkdir", "", 405),
        ("POST", "/fs/create?path=/file", "", 409),
        ("POST", "/fs/write?path=/file", "too large", 507),
        ("POST", "/fs/rename", "{", 400),
        ("POST", "/fs/rename", "{}", 422),
        ("GET", "/layers/invalid", "", 400),
        ("GET", "/layers/00000000-0000-0000-0000-000000000000/changes", "", 404),
        ("GET", "/audit/analysis?group_by=bogus", "", 400),
    ] {
        let v: serde_json::Value =
            serde_json::from_slice(&call(&app, method, path, body, status).await?)?;
        assert_eq!(v["status"], status);
        assert!(v["error"].is_string());
    }
    let range = "start_time=2020-01-01T00:00:00Z&end_time=2090-01-01T00:00:00Z";
    for extra in ["group_by=path&bucket=minute", "anomalies=true"] {
        call(&app, "GET", &format!("/audit/analysis?{range}&{extra}"), "", 200).await?;
    }
    call(&app, "GET", "/audit/query?ascending=true&text_file_only=true", "", 200).await?;
    let m = call(&app, "GET", "/audit/metrics", "", 200).await?;
    assert!(String::from_utf8(m)?.contains("tarbox_audit_queue_size"));
    Ok(())
}

#[sqlx::test]
async fn checkpoint_failure_rolls_back(pool: sqlx::PgPool) -> anyhow::Result<()> {
    let tenant = TenantOperations::new(&pool)
        .create(CreateTenantInput { tenant_name: "checkpoint".into() })
        .await?
        .tenant_id;
    let app = router(pool.clone(), tenant, "test-key")?;
    call(&app, "POST", "/fs/create?path=/file", "", 200).await?;
    sqlx::query("ALTER TABLE audit_logs ADD CONSTRAINT injected CHECK(NOT success OR operation<>'checkpoint') NOT VALID").execute(&pool).await?;
    call(&app, "POST", "/layers/checkpoint", r#"{"name":"lost"}"#, 500).await?;
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM layers WHERE layer_name='lost'")
            .fetch_one(&pool)
            .await?,
        0
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM audit_logs WHERE NOT success AND operation='checkpoint'"
        )
        .fetch_one(&pool)
        .await?,
        1
    );
    Ok(())
}
