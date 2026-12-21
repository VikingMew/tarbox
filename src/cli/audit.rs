use anyhow::{Result, ensure};
use clap::{Args, Subcommand, ValueEnum};
use sqlx::PgPool;
use std::{io::Write, path::PathBuf};
use tarbox::{Timestamp, audit::query::*, storage::*};
use uuid::Uuid;

#[derive(Args)]
pub struct Audit {
    #[command(subcommand)]
    command: Option<Action>,
    #[command(flatten)]
    legacy: Filters,
}
#[derive(Args, Default)]
struct Filters {
    #[arg(long)]
    operation: Option<String>,
    #[arg(long)]
    uid: Option<i32>,
    #[arg(long, alias = "path")]
    path_pattern: Option<String>,
    #[arg(long)]
    start_time: Option<Timestamp>,
    #[arg(long)]
    end_time: Option<Timestamp>,
    #[arg(long, conflicts_with = "start_time")]
    time_range: Option<String>,
    #[arg(long,value_parser=clap::value_parser!(i64).range(1..))]
    limit: Option<i64>,
    #[arg(long)]
    text_file_only: bool,
    #[arg(long)]
    ascending: bool,
}
#[derive(Clone, Copy, ValueEnum)]
enum Format {
    Json,
    Csv,
}
#[derive(Subcommand)]
enum Action {
    Query(Filters),
    Stats {
        #[arg(long, default_value = "operation")]
        group_by: Group,
        #[arg(long)]
        bucket: Option<Bucket>,
        #[arg(long, default_value = "24h")]
        time_range: String,
        #[arg(long)]
        anomalies: bool,
    },
    Export {
        #[command(flatten)]
        filters: Filters,
        #[arg(long, default_value = "json")]
        format: Format,
        #[arg(long)]
        output: PathBuf,
    },
    /// Count or archive retention candidates. Append-only evidence is preserved.
    Cleanup {
        #[arg(long)]
        before: Timestamp,
        #[arg(long)]
        dry_run: bool,
        /// Explicitly detach whole expired tenant-only partitions as sealed tables.
        #[arg(long, required_unless_present = "dry_run", conflicts_with = "dry_run")]
        archive: bool,
    },
    Watch {
        /// operation=read, uid=123, or success=false
        #[arg(long)]
        filter: Option<String>,
    },
}
fn range(s: &str) -> Result<time::Duration> {
    let n: i64 = s
        .strip_suffix('h')
        .ok_or_else(|| anyhow::anyhow!("Use hours, for example 24h"))?
        .parse()?;
    ensure!((1..=87600).contains(&n), "Invalid number of hours");
    Ok(time::Duration::hours(n))
}
impl Audit {
    pub async fn run(self, pool: &PgPool, tenant: Uuid) -> Result<()> {
        let (f, output, format) = match self.command {
            None => (self.legacy, None, Format::Json),
            Some(Action::Query(f)) => (f, None, Format::Json),
            Some(Action::Export { filters, format, output }) => (filters, Some(output), format),
            Some(Action::Stats { group_by, bucket, time_range, anomalies }) => {
                let end = Timestamp::now();
                let q = AggregateQuery::new(tenant, end - range(&time_range)?, end)
                    .group_by(group_by)
                    .time_bucket(bucket);
                let rows =
                    if anomalies { q.anomalies(pool).await? } else { q.execute(pool).await? };
                println!("{}", serde_json::to_string(&rows)?);
                return Ok(());
            }
            Some(Action::Cleanup { before, dry_run, archive }) => {
                ensure!(
                    before < Timestamp::now() && (dry_run || archive),
                    "Choose a past cutoff and --dry-run or --archive"
                );
                let rows: Vec<(String, i64)> =
                    sqlx::query_as("SELECT * FROM archive_audit_months($1,$2,$3)")
                        .bind(tenant)
                        .bind(before)
                        .bind(dry_run)
                        .fetch_all(pool)
                        .await?;
                for (name, count) in &rows {
                    eprintln!("{name} {count}");
                }
                println!("{}", rows.iter().map(|v| v.1).sum::<i64>());
                return Ok(());
            }
            Some(Action::Watch { filter }) => return watch(pool, tenant, filter.as_deref()).await,
        };
        let end = f.end_time.unwrap_or_else(Timestamp::now);
        let start = match f.time_range {
            Some(s) => Some(end - range(&s)?),
            None => f.start_time,
        };
        let mut remaining = f.limit.unwrap_or(if output.is_some() { i64::MAX } else { 100 });
        let array = output.is_some() && matches!(format, Format::Json);
        let mut out: Box<dyn Write> = match output {
            Some(path) => Box::new(std::io::BufWriter::new(std::fs::File::create_new(path)?)),
            None => Box::new(std::io::stdout()),
        };
        if array {
            write!(out, "[")?
        }
        if matches!(format, Format::Csv) {
            writeln!(out, "log_id,created_at,operation,path,success,event_json")?
        }
        let mut cursor = None;
        while remaining > 0 {
            let input = QueryAuditLogsInput {
                tenant_id: tenant,
                start_time: start,
                end_time: Some(end),
                operation: f.operation.clone(),
                uid: f.uid,
                path_pattern: f.path_pattern.clone(),
                success: None,
                limit: Some(remaining.min(1000)),
            };
            let rows = AuditQueryBuilder::from_input(input)
                .text_file_only(f.text_file_only)
                .ascending(f.ascending)
                .execute(pool, cursor)
                .await?;
            if rows.is_empty() {
                break;
            }
            for e in rows {
                let json = serde_json::to_string(&e)?;
                match format {
                    Format::Csv => writeln!(
                        out,
                        "{},{},{},{},{},{}",
                        e.log_id,
                        e.created_at,
                        tarbox::audit::csv(&e.operation),
                        tarbox::audit::csv(&e.path),
                        e.success,
                        tarbox::audit::csv(&json)
                    )?,
                    Format::Json => {
                        if array && cursor.is_some() {
                            write!(out, ",")?
                        }
                        writeln!(out, "{json}")?
                    }
                }
                cursor = Some((e.created_at, e.log_id));
                remaining -= 1;
            }
        }
        if array {
            writeln!(out, "]")?
        }
        out.flush()?;
        Ok(())
    }
}
async fn watch(pool: &PgPool, tenant: Uuid, filter: Option<&str>) -> Result<()> {
    let mut operation = None;
    let mut uid = None;
    let mut success = None;
    if let Some(f) = filter {
        match f.split_once('=') {
            Some(("operation", op)) => operation = Some(op),
            Some(("uid", id)) => uid = Some(id.parse::<i32>()?),
            Some(("success", v)) => success = Some(v.parse::<bool>()?),
            _ => anyhow::bail!("Invalid watch filter"),
        }
    }
    let mut listener = sqlx::postgres::PgListener::connect_with(pool).await?;
    listener.listen(&format!("tarbox_{}", tenant.simple())).await?;
    loop {
        let msg = listener
            .try_recv()
            .await?
            .ok_or_else(|| anyhow::anyhow!("Disconnected, replay from audit query"))?;
        if let Some(e) = tarbox::audit::notification(pool, tenant, msg.payload()).await?
            && operation.is_none_or(|op| op == e.operation)
            && uid.is_none_or(|u| u == e.uid)
            && success.is_none_or(|v| v == e.success)
        {
            println!("{}", serde_json::to_string(&e)?);
        }
    }
}
