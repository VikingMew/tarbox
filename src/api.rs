//! Single-tenant HTTP service. The tenant and credential are bound at startup.
mod admin;
mod dto;
mod error;
mod handlers;
mod routes;
mod schema;
use crate::Timestamp;
use crate::{
    audit::{ACTOR, Writer},
    fs::{FileSystem, FsError},
    layer::LayerManager,
    storage::*,
};
pub use admin::admin_router;
use axum::{
    Json, Router,
    body::Bytes,
    extract::{Path, Query, Request, State},
    http::StatusCode,
    middleware::{self, Next},
    response::Response,
    routing::{delete, get, post},
};
use serde::Deserialize;
use sqlx::PgPool;
use uuid::Uuid;

#[derive(Clone)]
struct App {
    pool: PgPool,
    tenant: Uuid,
    audit: Writer,
    started: std::time::Instant,
    subscribers: std::sync::Arc<tokio::sync::Semaphore>,
}

impl App {
    async fn fs(&self) -> Result<FileSystem<'_>> {
        Ok(FileSystem::with_writer(&self.pool, self.tenant, self.audit.clone()).await?)
    }
    fn layers(&self) -> LayerManager<'_> {
        LayerManager::new(&self.pool, self.tenant)
    }
}

type Result<T> = std::result::Result<T, ApiError>;
struct ApiError(StatusCode);

// Normalize extractor, routing and handler errors without returning SQL, host paths or user input.
async fn error_response(mut response: Response) -> Response {
    let status = response.status();
    if status.is_client_error() || status.is_server_error() {
        let headers = response.headers_mut();
        headers.remove("content-length");
        headers.insert("content-type", axum::http::HeaderValue::from_static("application/json"));
        if status == StatusCode::UNAUTHORIZED {
            headers.insert("www-authenticate", axum::http::HeaderValue::from_static("Bearer"));
        }
        *response.body_mut()=axum::body::Body::from(serde_json::json!({"status":status.as_u16(),"error":status.canonical_reason().unwrap_or("Request failed")}).to_string());
    }
    response
}
impl axum::response::IntoResponse for ApiError {
    fn into_response(self) -> Response {
        self.0.into_response()
    }
}
impl From<FsError> for ApiError {
    fn from(e: FsError) -> Self {
        Self(match e {
            FsError::PathNotFound(_) => StatusCode::NOT_FOUND,
            FsError::AlreadyExists(_) | FsError::DirectoryNotEmpty(_) => StatusCode::CONFLICT,
            FsError::ReadOnly | FsError::Denied => StatusCode::FORBIDDEN,
            FsError::CrossDevice => StatusCode::CONFLICT,
            FsError::Storage(e) if e.to_string() == "Tenant quota exceeded" => {
                StatusCode::INSUFFICIENT_STORAGE
            }
            FsError::Storage(e) => match e.downcast_ref::<sqlx::Error>() {
                Some(sqlx::Error::Database(db))
                    if db.is_unique_violation() || db.is_foreign_key_violation() =>
                {
                    StatusCode::CONFLICT
                }
                Some(sqlx::Error::Database(db)) if db.code().as_deref() == Some("22001") => {
                    StatusCode::BAD_REQUEST
                }
                Some(sqlx::Error::PoolClosed | sqlx::Error::PoolTimedOut) => {
                    StatusCode::SERVICE_UNAVAILABLE
                }
                _ => return internal(e),
            },
            _ => StatusCode::BAD_REQUEST,
        })
    }
}
fn internal(e: impl std::fmt::Display) -> ApiError {
    tracing::error!(%e,"HTTP backend error");
    ApiError(StatusCode::INTERNAL_SERVER_ERROR)
}

async fn authenticate(
    State((expected, gateway)): State<(blake3::Hash, Option<Uuid>)>,
    req: Request,
    next: Next,
) -> Result<Response> {
    if !crate::upstream::trusted(req.headers(), expected) {
        return Err(ApiError(StatusCode::UNAUTHORIZED));
    }
    let identity = gateway
        .map(|tenant| {
            crate::upstream::Identity::read(req.headers(), tenant)
                .ok_or(ApiError(StatusCode::FORBIDDEN))
        })
        .transpose()?;
    let method = req.method().clone();
    let path = req.uri().path().to_owned();
    let started = std::time::Instant::now();
    let run = ACTOR.scope(("rest", -1, -1, None), next.run(req));
    let response = match identity {
        Some(identity) => crate::audit::UPSTREAM.scope(identity, run).await,
        None => run.await,
    };
    tracing::info!(%method,%path,status=%response.status(),elapsed_ms=started.elapsed().as_millis(),"API request");
    Ok(response)
}

