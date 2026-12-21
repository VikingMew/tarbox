//! Database mutations persist their evidence on the caller transaction.
//! Observations and failures use the bounded writer with commit acknowledgements.
mod config;
mod metrics;
pub mod query;
mod queue;
mod sampler;
use crate::fs::FsResult;
use crate::storage::{AuditLogOperations, CreateAuditLogInput};
pub use config::{AuditConfig, Rule, Sampling};
use serde_json::{Value, json};
use sqlx::PgPool;
use tokio::sync::{mpsc, oneshot};
use uuid::Uuid;

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Level {
    None,
    Basic,
    Standard,
    Full,
    Debug,
}

impl Level {
    fn records(self, op: &str) -> bool {
        self >= match op {
            "stat" => Self::Full,
            "read" | "list" => Self::Standard,
            _ => Self::Basic,
        }
    }
}

tokio::task_local! {
    pub(crate) static UPSTREAM: crate::upstream::Identity;
    static OPERATION: Operation;
    static ROUTE: std::cell::RefCell<Option<Value>>;
    pub(crate) static ACTOR: (&'static str,i32,i32,Option<i32>);
}

pub(crate) fn route(value: Value) {
    let _ = ROUTE.try_with(|r| r.replace(Some(value)));
}

#[derive(Clone)]
pub struct Writer {
    config: std::sync::Arc<AuditConfig>,
    failures: prometheus::IntCounter,
    sampler: sampler::State,
    queue: mpsc::Sender<queue::Message>,
}
struct Operation {
    tenant: Uuid,
    op: String,
    path: String,
    level: Level,
    rate: f64,
    start: std::time::Instant,
    inserted: std::cell::Cell<bool>,
}
impl Writer {
    pub fn new(pool: &PgPool) -> Self {
        Self::with_config(pool, AuditConfig::load().expect("Invalid audit configuration"))
            .expect("Validated configuration")
    }
    pub fn with_level(pool: &PgPool, level: Level) -> Self {
        let mut cfg = AuditConfig::load().expect("Invalid audit configuration");
        cfg.level = level;
        Self::with_config(pool, cfg).expect("Validated configuration")
    }
    pub(crate) async fn callback(
        &self,
        tenant: Uuid,
        op: &str,
        path: &str,
        start: std::time::Instant,
        errno: Option<i32>,
    ) {
        let (level, rate) = self.config.select(tenant, path, op);
        // Core operations have their own rows. The callback row represents the kernel result.
        if level == Level::None || errno.is_none() && level < Level::Full {
            return;
        }
        let ctx = Operation {
            tenant,
            op: format!("fuse.{op}"),
            path: path.to_owned(),
            start,
            level,
            rate,
            inserted: false.into(),
        };
        let mut event = ROUTE
            .scope(Default::default(), async move { ctx.event(Details::default(), None) })
            .await
            .expect("callback enabled");
        event.error_code = errno;
        event.error_message = errno.map(|e| std::io::Error::from_raw_os_error(e).to_string());
        event.success = errno.is_none();
        if let Err(e) = self.record_sync(event).await {
            tracing::error!(%e,"FUSE audit failed");
        }
    }
    pub(crate) fn diff_enabled(&self, size: usize) -> bool {
        self.config.text_diff && size <= self.config.max_diff_bytes
    }
    pub(crate) async fn run<T>(
        &self,
        tenant: Uuid,
        op: &str,
        path: &str,
        action: impl Future<Output = FsResult<T>>,
        details: impl FnOnce(&T) -> Details,
    ) -> FsResult<T> {
        let (level, rate) = self.config.select(tenant, path, op);
        let ctx = Operation {
            tenant,
            op: op.into(),
            path: path.into(),
            level,
            rate,
            start: std::time::Instant::now(),
            inserted: false.into(),
        };
        OPERATION
            .scope(
                ctx,
                ROUTE.scope(Default::default(), async {
                    let result = action.await;
                    let event = OPERATION.with(|ctx| {
                        if result.is_ok() && ctx.inserted.get() {
                            metrics::METRICS.recorded.inc();
                            return None;
                        }
                        ctx.event(
                            result.as_ref().map(details).unwrap_or_default(),
                            result.as_ref().err(),
                        )
                    });
                    if let Some(e) = event {
                        let sample =
                            e.success && matches!(op, "read" | "list" | "stat") && !shared();
                        if let Some(e) = if sample { self.sample(e, rate) } else { Some(e) }
                            && let Err(error) = self.record_sync(e).await
                        {
                            tracing::error!(%tenant,op,%error,"Audit event was not persisted");
                            if result.is_ok() {
                                return Err(crate::fs::FsError::Storage(error));
                            }
                        }
                    }
                    result
                }),
            )
            .await
    }
}

fn shared() -> bool {
    ROUTE.with(|r| r.borrow().as_ref().is_some_and(|v| v["publication"].is_string()))
}
impl Operation {
    fn event(&self, d: Details, error: Option<&crate::fs::FsError>) -> Option<CreateAuditLogInput> {
        if !shared()
            && (self.level == Level::None || error.is_none() && !self.level.records(&self.op))
        {
            return None;
        }
        let route = ROUTE.with(|r| r.borrow().clone());
        let elapsed = self.start.elapsed();
        let tenant = self.tenant;
        let op = self.op.as_str();
        let path = &self.path;
        let (actor, uid, gid, pid) =
            ACTOR.try_with(|a| *a).unwrap_or(("local", -1, -1, Some(std::process::id() as i32)));
        let mut metadata = json!({"read_sample_rate":self.rate,"actor":actor,"identity": {"uid":uid,"gid":gid,"pid":pid},
            "before_hash":d.before,"after_hash":d.after,"destination":d.destination,"layer_id":d.layer});
        if let Ok(identity) = UPSTREAM.try_with(|identity| json!(identity)) {
            metadata["identity"]["upstream"] = identity;
        }
        if let Some(route) = route {
            metadata["mount"] = route;
        }
        if self.level == Level::Debug {
            metadata["elapsed_us"] = json!(elapsed.as_micros() as u64);
        }
        let event = CreateAuditLogInput {
            tenant_id: tenant,
            inode_id: d.inode,
            operation: op.into(),
            uid,
            gid,
            pid,
            path: path.replace('\0', "\\0"),
            success: error.is_none(),
            error_code: None,
            error_message: error.map(|e| match e {
                crate::fs::FsError::Storage(_) => "storage error".into(),
                _ => e.to_string().replace('\0', "\\0"),
            }),
            bytes_read: d.read,
            bytes_written: d.written,
            duration_ms: Some(elapsed.as_millis().min(i32::MAX as u128) as i32),
            text_changes: d.diff,
            is_native_mount: false,
            native_source_path: None,
            metadata: Some(metadata),
        };
        Some(event)
    }
}

// Called before COMMIT. Failure aborts the mutation. Only the enclosing
// operation may acknowledge success, after COMMIT has actually returned.
pub(crate) async fn persist(
    conn: &mut sqlx::PgConnection,
    tenant: Uuid,
    details: Details,
) -> anyhow::Result<()> {
    let event = OPERATION
        .try_with(|ctx| {
            if tenant != ctx.tenant || ctx.inserted.get() {
                return None;
            }
            ctx.event(details, None)
        })
        .ok()
        .flatten();
    if let Some(event) = event {
        AuditLogOperations::insert_in(conn, event).await?;
        OPERATION.with(|ctx| ctx.inserted.set(true));
    }
    Ok(())
}
pub(crate) async fn layer(
    conn: &mut sqlx::PgConnection,
    tenant: Uuid,
    id: Uuid,
) -> anyhow::Result<()> {
    persist(conn, tenant, Details { layer: Some(id), ..Default::default() }).await
}
pub(crate) async fn inode(
    conn: &mut sqlx::PgConnection,
    tenant: Uuid,
    id: i64,
) -> anyhow::Result<()> {
    persist(conn, tenant, Details { inode: Some(id), ..Default::default() }).await
}
pub(crate) fn full() -> bool {
    OPERATION.try_with(|o| o.level >= Level::Full).unwrap_or(false)
}

#[derive(Default, Clone)]
pub(crate) struct Details {
    pub inode: Option<i64>,
    pub layer: Option<Uuid>,
    pub read: Option<i64>,
    pub written: Option<i64>,
    pub before: Option<String>,
    pub after: Option<String>,
    pub diff: Option<Value>,
    pub destination: Option<String>,
}

pub fn csv(value: &str) -> String {
    // Treat all user-provided strings as text, including leading whitespace.
    let prefix = if value.trim_start().starts_with(['=', '+', '-', '@'])
        || value.starts_with(['\t', '\r', '\n'])
    {
        "'"
    } else {
        ""
    };
    format!("\"{prefix}{}\"", value.replace('"', "\"\""))
}
pub async fn notification(
    pool: &PgPool,
    tenant: Uuid,
    payload: &str,
) -> anyhow::Result<Option<crate::storage::AuditLog>> {
    let Some((date, id)) = payload.split_once('/') else { return Ok(None) };
    let (Ok(date), Ok(id)) = (
        time::Date::parse(date, time::macros::format_description!("[year]-[month]-[day]")),
        id.parse::<i64>(),
    ) else {
        return Ok(None);
    };
    Ok(sqlx::query_as("SELECT * FROM audit_logs WHERE tenant_id=$1 AND log_date=$2 AND log_id=$3")
        .bind(tenant)
        .bind(date)
        .bind(id)
        .fetch_optional(pool)
        .await?)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn levels() {
        assert!(!Level::None.records("write"));
        assert!(Level::Basic.records("write"));
        assert!(!Level::Basic.records("read"));
        assert!(Level::Standard.records("read"));
        assert!(!Level::Standard.records("stat"));
        assert!(Level::Full.records("stat"));
        assert!(Level::Debug.records("list"));
    }
}

#[cfg(test)]
mod policy_tests {
    use super::*;
    use crate::{Timestamp, storage::QueryAuditLogsInput};
    use query::*;
    #[test]
    fn config_rules() {
        let t = Uuid::new_v4();
        let c = AuditConfig::parse(include_str!("../config/audit.toml")).unwrap();
        assert_eq!(c.select(t, "/sensitive//a", "read"), (Level::Full, 1.));
        assert_eq!(c.select(t, "/sensitive2/a", "stat"), (Level::Standard, 1.));
        let c = AuditConfig::parse(&format!(
            r#"[audit]
level="basic"
[[audit.rules]]
tenant_id="{t}"
level="debug"
rate=0.25
[audit.sampling]
list_operations=0.2
"#
        ))
        .unwrap();
        assert_eq!(c.select(t, "/", "list"), (Level::Debug, 0.25));
        assert_eq!(c.select(Uuid::nil(), "/", "list"), (Level::Basic, 0.2));
        for bad in [
            "queue_size=0",
            "batch_size=0",
            "batch_timeout_ms=99999",
            "level='bogus'",
            "wrong=1",
            "[audit.sampling]\nper_second=0",
            "[audit.sampling]\nread_operations=-0.1",
            "[[audit.rules]]\nlevel='full'",
            "[[audit.rules]]\nlevel='full'\npath='/*/x'",
        ] {
            assert!(AuditConfig::parse(&format!("[audit]\n{bad}")).is_err(), "{bad}");
        }
    }
    #[test]
    fn probability_and_rate() {
        let mut sampler = sampler::Sampler::default();
        assert!(!sampler.allow(0., None));
        assert!(sampler.allow(1., Some(1)));
        assert!(!sampler.allow(1., Some(1)));
        assert!(sampler.allow(1., None));
        assert_eq!(csv("=cmd"), "\"'=cmd\"");
        assert_eq!(csv("a\"b"), "\"a\"\"b\"");
    }
    fn lazy() -> PgPool {
        PgPool::connect_lazy("postgres://localhost/demo").unwrap()
    }
    #[tokio::test]
    async fn failed_worker_never_acknowledges() {
        let pool = lazy();
        pool.close().await;
        let writer = Writer::with_level(&pool, Level::Debug);
        let t = Uuid::new_v4();
        let r = writer.run(t, "stat", "/file", async { Ok(()) }, |_| Details::default()).await;
        assert!(r.is_err());
        assert!(!writer.healthy());
        assert!(writer.flush().await.is_err());
        assert!(writer.prometheus().unwrap().contains("tarbox_audit_events_total"));
        assert!(writer.shutdown().await.is_err());
        let no = Writer::with_level(&pool, Level::None);
        assert!(
            no.run(t, "write", "/file", async { Ok(()) }, |_| Details::default()).await.is_ok()
        );
        assert!(no.shutdown().await.is_ok());
    }
    #[tokio::test]
    async fn captured_operation() {
        let (tx, mut rx) = mpsc::channel(10);
        let mut writer = Writer::with_level(&lazy(), Level::Debug);
        writer.queue = tx;
        let t = Uuid::new_v4();
        let consumer = tokio::spawn(async move {
            let mut events = Vec::new();
            while let Some(queue::Message::Event(e, ack)) = rx.recv().await {
                events.push(*e);
                if let Some(ack) = ack {
                    ack.send(()).unwrap();
                }
            }
            events
        });
        ACTOR
            .scope(
                ("fuse", 22, 23, Some(24)),
                writer.callback(t, "lookup", "/a", std::time::Instant::now(), Some(2)),
            )
            .await;
        let _ = writer
            .run(
                t,
                "read",
                "/bad",
                async {
                    route(json!({"publication":"test"}));
                    Err::<(), _>(crate::fs::FsError::PathNotFound("/bad".into()))
                },
                |_| Details::default(),
            )
            .await;
        writer
            .run(t, "write", "/file", async { Ok(12) }, |n| Details {
                written: Some(*n),
                ..Default::default()
            })
            .await
            .unwrap();
        drop(writer);
        let events = consumer.await.unwrap();
        assert_eq!(events[0].error_code, Some(2));
        assert_eq!(events[0].uid, 22);
        assert_eq!(events[1].metadata.as_ref().unwrap()["mount"]["publication"], "test");
        assert!(!events[1].success);
        assert_eq!(events[2].bytes_written, Some(12));
        assert!(events[2].metadata.as_ref().unwrap()["elapsed_us"].is_number());
    }
    #[tokio::test]
    async fn query_validation() {
        let pool = lazy();
        pool.close().await;
        let t = Uuid::nil();
        let end = Timestamp::now();
        let start = end - time::Duration::hours(1);
        let input = QueryAuditLogsInput {
            tenant_id: t,
            start_time: None,
            end_time: None,
            operation: None,
            uid: Some(1),
            success: Some(true),
            path_pattern: None,
            limit: Some(1),
        };
        for asc in [true, false] {
            let q = AuditQueryBuilder::from_input(input.clone())
                .operation("write")
                .path("/%")
                .ascending(asc)
                .text_file_only(true)
                .time_range(start, end);
            assert!(q.execute(&pool, Some((end, 3))).await.is_err());
        }
        for g in [Group::Agent, Group::Uid, Group::Actor, Group::Operation, Group::Path] {
            for b in [Bucket::Day, Bucket::Hour, Bucket::Minute] {
                let q = AggregateQuery::new(t, start, end).group_by(g).time_bucket(Some(b));
                assert!(q.execute(&pool).await.is_err());
            }
        }
        assert!(AggregateQuery::new(t, end, start).anomalies(&pool).await.is_err());
        assert!(notification(&pool, t, "bad").await.unwrap().is_none());
        assert!(notification(&pool, t, "bad/date").await.unwrap().is_none());
    }
}
