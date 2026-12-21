use crate::{
    Timestamp,
    storage::{AuditLog, AuditLogOperations, QueryAuditLogsInput},
};
use serde_json::Value;
use sqlx::PgPool;
use uuid::Uuid;

pub struct AuditQueryBuilder {
    input: QueryAuditLogsInput,
    text: bool,
    ascending: bool,
}
impl AuditQueryBuilder {
    pub fn from_input(input: QueryAuditLogsInput) -> Self {
        Self { input, text: false, ascending: false }
    }
    pub fn operation(mut self, op: &str) -> Self {
        self.input.operation = Some(op.into());
        self
    }
    pub fn path(mut self, path: &str) -> Self {
        self.input.path_pattern = Some(path.into());
        self
    }
    pub fn time_range(mut self, start: Timestamp, end: Timestamp) -> Self {
        self.input.start_time = Some(start);
        self.input.end_time = Some(end);
        self
    }
    pub fn text_file_only(mut self, only: bool) -> Self {
        self.text = only;
        self
    }
    pub fn ascending(mut self, asc: bool) -> Self {
        self.ascending = asc;
        self
    }
    pub async fn execute(
        self,
        pool: &PgPool,
        cursor: Option<(Timestamp, i64)>,
    ) -> anyhow::Result<Vec<AuditLog>> {
        anyhow::ensure!(
            self.input.start_time.zip(self.input.end_time).is_none_or(|(a, b)| a <= b),
            "Invalid time range"
        );
        AuditLogOperations::new(pool).filtered(self.input, cursor, self.text, self.ascending).await
    }
}

#[derive(Clone, Copy, Debug, clap::ValueEnum, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Group {
    Operation,
    Uid,
    Path,
    Actor,
    Agent,
}
#[derive(Clone, Copy, Debug, clap::ValueEnum, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Bucket {
    Minute,
    Hour,
    Day,
}
impl Group {
    fn field(self) -> &'static str {
        match self {
            Self::Operation => "operation",
            Self::Uid => "uid",
            Self::Path => "path",
            Self::Actor => "actor",
            Self::Agent => "agent",
        }
    }
}
impl Bucket {
    fn part(self) -> &'static str {
        match self {
            Self::Minute => "minute",
            Self::Hour => "hour",
            Self::Day => "day",
        }
    }
}
pub struct AggregateQuery {
    tenant: Uuid,
    start: Timestamp,
    end: Timestamp,
    group: Group,
    bucket: Option<Bucket>,
}
impl AggregateQuery {
    pub fn new(tenant: Uuid, start: Timestamp, end: Timestamp) -> Self {
        Self { tenant, start, end, group: Group::Operation, bucket: None }
    }
    pub fn group_by(mut self, group: Group) -> Self {
        self.group = group;
        self
    }
    pub fn time_bucket(mut self, bucket: Option<Bucket>) -> Self {
        self.bucket = bucket;
        self
    }
    pub async fn execute(&self, pool: &PgPool) -> anyhow::Result<Vec<Value>> {
        anyhow::ensure!(self.start <= self.end, "Invalid time range");
        Ok(sqlx::query_scalar("WITH hits AS (SELECT CASE $4::text WHEN 'operation' THEN operation WHEN 'uid' THEN uid::text WHEN 'path' THEN path WHEN 'actor' THEN metadata->>'actor' WHEN 'agent' THEN jsonb_build_array(metadata#>>'{identity,upstream,issuer}',metadata#>>'{identity,upstream,subject}')::text END k,
        date_trunc($5::text,created_at,'UTC') t,coalesce(bytes_read,0)+coalesce(bytes_written,0) bytes,duration_ms,success
        FROM audit_logs WHERE tenant_id=$1 AND created_at BETWEEN $2 AND $3)
        SELECT jsonb_build_object('group',k,'bucket',t,'count',count(*),'bytes',sum(bytes),'avg_ms',avg(duration_ms),'min_ms',min(duration_ms),'max_ms',max(duration_ms),'failures',count(*) FILTER(WHERE NOT success))
        FROM hits GROUP BY k,t ORDER BY count(*) DESC,t,k LIMIT 1000")
        .bind(self.tenant).bind(self.start).bind(self.end).bind(self.group.field()).bind(self.bucket.map(Bucket::part)).fetch_all(pool).await?)
    }
    pub async fn anomalies(&self, pool: &PgPool) -> anyhow::Result<Vec<Value>> {
        anyhow::ensure!(self.start <= self.end, "Invalid time range");
        Ok(sqlx::query_scalar("WITH hits AS (SELECT uid,metadata#>'{identity,upstream}' actor,date_trunc('minute',created_at) t,
       count(*) FILTER(WHERE operation IN ('delete','rmdir')) deletions,
       count(*) FILTER(WHERE NOT success) failures,count(distinct path) paths,
       sum(coalesce((text_changes->>'lines_deleted')::bigint,0)+coalesce((text_changes->>'lines_added')::bigint,0)+coalesce((text_changes->>'lines_modified')::bigint,0)) changed_lines
       FROM audit_logs WHERE tenant_id=$1 AND created_at BETWEEN $2 AND $3 GROUP BY 1,2,3)
       SELECT to_jsonb(hits) FROM hits WHERE deletions>=10 OR failures>=10 OR paths>=100 OR changed_lines>=1000 ORDER BY t DESC LIMIT 1000")
       .bind(self.tenant).bind(self.start).bind(self.end).fetch_all(pool).await?)
    }
}
