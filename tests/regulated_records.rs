use axum::{
    Router,
    body::{Body, to_bytes},
    http::Request,
};
use serde_json::{Value, json};
use sqlx::PgPool;
use tarbox::{policy, storage::*};
use tower::ServiceExt;
use uuid::Uuid;

const GATEWAY: &str = "test-only-record-gateway-secret-00001";
struct Fixture {
    app: Router,
    writer: String,
    reviewer: String,
    tenant: Uuid,
}
async fn setup(pool: &PgPool) -> anyhow::Result<Fixture> {
    setup_limits(pool, 100000, 3600).await
}
async fn setup_limits(pool: &PgPool, pending: i64, max_age: i32) -> anyhow::Result<Fixture> {
    let tenant = TenantOperations::new(pool)
        .create(CreateTenantInput { tenant_name: Uuid::new_v4().to_string() })
        .await?
        .tenant_id;
    sqlx::query("INSERT INTO record_policy VALUES($1,gen_random_uuid(),500000,true)")
        .bind(tenant)
        .execute(pool)
        .await?;
    sqlx::query("INSERT INTO record_clock_policy VALUES($1,ARRAY['a','b'],5000,$2)")
        .bind(tenant)
        .bind(max_age)
        .execute(pool)
        .await?;
    sqlx::query("INSERT INTO record_anchor_policy VALUES($1,3600,$2)")
        .bind(tenant)
        .bind(pending)
        .execute(pool)
        .await?;
    let sample = sample_clock(pool, tenant, true, 0).await?;
    review_clock(pool, tenant, sample).await?;
    let writer = format!("{tenant}/writer");
    let reviewer = format!("{tenant}/reviewer");
    for role in ["writer", "reviewer"] {
        sqlx::query("INSERT INTO record_grants(grant_id,tenant_id,issuer,subject,display_name,principal_id,kind,access_role,expires_at)
        VALUES(gen_random_uuid(),$1,'test',$2,$2,gen_random_uuid(),'user',$2,now()+interval '1 hour')")
            .bind(tenant).bind(role).execute(pool).await?;
    }
    let msg = policy::message(
        pool,
        tenant,
        Uuid::new_v4(),
        "test",
        tarbox::Timestamp::now() + time::Duration::hours(1),
    )
    .await?;
    let pin = policy::publish(pool, &msg).await?;
    Ok(Fixture {
        tenant,
        writer,
        reviewer,
        app: policy::router(pool.clone(), tenant, pin, GATEWAY).await?,
    })
}
async fn send(app: &Router, key: &str, id: Uuid, action: Value) -> (u16, Value) {
    let (tenant, subject) = key.split_once('/').unwrap_or((key, "unknown"));
    let r = Request::post("/records")
        .header("authorization", format!("Bearer {GATEWAY}"))
        .header("x-tarbox-tenant", tenant)
        .header("x-tarbox-issuer", "test")
        .header("x-tarbox-subject", subject)
        .header("content-type", "application/json")
        .body(Body::from(json!({"request_id":id,"action":action}).to_string()))
        .unwrap();
    let r = app.clone().oneshot(r).await.unwrap();
    let status = r.status().as_u16();
    let bytes = to_bytes(r.into_body(), 4_000_000).await.unwrap();
    (
        status,
        serde_json::from_slice(&bytes)
            .unwrap_or_else(|_| panic!("{}", String::from_utf8_lossy(&bytes))),
    )
}
fn original() -> Value {
    json!({"op":"create","path":"/实验","data":"YQ0KAA==","metadata":{"source_id":"device-1","observed_at":"2026-01-01T00:00:00Z","encoding":"raw","media_type":"application/octet-stream","context":{"unit":"mg"}}})
}
impl Fixture {
    async fn call(&self, key: &str, action: Value, status: u16) -> Value {
        let (s, v) = send(&self.app, key, Uuid::new_v4(), action).await;
        assert_eq!(s, status, "{v}");
        v
    }
}

#[sqlx::test]
async fn lifecycle(pool: PgPool) -> anyhow::Result<()> {
    let f = setup(&pool).await?;
    let w = &f.writer;
    let r = &f.reviewer;
    f.call("legacy", original(), 403).await;
    f.call(r, original(), 403).await;
    let key = Uuid::new_v4();
    let (status, first) = send(&f.app, w, key, original()).await;
    assert_eq!(status, 200, "{first}");
    assert_eq!(send(&f.app, w, key, original()).await, (200, first.clone()));
    let mut other = original();
    other["path"] = json!("/other");
    assert_eq!(send(&f.app, w, key, other).await.0, 409);
    let v = &first["version_id"];
    let reason = json!({"code":"fix","description":"instrument correction"});
    let mut correction = json!({"op":"correct","parent":v,"metadata":original()["metadata"],"data":"Yg==","reason":{"code":"x","description":" "}});
    f.call(w, correction.clone(), 400).await;
    correction["reason"] = reason.clone();
    let (a, b) = tokio::join!(
        send(&f.app, w, Uuid::new_v4(), correction.clone()),
        send(&f.app, w, Uuid::new_v4(), correction)
    );
    let (success, stale) = if a.0 == 200 { (a, b) } else { (b, a) };
    assert_eq!((success.0, stale.0), (200, 409));
    let renamed = f
        .call(
            w,
            json!({"op":"rename","parent":success.1["version_id"],"reason":reason,"path":"/moved"}),
            200,
        )
        .await;
    let tomb =
        f.call(w, json!({"op":"delete","parent":renamed["version_id"],"reason":reason}), 200).await;
    let restored = f
        .call(
            w,
            json!({"op":"restore","parent":tomb["version_id"],"source":v,"reason":reason}),
            200,
        )
        .await;
    for id in [v, &restored["version_id"]] {
        let read = f.call(r, json!({"op":"read","version":id}), 200).await;
        assert_eq!(read["data"], original()["data"]);
    }
    let other = setup(&pool).await?;
    other.call(w, json!({"op":"read","version":v}), 403).await;
    other.call(&other.writer, json!({"op":"read","version":v}), 404).await;
    let history = f.call(r, json!({"op":"history","record":first["record_id"]}), 200).await;
    assert_eq!(history.as_array().unwrap().len(), 5);
    let verified = f.call(r, json!({"op":"verify"}), 200).await;
    assert_eq!(verified["merkle_root"].as_str().unwrap().len(), 64);
    let events = f.call(r, json!({"op":"events","after":0}), 200).await;
    assert!(!events.to_string().contains(GATEWAY));
    for (i, e) in events["events"].as_array().unwrap().iter().enumerate() {
        assert_eq!(e["seq"], i + 1);
    }
    assert!(sqlx::query("DELETE FROM record_versions").execute(&pool).await.is_err());
    assert!(sqlx::query("TRUNCATE record_outbox").execute(&pool).await.is_err());
    sqlx::query("UPDATE record_grants SET revoked_at=now() WHERE tenant_id=$1")
        .bind(f.tenant)
        .execute(&pool)
        .await?;
    f.call(w, original(), 403).await;
    Ok(())
}

#[sqlx::test]
async fn failure_injection(pool: PgPool) -> anyhow::Result<()> {
    let f = setup(&pool).await?;
    // Fail the event itself, then fail after the event and content inserts.
    for (add, drop) in [
        (
            "ALTER TABLE record_events ADD CONSTRAINT injected CHECK(body->>'outcome'<>'success')",
            "ALTER TABLE record_events DROP CONSTRAINT injected",
        ),
        (
            "ALTER TABLE record_results ADD CONSTRAINT injected CHECK(false)",
            "ALTER TABLE record_results DROP CONSTRAINT injected",
        ),
    ] {
        sqlx::query(add).execute(&pool).await?;
        f.call(&f.writer, original(), 503).await;
        sqlx::query(drop).execute(&pool).await?;
        let counts:(i64,i64,i64,i64)=sqlx::query_as("SELECT retained_bytes,(SELECT count(*) FROM record_versions),
        (SELECT count(*) FROM record_events WHERE body->>'outcome'='success'),(SELECT count(*) FROM record_current) FROM record_heads").fetch_one(&pool).await?;
        assert_eq!(counts, (0, 0, 0, 0));
    }
    f.call(&f.writer, original(), 200).await;
    f.call(&f.reviewer, json!({"op":"verify"}), 200).await;
    sqlx::query("ALTER TABLE record_versions DISABLE TRIGGER immutable_rows")
        .execute(&pool)
        .await?;
    sqlx::query("UPDATE record_versions SET content='damaged'").execute(&pool).await?;
    f.call(&f.reviewer, json!({"op":"verify"}), 503).await;
    sqlx::query("UPDATE record_heads SET recorded_at=now()+interval '1 day'")
        .execute(&pool)
        .await?;
    let result = f.call(&f.writer, original(), 503).await;
    assert_eq!(result["error"], "Clock");
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM record_clock_faults")
            .fetch_one(&pool)
            .await?,
        1
    );
    Ok(())
}

#[sqlx::test]
async fn rollback_pointer_and_interrupted_attempt(pool: PgPool) -> anyhow::Result<()> {
    let f = setup(&pool).await?;
    let first = f.call(&f.writer, original(), 200).await;
    let tomb=f.call(&f.writer,json!({"op":"delete","parent":first["version_id"],"reason":{"code":"void","description":"duplicate"}}),200).await;
    // A lost terminal event must leave an observable attempt.
    sqlx::query("ALTER TABLE record_events ADD CONSTRAINT interrupt CHECK(body->>'outcome'='attempt') NOT VALID").execute(&pool).await?;
    f.call(&f.writer, original(), 503).await;
    sqlx::query("ALTER TABLE record_events DROP CONSTRAINT interrupt").execute(&pool).await?;
    let check = f.call(&f.reviewer, json!({"op":"verify"}), 200).await;
    assert_eq!(check["unresolved_attempts"].as_array().unwrap().len(), 1);
    sqlx::query("UPDATE record_current SET version_id=$1")
        .bind(first["version_id"].as_str().unwrap().parse::<Uuid>()?)
        .execute(&pool)
        .await?;
    f.call(&f.reviewer, json!({"op":"verify"}), 503).await;
    sqlx::query("UPDATE record_current SET version_id=$1")
        .bind(tomb["version_id"].as_str().unwrap().parse::<Uuid>()?)
        .execute(&pool)
        .await?;
    sqlx::query("ALTER TABLE record_events DISABLE TRIGGER immutable_rows").execute(&pool).await?;
    sqlx::query(
        "UPDATE record_events SET body=body||'{\"operation\":\"forged\"}'::jsonb WHERE seq=1",
    )
    .execute(&pool)
    .await?;
    let result = f.call(&f.reviewer, json!({"op":"verify"}), 503).await;
    assert_eq!(result["error"], "Integrity");
    Ok(())
}

#[cfg(unix)]
#[sqlx::test]
async fn independent_archive(pool: PgPool) -> anyhow::Result<()> {
    use sqlx::ConnectOptions;
    use std::{fs, process::Command};
    let f = setup_limits(&pool, 2, 3600).await?;
    let tmp = tempfile::tempdir()?;
    let path = tmp.path();
    fs::create_dir(path.join("store"))?;
    fs::create_dir(path.join("witness"))?;
    let pdf = std::env::var_os("TARBOX_TEST_PDF").is_some();
    let run = |command: &str, pin: &str, ok: bool| {
        let mut c = Command::new(env!("CARGO_BIN_EXE_tarbox"));
        c.current_dir(path).arg(command).args([
            "--tenant-id",
            &f.tenant.to_string(),
            "--store",
            "store",
            "--witness",
            "witness",
        ]);
        if command == "anchor" {
            c.env("DATABASE_URL", pool.connect_options().to_url_lossy().as_str())
                .args(["--batch-size", "2"]);
        } else {
            c.env("DATABASE_URL", "unusable");
            if command == "export-archive" {
                c.args(["--output", "export"]);
                if pdf {
                    c.arg("--pdf");
                }
            }
            if !pin.is_empty() {
                c.args(["--pinned-receipt", pin]);
            }
        }
        let out = c.output().unwrap();
        assert_eq!(
            out.status.success(),
            ok,
            "{command}: {} {}",
            String::from_utf8_lossy(&out.stderr),
            String::from_utf8_lossy(&out.stdout)
        );
        String::from_utf8(out.stdout).unwrap()
    };
    f.call(&f.writer, original(), 200).await;
    fs::rename(path.join("witness"), path.join("offline"))?;
    run("anchor", "", false);
    fs::rename(path.join("offline"), path.join("witness"))?;
    let mut more = original();
    more["path"] = json!("/second");
    f.call(&f.writer, more.clone(), 503).await;
    let initial: Value = serde_json::from_str(&run("anchor", "", true))?;
    let first = initial["receipt_hash"].as_str().unwrap();
    run("verify-archive", "", false);
    run("export-archive", "", false);
    let snapshot = run("verify-archive", first, true);
    assert!(snapshot.contains("\"verified_through\":\"4\""));
    run("anchor", "", true);
    assert_eq!(run("verify-archive", first, true), snapshot);
    f.call(&f.writer, more, 200).await;
    let report: Value = serde_json::from_str(&run("anchor", "", true))?;
    let pin = report["receipt_hash"].as_str().unwrap();
    run("verify-archive", first, false);
    run("export-archive", first, false);
    let file = |dir: &str, seq: i64| path.join(dir).join(format!("{}-{seq:020}.json", f.tenant));
    let last = fs::read(file("store", 5))?;
    fs::remove_file(file("store", 5))?;
    run("verify-archive", pin, false);
    fs::write(file("store", 5), &last)?;
    let receipt = fs::read(file("witness", 5))?;
    fs::remove_file(file("witness", 5))?;
    run("anchor", "", false);
    run("verify-archive", pin, false);
    run("export-archive", pin, false);
    assert!(!path.join("export").exists());
    let mut tampered: Value = serde_json::from_slice(&receipt)?;
    tampered["statement"]["root"] = json!("wrong");
    fs::write(file("witness", 5), tampered.to_string())?;
    run("verify-archive", pin, false);
    fs::write(file("witness", 5), &receipt)?;
    let mut data: Value = serde_json::from_slice(&last)?;
    data[1]["record"]["data"] = json!("ZmFrZQ==");
    fs::write(file("store", 5), serde_json_canonicalizer::to_vec(&data)?)?;
    run("verify-archive", pin, false);
    fs::write(file("store", 5), last)?;
    assert!(run("verify-archive", pin, true).contains("\"verified_through\":\"6\""));
    run("export-archive", pin, true);
    let export = path.join("export");
    let inventory: Value = serde_json::from_slice(&fs::read(export.join("inventory.json"))?)?;
    assert_eq!(inventory["records"], 2);
    assert_eq!(inventory["receipt_hash"], pin);
    assert_eq!(fs::read_to_string(export.join("events.jsonl"))?.lines().count(), 6);
    assert!(fs::read_to_string(export.join("events.csv"))?.contains("/实验"));
    if pdf {
        assert!(fs::read(export.join("report.pdf"))?.starts_with(b"%PDF-"));
    }
    sqlx::query("UPDATE record_heads SET seq=4").execute(&pool).await?;
    run("anchor", "", false);
    Ok(())
}

async fn custodians(pool: &PgPool, f: &Fixture) -> anyhow::Result<String> {
    let second = format!("{}/second", f.tenant);
    sqlx::query("INSERT INTO record_grants(grant_id,tenant_id,issuer,subject,display_name,principal_id,kind,access_role,expires_at)
        VALUES(gen_random_uuid(),$1,'test','second','Second',gen_random_uuid(),'user','reviewer',now()+interval '1 hour')")
        .bind(f.tenant).execute(pool).await?;
    sqlx::query("INSERT INTO record_custodians SELECT tenant_id,principal_id,issuer,subject FROM record_grants
        WHERE tenant_id=$1 AND access_role='reviewer'").bind(f.tenant).execute(pool).await?;
    Ok(second)
}
#[sqlx::test]
async fn legal_hold_survives_rename_and_needs_independent_release(
    pool: PgPool,
) -> anyhow::Result<()> {
    let f = setup(&pool).await?;
    let w = &f.writer;
    let r = &f.reviewer;
    let first = f.call(w, original(), 200).await;
    let record = &first["record_id"];
    let reason = json!({"code":"case","description":"preservation investigation"});
    let place = json!({"op":"place_hold","record":record,"case_ref":"C-123","reason":reason});
    f.call(w, place.clone(), 403).await;
    f.call(r, place.clone(), 403).await;
    let second = custodians(&pool, &f).await?;
    let id = Uuid::new_v4();
    let (status, hold) = send(&f.app, r, id, place.clone()).await;
    assert_eq!(status, 200, "{hold}");
    assert_eq!(send(&f.app, r, id, place.clone()).await, (200, hold.clone()));
    let another = f.call(r, place, 200).await;
    let renamed = f
        .call(
            w,
            json!({"op":"rename","parent":first["version_id"],"path":"/renamed","reason":reason}),
            200,
        )
        .await;
    let delete = json!({"op":"delete","parent":renamed["version_id"],"reason":reason});
    let query = json!({"op":"preservation","record":record});
    assert_eq!(
        f.call(r, query.clone(), 200).await["holds"],
        json!([hold["event_id"], another["event_id"]])
    );
    for h in [hold, another] {
        f.call(w, delete.clone(), 423).await;
        let proposal = f
            .call(r, json!({"op":"request_release","hold":h["event_id"],"reason":reason}), 200)
            .await;
        let approve = json!({"op":"release_hold","proposal":proposal["event_id"],"reason":reason});
        f.call(r, approve.clone(), 403).await;
        f.call(w, delete.clone(), 423).await;
        f.call(&second, approve.clone(), 200).await;
        f.call(&second, approve, 409).await;
    }
    assert_eq!(f.call(r, query, 200).await["holds"], json!([]));
    let read = json!({"op":"read","version":first["version_id"]});
    assert_eq!(f.call(w, read, 200).await["data"], original()["data"]);
    f.call(w, delete, 200).await;
    f.call(r, json!({"op":"verify"}), 200).await;
    Ok(())
}

#[sqlx::test]
async fn retention_never_shortens_and_survives_rollback(pool: PgPool) -> anyhow::Result<()> {
    let f = setup(&pool).await?;
    custodians(&pool, &f).await?;
    let first = f.call(&f.writer, original(), 200).await;
    let reason = json!({"code":"policy","description":"retain source data"});
    let retain = json!({"op":"extend_retention","record":first["record_id"],"reason":reason,
        "until":tarbox::Timestamp::now()+time::Duration::days(100)});
    f.call(&f.reviewer, retain.clone(), 200).await;
    f.call(&f.reviewer, retain, 409).await;
    let delete = json!({"op":"delete","parent":first["version_id"],"reason":reason});
    f.call(&f.writer, delete, 423).await;
    assert!(TenantOperations::new(&pool).delete(f.tenant).await.is_err());
    assert!(sqlx::query("TRUNCATE record_versions CASCADE").execute(&pool).await.is_err());
    let status =
        f.call(&f.reviewer, json!({"op":"preservation","record":first["record_id"]}), 200).await;
    assert_eq!(status["retained"], true);
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
#[ignore = "Requires isolated non-root PostgreSQL binaries, pgAudit, pgBackRest, jq and openssl"]
async fn disaster_recovery() -> anyhow::Result<()> {
    use std::{fs, process::Command};
    let tmp = tempfile::tempdir_in("/tmp")?;
    let dir = tmp.path();
    let fixture = |action: &str| {
        let out = Command::new("bash")
            .current_dir(dir)
            .arg(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/pgbackrest.sh"))
            .arg(action)
            .output()
            .unwrap();
        if !out.status.success() {
            for log in ["primary.log", "restored.log"] {
                if let Ok(data) = fs::read_to_string(dir.join(log)) {
                    for line in data.lines().rev().take(8) {
                        eprintln!("{line}");
                    }
                }
            }
            panic!(
                "{action}: {} {}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
        }
    };
    struct Cleanup<F: Fn()>(F);
    impl<F: Fn()> Drop for Cleanup<F> {
        fn drop(&mut self) {
            (self.0)();
        }
    }
    let _stop = Cleanup(|| fixture("stop"));
    fixture("start");
    let source = format!("postgres://postgres@localhost:5432/postgres?host={}", dir.display());
    let destination = source.replace(":5432", ":5433");
    let pool = PgPool::connect(&source).await?;
    sqlx::migrate!().run(&pool).await?;
    pool.close().await;
    fixture("configure");
    let pool = PgPool::connect(&source).await?;
    let f = setup(&pool).await?;
    custodians(&pool, &f).await?;
    let original = f.call(&f.writer, original(), 200).await;
    let id = &original["version_id"];
    let hold = json!({"op":"place_hold","record":original["record_id"],"case_ref":"review-1",
        "reason":{"code":"review","description":"investigation"}});
    f.call(&f.reviewer, hold, 200).await;
    fs::create_dir(dir.join("store"))?;
    fs::create_dir(dir.join("witness"))?;
    let invoke = |db: &str, op: &str, extra: &[&str], ok: bool| {
        let out = Command::new(env!("CARGO_BIN_EXE_tarbox"))
            .current_dir(dir)
            .env("DATABASE_URL", db)
            .args([
                op,
                "--tenant-id",
                &f.tenant.to_string(),
                "--store",
                "store",
                "--witness",
                "witness",
            ])
            .args(extra)
            .output()
            .unwrap();
        assert_eq!(out.status.success(), ok, "{op}: {}", String::from_utf8_lossy(&out.stderr));
        if ok { serde_json::from_slice::<Value>(&out.stdout).unwrap() } else { Value::Null }
    };
    let receipt = invoke(source.as_str(), "anchor", &[], true);
    let pin = receipt["receipt_hash"].as_str().unwrap();
    let baseline = invoke(source.as_str(), "recovery-checkpoint", &["--pinned-receipt", pin], true);
    assert_eq!(baseline["state"]["active_holds"], "1");
    let check = ["--pinned-receipt", pin, "--checkpoint", baseline["checkpoint"].as_str().unwrap()];
    fixture("restore");
    let report = invoke(destination.as_str(), "verify-recovery", &check, true);
    assert_eq!(report["verified"], baseline["state"]);
    let restored = PgPool::connect(destination.as_str()).await?;
    sqlx::query("UPDATE record_grants SET access_role='writer' WHERE subject='second'")
        .execute(&restored)
        .await?;
    invoke(destination.as_str(), "verify-recovery", &check, false);
    sqlx::query("UPDATE record_grants SET access_role='reviewer' WHERE subject='second'")
        .execute(&restored)
        .await?;
    invoke(destination.as_str(), "verify-recovery", &check, true);
    sqlx::query("ALTER TABLE record_versions DISABLE TRIGGER immutable_rows")
        .execute(&restored)
        .await?;
    sqlx::query("UPDATE record_versions SET content='damaged'").execute(&restored).await?;
    sqlx::query("ALTER TABLE record_versions ENABLE TRIGGER immutable_rows")
        .execute(&restored)
        .await?;
    invoke(destination.as_str(), "verify-recovery", &check, false);
    sqlx::query("ALTER TABLE record_versions DISABLE TRIGGER immutable_rows")
        .execute(&restored)
        .await?;
    sqlx::query("UPDATE record_versions SET content=decode('YQ0KAA==','base64')")
        .execute(&restored)
        .await?;
    sqlx::query("ALTER TABLE record_versions ENABLE TRIGGER immutable_rows")
        .execute(&restored)
        .await?;
    invoke(destination.as_str(), "verify-recovery", &check, true);
    f.call(&f.writer, json!({"op":"read","version":id}), 200).await;
    invoke(source.as_str(), "anchor", &[], true);
    invoke(destination.as_str(), "verify-recovery", &check, false);
    restored.close().await;
    Ok(())
}

#[sqlx::test]
async fn sealed_snapshot_and_bidirectional_lineage(pool: PgPool) -> anyhow::Result<()> {
    let f = setup(&pool).await?;
    let w = &f.writer;
    let r = &f.reviewer;
    let input = f.call(w, original(), 200).await;
    let v = &input["version_id"];
    let action = json!({"op":"snapshot","name":"initial"});
    f.call(r, action.clone(), 403).await;
    let request = Uuid::new_v4();
    let (status, sealed) = send(&f.app, w, request, action.clone()).await;
    assert_eq!(status, 200, "{sealed}");
    assert_eq!(send(&f.app, w, request, action).await, (200, sealed.clone()));
    let snapshot = &sealed["snapshot"];
    let mut derived = original();
    derived["source"] = v.clone();
    derived["path"] = json!("/report");
    derived["metadata"]["context"]["program_version"] = json!("analysis 1.2");
    let report = f.call(w, derived, 200).await;
    let reason = json!({"code":"investigation","description":"recovery test"});
    let change=f.call(w,json!({"op":"correct","parent":v,"reason":reason,"metadata":original()["metadata"],"data":"Yw=="}),200).await;
    let read = json!({"op":"get_snapshot","snapshot":snapshot});
    let frozen = f.call(r, read.clone(), 200).await;
    assert_eq!(frozen, sealed["details"]);
    assert_eq!(frozen["members"][0]["version_id"], *v);
    let mut restore = json!({"op":"restore","snapshot":snapshot,"source":change["version_id"],"parent":change["version_id"],"reason":reason});
    f.call(w, restore.clone(), 409).await;
    restore["source"] = v.clone();
    let restored = f.call(w, restore, 200).await;
    let trace = f.call(r, json!({"op":"lineage","version":v}), 200).await;
    assert_eq!(trace.as_array().unwrap().len(), 4);
    assert_eq!(trace[0]["snapshots"], json!([snapshot]));
    assert_eq!(trace[1]["change"]["version_id"], report["version_id"]);
    assert_eq!(trace[3]["change"]["version_id"], restored["version_id"]);
    assert_eq!(trace[3]["change"]["snapshot"], *snapshot);
    let source = f.call(r, json!({"op":"lineage","version":report["version_id"]}), 200).await;
    assert_eq!(source.as_array().unwrap().len(), 2);
    assert_eq!(source[0]["relation"], "ancestor");
    let other = setup(&pool).await?;
    other.call(&other.reviewer, read, 404).await;
    other.call(&other.reviewer, json!({"op":"lineage","version":v}), 404).await;
    Ok(())
}

async fn sample_clock(pool: &PgPool, t: Uuid, sync: bool, skew: i32) -> anyhow::Result<i64> {
    Ok(sqlx::query_scalar(
        "INSERT INTO record_clock_samples(tenant_id,synchronized,readings)
    SELECT $1,$2,jsonb_build_object('a',to_char(stamp,'YYYY-MM-DD\"T\"HH24:MI:SS.US\"Z\"'),
    'b',to_char(stamp+interval '1 second'*$3,'YYYY-MM-DD\"T\"HH24:MI:SS.US\"Z\"'))
    FROM (SELECT clock_timestamp() AT TIME ZONE 'UTC' stamp) s RETURNING sample",
    )
    .bind(t)
    .bind(sync)
    .bind(skew)
    .fetch_one(pool)
    .await?)
}

async fn review_clock(pool: &PgPool, t: Uuid, sample: i64) -> anyhow::Result<()> {
    // SQLx fixture only. The temporary grants never become visible to other sessions.
    let mut tx = pool.begin().await?;
    sqlx::raw_sql(
        "GRANT SELECT,UPDATE ON record_clock_policy TO pg_monitor;
        GRANT SELECT ON record_clock_samples TO pg_monitor;
        GRANT INSERT ON record_clock_reviews TO pg_monitor;
        SET LOCAL SESSION AUTHORIZATION pg_monitor;",
    )
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "INSERT INTO record_clock_reviews(tenant_id,sample,reason) VALUES($1,$2,'test review')",
    )
    .bind(t)
    .bind(sample)
    .execute(&mut *tx)
    .await?;
    sqlx::raw_sql(
        "RESET SESSION AUTHORIZATION;
        REVOKE SELECT,UPDATE ON record_clock_policy FROM pg_monitor;
        REVOKE SELECT ON record_clock_samples FROM pg_monitor;
        REVOKE INSERT ON record_clock_reviews FROM pg_monitor;",
    )
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

#[sqlx::test]
async fn clock_supervision(pool: PgPool) -> anyhow::Result<()> {
    let f = setup(&pool).await?;
    let t = f.tenant;
    for (sync, skew) in [(false, 0), (true, -10), (true, 10)] {
        let bad = sample_clock(&pool, t, sync, skew).await?;
        assert!(review_clock(&pool, t, bad).await.is_err());
        assert_eq!(f.call(&f.writer, original(), 503).await["error"], "Clock");
        let ok = sample_clock(&pool, t, true, 0).await?;
        f.call(&f.writer, original(), 503).await;
        assert!(
            sqlx::query(
                "INSERT INTO record_clock_reviews(tenant_id,sample,reason) VALUES($1,$2,'self')"
            )
            .bind(t)
            .bind(ok)
            .execute(&pool)
            .await
            .is_err()
        );
        let fresh = sample_clock(&pool, t, true, 0).await?;
        review_clock(&pool, t, fresh).await?;
    }
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM record_versions")
            .fetch_one(&pool)
            .await?,
        0
    );
    assert_eq!(sqlx::query_scalar::<_,i64>("SELECT count(*) FROM record_events WHERE body->>'outcome'='failure' AND body#>>'{clock,trusted}'='false'").fetch_one(&pool).await?,6);
    let mut a = original();
    a["metadata"]["observed_at"] = json!("2026-01-01T08:00:00+08:00");
    let v = f.call(&f.writer, a, 200).await;
    let r = f.call(&f.writer, json!({"op":"read","version":v["version_id"]}), 200).await;
    assert_eq!(r["manifest"]["metadata"]["observed_at"], "2026-01-01T08:00:00+08:00");
    f.call(&f.reviewer, json!({"op":"verify"}), 200).await;
    Ok(())
}

#[sqlx::test]
async fn policy_and_ingress(pool: PgPool) -> anyhow::Result<()> {
    let f = setup(&pool).await?;
    let t = f.tenant;
    let shared = tarbox::api::router(pool.clone(), t, "legacy")?;
    let req = || {
        Request::post("/records")
            .header("content-type", "application/json")
            .body(Body::from("{"))
            .unwrap()
    };
    let mut authenticated = req();
    authenticated.headers_mut().insert("authorization", "Bearer legacy".parse()?);
    assert_eq!(shared.oneshot(authenticated).await?.status(), 404);
    assert_eq!(f.app.clone().oneshot(req()).await?.status(), 400);
    f.call(&Uuid::new_v4().to_string(), original(), 403).await;
    let statuses: Vec<i16> = sqlx::query_scalar(
        "SELECT status FROM record_ingress WHERE phase='response' ORDER BY status",
    )
    .fetch_all(&pool)
    .await?;
    assert_eq!(statuses, vec![400, 403]);
    assert!(sqlx::query("TRUNCATE record_ingress").execute(&pool).await.is_err());
    let old = "0".repeat(64);
    assert!(policy::router(pool.clone(), t, old, GATEWAY).await.is_err());
    sqlx::query("UPDATE record_policy SET max_bytes=max_bytes+1,policy_id=gen_random_uuid()")
        .execute(&pool)
        .await?;
    f.call(&f.writer, original(), 503).await;
    let admin: Uuid =
        sqlx::query_scalar("SELECT principal_id FROM record_grants WHERE subject='reviewer'")
            .fetch_one(&pool)
            .await?;
    let msg = policy::message(
        &pool,
        t,
        admin,
        "regulated",
        tarbox::Timestamp::now() + time::Duration::hours(1),
    )
    .await?;
    let pin = policy::publish(&pool, &msg).await?;
    assert!(policy::publish(&pool, &msg).await.is_err());
    f.call(&f.writer, original(), 503).await;
    let app = policy::router(pool.clone(), t, pin, GATEWAY).await?;
    assert_eq!(send(&app, &f.reviewer, Uuid::new_v4(), json!({"op":"verify"})).await.0, 403);
    assert_eq!(send(&app, &f.writer, Uuid::new_v4(), original()).await.0, 200);
    sqlx::query("UPDATE record_anchor_policy SET max_pending=max_pending+1").execute(&pool).await?;
    assert_eq!(send(&app, &f.writer, Uuid::new_v4(), original()).await.0, 503);
    sqlx::query("ALTER TABLE record_ingress ADD CONSTRAINT reject_new CHECK(false) NOT VALID")
        .execute(&pool)
        .await?;
    sqlx::query("UPDATE record_anchor_policy SET max_pending=max_pending-1").execute(&pool).await?;
    let mut another = original();
    another["path"] = json!("/unlogged");
    assert_eq!(send(&app, &f.writer, Uuid::new_v4(), another).await.0, 503);
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM record_versions")
            .fetch_one(&pool)
            .await?,
        1
    );
    Ok(())
}

#[sqlx::test]
async fn missed_clock_heartbeat(pool: PgPool) -> anyhow::Result<()> {
    let f = setup_limits(&pool, 1000, 1).await?;
    tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
    f.call(&f.writer, original(), 503).await;
    sample_clock(&pool, f.tenant, true, 0).await?;
    f.call(&f.writer, original(), 503).await;
    let sample = sample_clock(&pool, f.tenant, true, 0).await?;
    review_clock(&pool, f.tenant, sample).await?;
    f.call(&f.writer, original(), 200).await;
    Ok(())
}

#[cfg(target_os = "linux")]
#[sqlx::test]
#[ignore = "Requires curl, jq and a local loopback listener"]
async fn scheduled_scrub(pool: PgPool) -> anyhow::Result<()> {
    let f = setup(&pool).await?;
    f.call(&f.writer, original(), 200).await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let origin = format!("http://{}", listener.local_addr()?);
    // The scheduler authenticates to an external gateway, never to Tarbox directly.
    let tenant = f.tenant;
    let gateway = f.app.layer(axum::middleware::from_fn(
        move |mut req: axum::extract::Request, next: axum::middleware::Next| async move {
            let h = req.headers_mut();
            assert_eq!(h["authorization"], "Bearer scheduler-service-token-for-test-01");
            h.insert("authorization", format!("Bearer {GATEWAY}").parse().unwrap());
            h.insert("x-tarbox-issuer", "test".parse().unwrap());
            h.insert("x-tarbox-subject", "reviewer".parse().unwrap());
            h.insert("x-tarbox-tenant", tenant.to_string().parse().unwrap());
            next.run(req).await
        },
    ));
    let server = tokio::spawn(async move { axum::serve(listener, gateway).await.unwrap() });
    let dir = tempfile::tempdir()?;
    let key = dir.path().join("token");
    std::fs::write(&key, "scheduler-service-token-for-test-01")?;
    let run = || {
        let mut cmd = tokio::process::Command::new(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/scripts/record-scrub.sh"
        ));
        cmd.arg(&origin).arg(&key);
        async move { cmd.output().await }
    };
    let out = run().await?;
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(serde_json::from_slice::<Value>(&out.stdout)?["through"], "3");
    sqlx::query("ALTER TABLE record_versions DISABLE TRIGGER immutable_rows")
        .execute(&pool)
        .await?;
    sqlx::query("UPDATE record_versions SET content='corrupt'").execute(&pool).await?;
    let out = run().await?;
    assert!(!out.status.success());
    assert!(!String::from_utf8_lossy(&out.stderr).contains("scheduler-service-token-for-test-01"));
    server.abort();
    Ok(())
}

#[sqlx::test]
async fn retired_signing(pool: PgPool) -> anyhow::Result<()> {
    let f = setup(&pool).await?;
    for op in ["signature_challenge", "sign"] {
        let request = Request::post("/records")
            .header("authorization", format!("Bearer {}", f.reviewer))
            .header("content-type", "application/json")
            .body(Body::from(
                json!({"request_id":Uuid::new_v4(),"action":{"op":op}}).to_string(),
            ))?;
        assert_eq!(f.app.clone().oneshot(request).await?.status(), 422);
    }
    assert!(sqlx::query_scalar::<_,bool>("SELECT to_regclass('record_signing_keys') IS NULL
        AND to_regclass('record_key_revocations') IS NULL
        AND NOT EXISTS (SELECT FROM information_schema.columns WHERE table_name='record_publications'
        AND column_name IN ('signature','legacy_proof'))").fetch_one(&pool).await?);
    Ok(())
}

#[sqlx::test(migrations = false)]
async fn retire_populated_keys(pool: PgPool) -> anyhow::Result<()> {
    let migrations = sqlx::migrate!();
    let mut conn = pool.acquire().await?;
    for migration in migrations.iter() {
        if migration.version == 20261219000011 {
            sqlx::raw_sql("INSERT INTO tenants(tenant_name,root_inode_id) VALUES ('previous',1);
                INSERT INTO record_policy SELECT tenant_id,gen_random_uuid(),100,false FROM tenants WHERE tenant_name='previous';
                INSERT INTO record_signing_keys(tenant_id,key_id,principal_id,issuer,subject,public_key,enrollment_ref,expires_at)
                    SELECT tenant_id,gen_random_uuid(),gen_random_uuid(),'issuer','subject',sha256('key'),'ref',now()+interval '1 hour' FROM record_policy;
                INSERT INTO record_key_revocations(tenant_id,key_id,reason) SELECT tenant_id,key_id,'test' FROM record_signing_keys;
                INSERT INTO record_publications(tenant_id,generation,policy_id,statement,signature)
                    SELECT tenant_id,1,policy_id,'{}',repeat('a',64)::bytea FROM record_policy;").execute(&mut *conn).await?;
        }
        sqlx::raw_sql(migration.sql.clone()).execute(&mut *conn).await?;
        if migration.version == 20261219000011 {
            break;
        }
    }
    assert!(sqlx::query_scalar::<_,bool>("SELECT legacy_proof=repeat('a',64)::bytea AND public_key=sha256('key') AND reason='test'
        FROM legacy_record_signing_keys JOIN legacy_record_key_revocations USING(tenant_id,key_id)
        JOIN record_publications USING(tenant_id)").fetch_one(&mut *conn).await?);
    assert!(sqlx::query("INSERT INTO legacy_record_signing_keys SELECT * FROM legacy_record_signing_keys WHERE false").execute(&mut *conn).await.is_err());
    sqlx::query(
        "INSERT INTO record_publications(tenant_id,generation,policy_id,statement)
        SELECT tenant_id,2,gen_random_uuid(),'{}' FROM record_policy",
    )
    .execute(&mut *conn)
    .await?;
    Ok(())
}

#[sqlx::test]
async fn gateway_boundary(pool: PgPool) -> anyhow::Result<()> {
    let f = setup(&pool).await?;
    let request = || {
        Request::post("/records")
            .header("content-type", "application/json")
            .header("authorization", format!("Bearer {GATEWAY}"))
            .header("x-tarbox-tenant", f.tenant.to_string())
            .header("x-tarbox-issuer", "test")
            .header("x-tarbox-subject", "writer")
            .header("x-tarbox-session", "run-123")
            .body(Body::from(json!({"request_id":Uuid::new_v4(),"action":original()}).to_string()))
            .unwrap()
    };
    for (name, value) in [
        ("authorization", "Bearer 00000000000000000000000000000000"),
        ("x-tarbox-issuer", "unknown"),
        ("x-tarbox-tenant", "00000000-0000-0000-0000-000000000000"),
        ("x-tarbox-session", "a,b"),
        ("x-tarbox-delegated-by", "invalid"),
    ] {
        let mut r = request();
        r.headers_mut().insert(name, value.parse()?);
        assert_eq!(f.app.clone().oneshot(r).await?.status(), 403);
    }
    for name in ["authorization", "x-tarbox-issuer", "x-tarbox-tenant", "x-tarbox-subject"] {
        let mut r = request();
        r.headers_mut().remove(name);
        assert_eq!(f.app.clone().oneshot(r).await?.status(), 403);
        let mut r = request();
        r.headers_mut().append(name, "extra".parse()?);
        assert_eq!(f.app.clone().oneshot(r).await?.status(), 403);
    }
    let owner = Uuid::new_v4();
    sqlx::query("UPDATE record_grants SET delegated_by=$1,kind='agent' WHERE subject='writer'")
        .bind(owner)
        .execute(&pool)
        .await?;
    assert_eq!(f.app.clone().oneshot(request()).await?.status(), 403);
    let mut r = request();
    r.headers_mut().insert("x-tarbox-delegated-by", owner.to_string().parse()?);
    assert_eq!(f.app.clone().oneshot(r).await?.status(), 200);
    let actor: Value = sqlx::query_scalar("SELECT body->'actor' FROM record_events WHERE seq=1")
        .fetch_one(&pool)
        .await?;
    assert_eq!(actor["method"], "upstream");
    assert_eq!(actor["delegated_by"], json!(owner));
    assert_eq!(actor["session_id"], "run-123");
    assert_eq!(actor["kind"], "agent");
    assert!(actor.get("credential_id").is_none());
    assert!(actor["grant_id"].is_string());
    assert!(sqlx::query_scalar::<_,bool>("SELECT to_regclass('record_credentials') IS NULL AND NOT EXISTS(SELECT FROM information_schema.columns WHERE table_name='record_grants' AND column_name IN ('token_digest','session_id'))").fetch_one(&pool).await?);
    Ok(())
}

#[sqlx::test]
async fn ambiguous_grant_fails_closed(pool: PgPool) -> anyhow::Result<()> {
    let f = setup(&pool).await?;
    sqlx::query("UPDATE record_grants SET subject='writer' WHERE subject='reviewer'")
        .execute(&pool)
        .await?;
    f.call(&f.writer, original(), 403).await;
    sqlx::query("UPDATE record_grants SET expires_at=now() WHERE access_role='reviewer'")
        .execute(&pool)
        .await?;
    f.call(&f.writer, original(), 200).await;
    Ok(())
}

#[sqlx::test(migrations = false)]
async fn migrate_personal_credentials_to_grants(pool: PgPool) -> anyhow::Result<()> {
    let mut conn = pool.acquire().await?;
    let old = Uuid::new_v4();
    for migration in sqlx::migrate!().iter() {
        if migration.version == 20261219000015 {
            sqlx::raw_sql("INSERT INTO tenants(tenant_name,root_inode_id) VALUES ('prior',1);
                INSERT INTO record_policy SELECT tenant_id,gen_random_uuid(),100,false FROM tenants WHERE tenant_name='prior';").execute(&mut *conn).await?;
            sqlx::query("INSERT INTO record_credentials(credential_id,tenant_id,token_digest,issuer,subject,display_name,principal_id,session_id,kind,access_role,expires_at,revoked_at)
                SELECT $1,tenant_id,sha256('retired'),'example','external','Actor',gen_random_uuid(),gen_random_uuid(),'user','reviewer',now()+interval '1 hour',now() FROM record_policy")
                .bind(old).execute(&mut *conn).await?;
        }
        sqlx::raw_sql(migration.sql.clone()).execute(&mut *conn).await?;
    }
    let id:Uuid=sqlx::query_scalar("SELECT grant_id FROM record_grants WHERE revoked_at IS NOT NULL AND issuer='example' AND subject='external' AND access_role='reviewer'").fetch_one(&mut *conn).await?;
    assert_eq!(id, old);
    Ok(())
}
