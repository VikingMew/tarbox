//! Run against an empty disposable database. Measures acknowledgement of
//! enqueue separately from throughput through the final database commit.
use std::time::Instant;
use tarbox::{audit::Writer, storage::*};
use uuid::Uuid;

#[tokio::main(worker_threads = 4)]
async fn main() -> anyhow::Result<()> {
    let pool = sqlx::PgPool::connect(&std::env::var("TARBOX_BENCH_DATABASE_URL")?).await?;
    sqlx::migrate!().run(&pool).await?;
    let tenant = TenantOperations::new(&pool)
        .create(CreateTenantInput { tenant_name: Uuid::new_v4().to_string() })
        .await?
        .tenant_id;
    let writer = Writer::new(&pool);
    let n = 100000;
    let mut latencies = Vec::with_capacity(n);
    let start = Instant::now();
    for i in 0..n {
        let e = CreateAuditLogInput {
            tenant_id: tenant,
            inode_id: Some(i as i64),
            operation: "read".into(),
            uid: 1000,
            gid: 1000,
            pid: Some(12),
            path: format!("/bench/{}", i % 1000),
            success: true,
            error_code: None,
            error_message: None,
            bytes_read: Some(1024),
            bytes_written: None,
            duration_ms: Some(1),
            text_changes: None,
            is_native_mount: false,
            native_source_path: None,
            metadata: Some(
                serde_json::json!({"actor":"fuse","identity":{"uid":1000,"gid":1000,"pid":12},"read_sample_rate":1.0}),
            ),
        };
        let sent = Instant::now();
        writer.record(e).await?;
        latencies.push(sent.elapsed());
    }
    writer.flush().await?;
    let rate = n as f64 / start.elapsed().as_secs_f64();
    latencies.sort_unstable();
    let p99 = latencies[n * 99 / 100];
    let repo = AuditLogOperations::new(&pool);
    let timer = Instant::now();
    let rows = repo
        .query(QueryAuditLogsInput {
            tenant_id: tenant,
            operation: Some("read".into()),
            limit: Some(100),
            start_time: None,
            end_time: None,
            uid: None,
            path_pattern: None,
            success: None,
        })
        .await?;
    let simple = timer.elapsed();
    assert_eq!(rows.len(), 100);
    let timer = Instant::now();
    let (total,unique,size):(i64,i64,i32)=sqlx::query_as("SELECT count(*),count(distinct inode_id),avg(pg_column_size(a))::int FROM audit_logs a WHERE tenant_id=$1").bind(tenant).fetch_one(&pool).await?;
    let aggregate = timer.elapsed();
    let timer = Instant::now();
    let groups=sqlx::query("SELECT path,uid,date_trunc('minute',created_at),sum(bytes_read),avg(duration_ms),count(*) FROM audit_logs WHERE tenant_id=$1 GROUP BY 1,2,3 ORDER BY count(*) DESC").bind(tenant).fetch_all(&pool).await?;
    let analysis = timer.elapsed();
    assert!(groups.len() >= 1000);
    println!(
        "committed={total} distinct={unique} rows/s={rate:.0} enqueue_p99={p99:?} query={simple:?} aggregate={aggregate:?} analysis={analysis:?} row_bytes={size}"
    );
    assert_eq!((total, unique), (n as i64, n as i64));
    writer.shutdown().await?;
    anyhow::ensure!(
        rate > 50000.
            && p99.as_millis() < 10
            && simple.as_millis() < 100
            && aggregate.as_secs() < 1
            && analysis.as_secs() < 10,
        "Audit performance gate failed"
    );
    Ok(())
}