pub fn router(pool: PgPool, tenant: Uuid, token: &str) -> anyhow::Result<Router> {
    router_with_level(pool, tenant, token, crate::audit::AuditConfig::load()?.level)
}

pub fn router_with_level(
    pool: PgPool,
    tenant: Uuid,
    token: &str,
    level: crate::audit::Level,
) -> anyhow::Result<Router> {
    anyhow::ensure!(
        !token.is_empty() && token.bytes().all(|b| b.is_ascii_graphic()),
        "A nonempty printable TARBOX_API_TOKEN is required"
    );
    let expected = blake3::hash(format!("Bearer {token}").as_bytes());
    files(pool, tenant, level, (expected, None))
}

pub fn gateway_router(pool: PgPool, tenant: Uuid, token: &str) -> anyhow::Result<Router> {
    let expected = crate::upstream::gateway_key(token)?;
    files(pool, tenant, crate::audit::AuditConfig::load()?.level, (expected, Some(tenant)))
}

fn files(
    pool: PgPool,
    tenant: Uuid,
    level: crate::audit::Level,
    expected: (blake3::Hash, Option<Uuid>),
) -> anyhow::Result<Router> {
    let mut config = crate::audit::AuditConfig::load()?;
    config.level = level;
    let audit = Writer::with_config(&pool, config)?;
    Ok(Router::new()
        .merge(routes::composition::routes())
        .route("/openapi.json", get(schema::files))
        .route("/fs/stat", get(stat))
        .route("/fs/list", get(list))
        .route("/fs/read", get(read))
        .route("/fs/write", post(write))
        .route("/fs/create", post(create))
        .route("/fs/mkdir", post(mkdir))
        .route("/fs/remove", delete(remove))
        .route("/fs/rename", post(rename))
        .route("/fs/copy", post(copy))
        .route("/files/content", get(content))
        .route("/files/history", get(history))
        .route("/files/diff", get(diff))
        .route("/layers/checkpoint", post(checkpoint))
        .route("/layers/switch", post(switch))
        .route("/audit/query", get(query))
        .route("/audit/stats", get(stats))
        .route("/audit/analysis", get(analysis))
        .route("/audit/metrics", get(audit_metrics))
        .route("/audit/user-activity", get(activity))
        .route("/audit/stream", get(stream))
        .route("/system/status", get(status))
        .route("/system/metrics", get(metrics))
        .route("/layers", get(layers))
        .route("/layers/current", get(current))
        .route("/layers/squash", post(squash))
        .route("/layers/{id}", get(layer).delete(delete_layer))
        .route("/layers/{id}/changes", get(changes))
        .route(
            "/system/cache/flush",
            post(|| async {
                crate::cache::flush();
                StatusCode::NO_CONTENT
            }),
        )
        .layer(middleware::from_fn_with_state(expected, authenticate))
        .route("/health", get(|| async { "ok" }))
        .layer(middleware::map_response(error_response))
        .with_state(App {
            pool,
            tenant,
            audit,
            started: std::time::Instant::now(),
            subscribers: std::sync::Arc::new(tokio::sync::Semaphore::new(8)),
        }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct File {
    path: String,
}
async fn stat(State(s): State<App>, Query(f): Query<File>) -> Result<Json<Inode>> {
    Ok(Json(s.fs().await?.stat(&f.path).await?))
}
async fn list(State(s): State<App>, Query(f): Query<File>) -> Result<Json<Vec<Inode>>> {
    Ok(Json(s.fs().await?.list_directory(&f.path).await?))
}
async fn read(State(s): State<App>, Query(f): Query<File>) -> Result<Vec<u8>> {
    Ok(s.fs().await?.read_file(&f.path).await?)
}
async fn create(State(s): State<App>, Query(f): Query<File>) -> Result<Json<Inode>> {
    Ok(Json(s.fs().await?.create_file(&f.path).await?))
}
async fn mkdir(State(s): State<App>, Query(f): Query<File>) -> Result<Json<Inode>> {
    Ok(Json(s.fs().await?.create_directory(&f.path).await?))
}
async fn write(State(s): State<App>, Query(f): Query<File>, body: Bytes) -> Result<StatusCode> {
    s.fs().await?.write_file(&f.path, &body).await?;
    Ok(StatusCode::NO_CONTENT)
}
async fn remove(State(s): State<App>, Query(f): Query<File>) -> Result<StatusCode> {
    let fs = s.fs().await?;
    if crate::fs::path::normalize_path(&f.path)? == "/" {
        return Err(ApiError(StatusCode::FORBIDDEN));
    }
    match fs.stat(&f.path).await?.inode_type {
        InodeType::Dir => fs.remove_directory(&f.path).await?,
        _ => fs.delete_file(&f.path).await?,
    }
    Ok(StatusCode::NO_CONTENT)
}
#[derive(Deserialize)]
struct Move {
    from: String,
    to: String,
}
async fn rename(State(s): State<App>, Json(m): Json<Move>) -> Result<StatusCode> {
    s.fs().await?.rename_file(&m.from, &m.to).await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Filters {
    start_time: Option<Timestamp>,
    end_time: Option<Timestamp>,
    operation: Option<String>,
    uid: Option<i32>,
    path_pattern: Option<String>,
    success: Option<bool>,
    limit: Option<i64>,
    text_file_only: Option<bool>,
    ascending: Option<bool>,
    before_time: Option<Timestamp>,
    before_id: Option<i64>,
}
async fn query(State(s): State<App>, Query(f): Query<Filters>) -> Result<Json<Vec<AuditLog>>> {
    if f.before_time.is_some() != f.before_id.is_some()
        || f.start_time.zip(f.end_time).is_some_and(|(a, b)| a > b)
    {
        return Err(ApiError(StatusCode::BAD_REQUEST));
    }
    let input = QueryAuditLogsInput {
        tenant_id: s.tenant,
        start_time: f.start_time,
        end_time: f.end_time,
        operation: f.operation,
        uid: f.uid,
        path_pattern: f.path_pattern,
        success: f.success,
        limit: Some(f.limit.unwrap_or(100).clamp(1, 1000)),
    };
    Ok(Json(
        crate::audit::query::AuditQueryBuilder::from_input(input)
            .ascending(f.ascending.unwrap_or(false))
            .text_file_only(f.text_file_only.unwrap_or(false))
            .execute(&s.pool, f.before_time.zip(f.before_id))
            .await
            .map_err(internal)?,
    ))
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Range {
    start_time: Timestamp,
    end_time: Timestamp,
}
async fn stats(State(s): State<App>, Query(r): Query<Range>) -> Result<Json<AuditStats>> {
    if r.start_time > r.end_time {
        return Err(ApiError(StatusCode::BAD_REQUEST));
    }
    Ok(Json(
        AuditLogOperations::new(&s.pool)
            .aggregate_stats(s.tenant, r.start_time, r.end_time)
            .await
            .map_err(internal)?,
    ))
}

async fn layers(State(s): State<App>) -> Result<Json<Vec<Layer>>> {
    Ok(Json(s.layers().list_layers().await.map_err(internal)?))
}
async fn current(State(s): State<App>) -> Result<Json<Layer>> {
    Ok(Json(s.layers().get_current_layer().await.map_err(layer_error)?))
}
async fn layer(State(s): State<App>, Path(id): Path<Uuid>) -> Result<Json<Layer>> {
    Ok(Json(
        s.layers().get_layer(id).await.map_err(internal)?.ok_or(ApiError(StatusCode::NOT_FOUND))?,
    ))
}
async fn changes(State(s): State<App>, Path(id): Path<Uuid>) -> Result<Json<Vec<LayerEntry>>> {
    s.layers().get_layer(id).await.map_err(layer_error)?.ok_or(ApiError(StatusCode::NOT_FOUND))?;
    Ok(Json(s.layers().get_layer_entries(id).await.map_err(internal)?))
}

type Object = Json<serde_json::Value>;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Activity {
    uid: i32,
    time_range: Option<String>,
}

async fn activity(State(s): State<App>, Query(q): Query<Activity>) -> Result<Object> {
    let hours = q
        .time_range
        .as_deref()
        .unwrap_or("24h")
        .strip_suffix('h')
        .and_then(|v| v.parse::<i32>().ok())
        .filter(|v| (1..=8760).contains(v))
        .ok_or(ApiError(StatusCode::BAD_REQUEST))?;
    let result=sqlx::query_scalar("WITH hits AS (SELECT path,bytes_read,bytes_written FROM audit_logs WHERE tenant_id=$1
        AND uid=$2 AND created_at>=now()-make_interval(hours=>$3) AND created_at<=now()),
        top_files AS (SELECT path,count(*) access_count FROM hits GROUP BY path ORDER BY count(*) DESC,path LIMIT 10)
        SELECT jsonb_build_object('uid',$2,'operations',count(*),'files_accessed',count(DISTINCT path),
        'bytes_read',coalesce(sum(bytes_read),0),'bytes_written',coalesce(sum(bytes_written),0),
        'top_files',coalesce((SELECT jsonb_agg(f ORDER BY access_count DESC,path) FROM top_files f),'[]')) FROM hits")
        .bind(s.tenant).bind(q.uid).bind(hours).fetch_one(&s.pool).await.map_err(internal)?;
    Ok(Json(result))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Analysis {
    start_time: Timestamp,
    end_time: Timestamp,
    group_by: Option<crate::audit::query::Group>,
    bucket: Option<crate::audit::query::Bucket>,
    anomalies: Option<bool>,
}
async fn analysis(State(s): State<App>, Query(f): Query<Analysis>) -> Result<Object> {
    use crate::audit::query::*;
    if f.start_time > f.end_time {
        return Err(ApiError(StatusCode::BAD_REQUEST));
    }
    let q = AggregateQuery::new(s.tenant, f.start_time, f.end_time)
        .group_by(f.group_by.unwrap_or(Group::Operation))
        .time_bucket(f.bucket);
    let rows = if f.anomalies == Some(true) {
        q.anomalies(&s.pool).await
    } else {
        q.execute(&s.pool).await
    };
    Ok(Json(serde_json::Value::Array(rows.map_err(internal)?)))
}
async fn audit_metrics(State(s): State<App>) -> Result<String> {
    s.audit.prometheus().map_err(internal)
}
async fn status(State(s): State<App>) -> Result<Object> {
    let layers:serde_json::Value=sqlx::query_scalar("SELECT jsonb_build_object('total',count(*),'active',
        (SELECT current_layer_id FROM tenant_current_layer WHERE tenant_id=$1)) FROM layers WHERE tenant_id=$1")
        .bind(s.tenant).fetch_one(&s.pool).await.map_err(internal)?;
    Ok(Json(
        serde_json::json!({"version":env!("CARGO_PKG_VERSION"),"uptime_seconds":s.started.elapsed().as_secs(),
        "database":{"connected":true,"pool_size":s.pool.size(),"idle":s.pool.num_idle()},
        "audit":{"healthy":s.audit.healthy(),"queued":s.audit.queued()},"layers":layers,"cache":{"text_weight":crate::cache::TEXT.weighted_size(),"text_entries":crate::cache::TEXT.entry_count()}}),
    ))
}

async fn metrics(State(s): State<App>) -> Result<Object> {
    let value=sqlx::query_scalar("WITH usage AS (SELECT coalesce(sum(size),0) used FROM visible_inodes WHERE tenant_id=$1 AND inode_type='file'),
        recent AS (SELECT count(*) operations,avg(duration_ms) latency FROM audit_logs WHERE tenant_id=$1 AND created_at BETWEEN now()-interval '60 seconds' AND now())
        SELECT jsonb_build_object('audited_operations_per_second',operations/60.0,'avg_audited_latency_ms',latency,
        'storage_used_bytes',used,'storage_available_bytes',quota_bytes-used)
        FROM tenants,usage,recent WHERE tenant_id=$1")
        .bind(s.tenant).fetch_one(&s.pool).await.map_err(internal)?;
    Ok(Json(value))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Subscription {
    uid: Option<i32>,
    operation: Option<String>,
    success: Option<bool>,
}

async fn stream(State(s): State<App>, Query(q): Query<Subscription>) -> Result<Response> {
    use axum::response::{
        IntoResponse, Sse,
        sse::{Event, KeepAlive},
    };
    let permit = s
        .subscribers
        .clone()
        .try_acquire_owned()
        .map_err(|_| ApiError(StatusCode::TOO_MANY_REQUESTS))?;
    let dedicated = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .connect_lazy_with((*s.pool.connect_options()).clone());
    let mut listener =
        sqlx::postgres::PgListener::connect_with(&dedicated).await.map_err(internal)?;
    listener.listen(&format!("tarbox_{}", s.tenant.simple())).await.map_err(internal)?;
    let (sender, receiver) =
        tokio::sync::mpsc::channel::<std::result::Result<Event, std::convert::Infallible>>(128);
    tokio::spawn(async move {
        let _permit = permit;
        loop {
            let notification = tokio::select! {
                _=sender.closed()=>break,
                msg=listener.try_recv()=>match msg{Ok(Some(n))=>n,_=>break}
            };
            let row = crate::audit::notification(&s.pool, s.tenant, notification.payload()).await;
            let row = match row {
                Ok(Some(r)) => r,
                Ok(None) => continue,
                Err(_) => break,
            };
            if q.uid.is_some_and(|uid| uid != row.uid)
                || q.success.is_some_and(|ok| ok != row.success)
                || q.operation.as_ref().is_some_and(|op| op != &row.operation)
            {
                continue;
            }
            let Ok(event) =
                Event::default().id(notification.payload()).event("audit").json_data(row)
            else {
                break;
            };
            if sender.try_send(Ok(event)).is_err() {
                break;
            }
        }
    });
    Ok(Sse::new(tokio_stream::wrappers::ReceiverStream::new(receiver))
        .keep_alive(KeepAlive::default())
        .into_response())
}

async fn copy(State(s): State<App>, Json(m): Json<Move>) -> Result<StatusCode> {
    s.fs().await?.copy_file(&m.from, &m.to).await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Checkpoint {
    name: String,
    description: Option<String>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Target {
    layer_id: Uuid,
}

async fn checkpoint(State(s): State<App>, Json(p): Json<Checkpoint>) -> Result<Json<Layer>> {
    if p.name.trim().is_empty() || p.name.len() > 255 {
        return Err(ApiError(StatusCode::BAD_REQUEST));
    }
    s.fs().await?;
    let result = s
        .audit
        .run(
            s.tenant,
            "checkpoint",
            &p.name,
            async {
                s.layers()
                    .create_checkpoint(&p.name, p.description.as_deref())
                    .await
                    .map_err(layer_error)
            },
            |layer| crate::audit::Details { layer: Some(layer.layer_id), ..Default::default() },
        )
        .await?;
    Ok(Json(result))
}

async fn switch(State(s): State<App>, Json(p): Json<Target>) -> Result<Json<Layer>> {
    s.fs().await?;
    let result=s.audit.run(s.tenant,"switch",&p.layer_id.to_string(),async{
        let valid:bool=sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM layers l LEFT JOIN layer_checkpoints c USING(layer_id,tenant_id)
            WHERE l.tenant_id=$1 AND l.layer_id=$2 AND l.mount_entry_id IS NULL AND l.snapshot_bytes IS NULL
              AND (c.layer_id IS NOT NULL OR NOT l.is_readonly))")
            .bind(s.tenant).bind(p.layer_id).fetch_one(&s.pool).await.map_err(anyhow::Error::from)?;
        if !valid{return Err(FsError::PathNotFound(p.layer_id.to_string()))}
        s.layers().switch_to_layer(p.layer_id).await.map_err(layer_error)
    },|layer|crate::audit::Details{layer:Some(layer.layer_id),..Default::default()}).await?;
    Ok(Json(result))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Version {
    path: String,
    layer_id: Option<Uuid>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Comparison {
    path: String,
    from: Uuid,
    to: Option<Uuid>,
}

async fn content(State(s): State<App>, Query(v): Query<Version>) -> Result<Vec<u8>> {
    let fs = s.fs().await?;
    Ok(match v.layer_id {
        Some(id) => fs.read_checkpoint(&v.path, id).await?,
        None => fs.read_file(&v.path).await?,
    })
}

async fn history(State(s): State<App>, Query(f): Query<File>) -> Result<Object> {
    let mounts = PgMountEntryRepository::new(s.pool.clone())
        .list_mount_entries(s.tenant)
        .await
        .map_err(internal)?;
    if !mounts.is_empty() {
        let path = crate::composition::io::clean(&f.path)?;
        let m = mounts
            .iter()
            .find(|m| m.enabled && std::path::Path::new(&path).starts_with(&m.virtual_path))
            .ok_or(ApiError(StatusCode::NOT_FOUND))?;
        let mut history = vec![];
        let fs = s.fs().await?;
        for layer in LayerOperations::new(&s.pool)
            .get_mount_layers(m.mount_entry_id)
            .await
            .map_err(internal)?
            .into_iter()
            .rev()
            .filter(|l| !l.is_working && l.parent_layer_id.is_some())
        {
            match fs.read_checkpoint(&path,layer.layer_id).await{
                Ok(_)=>history.push(serde_json::json!({"layer_id":layer.layer_id,"layer_name":layer.layer_name,"mount_entry_id":m.mount_entry_id,"created_at":layer.created_at})),
                Err(FsError::PathNotFound(_))=>(),
                Err(e)=>return Err(e.into())
            }
        }
        return Ok(Json(history.into()));
    }
    let parts = crate::fs::path::path_components(&f.path)?;
    let rows:Vec<serde_json::Value>=sqlx::query_scalar("WITH RECURSIVE walk(layer_id,id,depth) AS (
        SELECT k.layer_id,t.root_inode_id,0 FROM layer_checkpoints k JOIN tenants t USING(tenant_id) WHERE k.tenant_id=$1
        UNION ALL SELECT w.layer_id,(s.item).inode_id,w.depth+1 FROM walk w JOIN csi_inodes s
        ON s.snapshot_id=w.layer_id AND (s.item).tenant_id=$1 AND (s.item).parent_id=w.id
        AND (s.item).name=($2::text[])[w.depth+1] WHERE w.depth<cardinality($2))
        SELECT jsonb_build_object('layer_id',w.layer_id,'layer_name',l.layer_name,'inode_id',id,'created_at',l.created_at)
        FROM walk w JOIN layers l ON l.layer_id=w.layer_id AND l.tenant_id=$1
        WHERE depth=cardinality($2) ORDER BY l.created_at DESC,l.layer_id")
        .bind(s.tenant).bind(parts).fetch_all(&s.pool).await.map_err(internal)?;
    Ok(Json(rows.into()))
}

async fn diff(State(s): State<App>, Query(p): Query<Comparison>) -> Result<String> {
    let fs = s.fs().await?;
    let before = fs.read_checkpoint(&p.path, p.from).await?;
    let after = match p.to {
        Some(id) => fs.read_checkpoint(&p.path, id).await?,
        None => fs.read_file(&p.path).await?,
    };
    if before.len() + after.len() > 2 * 1024 * 1024 {
        return Err(ApiError(StatusCode::PAYLOAD_TOO_LARGE));
    }
    tokio::task::spawn_blocking(move || {
        let decode = |bytes| {
            String::from_utf8(bytes)
                .ok()
                .filter(|text| !text.contains('\0'))
                .ok_or(ApiError(StatusCode::UNSUPPORTED_MEDIA_TYPE))
        };
        let a = decode(before)?;
        let b = decode(after)?;
        Ok(similar::TextDiff::configure()
            .timeout(std::time::Duration::from_secs(2))
            .diff_lines(&a, &b)
            .unified_diff()
            .header("before", "after")
            .to_string())
    })
    .await
    .map_err(internal)?
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Squash {
    layer_ids: Vec<Uuid>,
    new_name: String,
    new_description: Option<String>,
}
fn layer_error(err: crate::layer::LayerManagerError) -> FsError {
    use crate::layer::LayerManagerError::*;
    match err {
        LayerNotFound(id) => FsError::PathNotFound(id.to_string()),
        InvalidLayerChain(msg) => FsError::AlreadyExists(msg),
        NoCurrentLayer => FsError::PathNotFound("current".into()),
        HasChildLayers(id) => FsError::AlreadyExists(id.to_string()),
        ReadonlyLayer(_) => FsError::ReadOnly,
        HistoricalLayerNeedsConfirmation { .. } => FsError::AlreadyExists("historical".into()),
        Storage(e) => FsError::Storage(e),
    }
}
async fn squash(State(s): State<App>, Json(q): Json<Squash>) -> Result<Json<Layer>> {
    let layer = s
        .audit
        .run(
            s.tenant,
            "squash",
            &q.new_name,
            async {
                s.layers()
                    .squash(&q.layer_ids, &q.new_name, q.new_description.as_deref())
                    .await
                    .map_err(layer_error)
            },
            |l| crate::audit::Details { layer: Some(l.layer_id), ..Default::default() },
        )
        .await?;
    Ok(Json(layer))
}
async fn delete_layer(State(s): State<App>, Path(id): Path<Uuid>) -> Result<StatusCode> {
    s.audit
        .run(
            s.tenant,
            "delete_layer",
            &id.to_string(),
            async { s.layers().delete_image(id).await.map_err(layer_error) },
            |_| crate::audit::Details { layer: Some(id), ..Default::default() },
        )
        .await?;
    Ok(StatusCode::NO_CONTENT)
}
