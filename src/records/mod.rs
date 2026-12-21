//! Independently authenticated, versioned record operations. No legacy path
//! or API key resolves into this namespace.
pub mod archive;
mod clock;
mod ingress;
mod ledger;
mod lineage;
pub mod policy;
mod preservation;
mod versions;
use crate::Timestamp;
use axum::{
    Json,
    extract::State,
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use base64::{Engine, engine::general_purpose::STANDARD};
use ledger::{Context, Event, canonical, hex};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

type Result<T> = std::result::Result<T, Error>;
#[derive(Debug)]
enum Error {
    Denied,
    Invalid,
    Missing,
    Conflict,
    Quota,
    Preserved,
    Unavailable,
    Integrity,
    Clock,
}
impl From<sqlx::Error> for Error {
    fn from(e: sqlx::Error) -> Self {
        internal(e)
    }
}
fn internal(e: impl std::fmt::Display) -> Error {
    tracing::error!(error=%e,"record storage unavailable");
    Error::Unavailable
}
impl IntoResponse for Error {
    fn into_response(self) -> Response {
        let status = match self {
            Self::Denied => StatusCode::FORBIDDEN,
            Self::Invalid => StatusCode::BAD_REQUEST,
            Self::Missing => StatusCode::NOT_FOUND,
            Self::Conflict => StatusCode::CONFLICT,
            Self::Preserved => StatusCode::LOCKED,
            Self::Quota => StatusCode::INSUFFICIENT_STORAGE,
            Self::Integrity | Self::Clock | Self::Unavailable => StatusCode::SERVICE_UNAVAILABLE,
        };
        (status, Json(json!({"error":format!("{self:?}")}))).into_response()
    }
}

#[derive(Clone)]
struct Store {
    pool: PgPool,
    tenant: Uuid,
    pin: String,
    gateway: blake3::Hash,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Request {
    request_id: Uuid,
    action: Action,
}
#[derive(Deserialize, Serialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
enum Action {
    Create {
        path: String,
        data: String,
        metadata: Metadata,
        source: Option<Uuid>,
    },
    Correct {
        parent: Uuid,
        data: String,
        metadata: Metadata,
        reason: Reason,
    },
    Rename {
        parent: Uuid,
        path: String,
        reason: Reason,
    },
    Delete {
        parent: Uuid,
        reason: Reason,
    },
    Snapshot {
        name: String,
    },
    GetSnapshot {
        snapshot: Uuid,
    },
    Lineage {
        version: Uuid,
    },
    Restore {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        snapshot: Option<Uuid>,
        parent: Uuid,
        source: Uuid,
        reason: Reason,
    },
    Read {
        version: Uuid,
    },
    History {
        record: Uuid,
    },
    PlaceHold {
        record: Uuid,
        case_ref: String,
        reason: Reason,
    },
    RequestRelease {
        hold: Uuid,
        reason: Reason,
    },
    ReleaseHold {
        proposal: Uuid,
        reason: Reason,
    },
    ExtendRetention {
        record: Uuid,
        until: Timestamp,
        reason: Reason,
    },
    Preservation {
        record: Uuid,
    },
    Verify,
    Events {
        after: i64,
        through: Option<i64>,
    },
}
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Metadata {
    source_id: String,
    #[serde(with = "time::serde::rfc3339")]
    observed_at: time::OffsetDateTime,
    encoding: String,
    media_type: String,
    context: std::collections::BTreeMap<String, String>,
}
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Reason {
    code: String,
    description: String,
}

#[derive(sqlx::FromRow)]
struct Authorization {
    actor: Value,
    policy_id: Uuid,
    principal_id: Uuid,
    access_role: String,
}

async fn authorize(
    conn: &mut PgConnection,
    store: &Store,
    identity: &crate::upstream::Identity,
) -> Result<Authorization> {
    let admin = store.validate(conn).await.map_err(internal)?;
    // Never select an arbitrary role when old credentials mapped to multiple grants.
    let mut grants=sqlx::query_as("SELECT jsonb_build_object('principal_id',principal_id,'issuer',issuer,
        'subject',subject,'display_name',display_name,'kind',kind,'grant_id',grant_id,
        'session_id',$5::text,'delegated_by',delegated_by,'role',access_role,'method','upstream') actor,
        policy_id,principal_id,access_role FROM record_grants JOIN record_policy USING(tenant_id)
        WHERE tenant_id=$1 AND issuer=$2 AND subject=$3 AND delegated_by IS NOT DISTINCT FROM $4
        AND revoked_at IS NULL AND expires_at>clock_timestamp() AND enabled
        LIMIT 2 FOR SHARE").bind(store.tenant).bind(&identity.issuer).bind(&identity.subject)
        .bind(identity.delegated_by).bind(&identity.session_id).fetch_all(conn).await?;
    if grants.len() != 1 || identity.delegated_by == Some(admin) {
        return Err(Error::Denied);
    }
    grants.pop().filter(|g: &Authorization| g.principal_id != admin).ok_or(Error::Denied)
}

async fn handle(
    State(store): State<Store>,
    axum::Extension(ingress): axum::Extension<Uuid>,
    headers: HeaderMap,
    Json(req): Json<Request>,
) -> Result<Json<Value>> {
    let received = Timestamp::now();
    if !crate::upstream::trusted(&headers, store.gateway) {
        return Err(Error::Denied);
    }
    let identity = crate::upstream::Identity::read(&headers, store.tenant).ok_or(Error::Denied)?;
    let tenant = store.tenant;
    let mut tx = store.pool.begin().await?;
    let auth = authorize(&mut tx, &store, &identity).await?;
    let op = match req.action {
        Action::Create { .. } => "create",
        Action::Correct { .. } => "correct",
        Action::Rename { .. } => "rename",
        Action::Delete { .. } => "delete",
        Action::Snapshot { .. } => "snapshot",
        Action::GetSnapshot { .. } => "get_snapshot",
        Action::Lineage { .. } => "lineage",
        Action::Restore { .. } => "restore",
        Action::Read { .. } => "read",
        Action::History { .. } => "history",
        Action::PlaceHold { .. } => "place_hold",
        Action::RequestRelease { .. } => "request_release",
        Action::ReleaseHold { .. } => "release_hold",
        Action::ExtendRetention { .. } => "extend_retention",
        Action::Preservation { .. } => "preservation",
        Action::Verify => "verify",
        Action::Events { .. } => "events",
    };
    let ctx = Context {
        tenant,
        attempt: Uuid::new_v4(),
        received,
        ingress,
        actor: auth.actor,
        publication: store.pin.clone(),
        policy: auth.policy_id,
        request: req.request_id,
        operation: op,
    };
    let fingerprint = Sha256::digest(canonical(&json!(req.action))?).to_vec();
    ctx.lock(&mut tx).await?;
    let attempt = ctx.append(&mut tx, "attempt", json!({"request_digest":hex(&fingerprint)})).await;
    if matches!(attempt, Err(Error::Clock)) {
        clock::fault(&mut tx, &ctx).await?;
        tx.commit().await?;
        return Err(Error::Clock);
    }
    attempt?;
    tx.commit().await?;

    let mut tx = store.pool.begin().await?;
    ctx.lock(&mut tx).await?;
    let result = async {
        let current = authorize(&mut tx, &store, &identity).await?;
        if current.actor != ctx.actor || current.policy_id != ctx.policy {
            return Err(Error::Denied);
        }
        if !matches!(
            req.action,
            Action::Read { .. }
                | Action::Lineage { .. }
                | Action::GetSnapshot { .. }
                | Action::History { .. }
                | Action::Verify
                | Action::Events { .. }
                | Action::Preservation { .. }
                | Action::PlaceHold { .. }
                | Action::ExtendRetention { .. }
        ) {
            archive::gate(&mut tx, tenant).await?;
        }
        dispatch(&mut tx, &ctx, &current, req.action, &fingerprint).await
    }
    .await;
    match result {
        Ok(value) => {
            // Never report a failed business operation on an ambiguous COMMIT.
            tx.commit().await?;
            Ok(Json(value))
        }
        Err(e) => {
            tx.rollback().await?;
            let mut failure = store.pool.begin().await?;
            ctx.lock(&mut failure).await?;
            let evidence =
                ctx.append(&mut failure, "failure", json!({"error":format!("{e:?}")})).await;
            if matches!(e, Error::Clock) || matches!(evidence, Err(Error::Clock)) {
                clock::fault(&mut failure, &ctx).await?;
            }
            if !matches!(evidence, Err(Error::Clock)) {
                evidence?;
            }
            failure.commit().await?;
            Err(e)
        }
    }
}

async fn dispatch(
    conn: &mut PgConnection,
    ctx: &Context,
    auth: &Authorization,
    action: Action,
    fingerprint: &[u8],
) -> Result<Value> {
    let t = ctx.tenant;
    let (output, details) = match action {
        Action::Snapshot { name } if auth.access_role == "writer" => {
            return lineage::seal(conn, ctx, name).await;
        }
        Action::Snapshot { .. } => return Err(Error::Denied),
        Action::GetSnapshot { snapshot } => {
            (lineage::get(conn, t, snapshot).await?, json!({"snapshot":snapshot}))
        }
        Action::Lineage { version } => {
            ledger::verify_chain(conn, t, ctx.attempt).await?;
            (lineage::trace(conn, t, version).await?, json!({"version_id":version}))
        }
        Action::Preservation { record } if auth.access_role == "reviewer" => {
            (preservation::status(conn, t, record).await?, json!({"record_id":record}))
        }
        Action::Preservation { .. } => return Err(Error::Denied),
        Action::PlaceHold { .. }
        | Action::RequestRelease { .. }
        | Action::ReleaseHold { .. }
        | Action::ExtendRetention { .. } => {
            return preservation::change(conn, ctx, action, fingerprint).await;
        }
        Action::Read { version } => {
            let v = versions::load(conn, t, version).await?;
            let details = json!({"version_id":version,"record_id":v.record_id,"path":v.path});
            (
                json!({"record_id":v.record_id,"manifest":v.manifest,"data":STANDARD.encode(v.content)}),
                details,
            )
        }
        Action::History { record } => {
            let rows:Vec<Value>=sqlx::query_scalar("SELECT e.body->'details' FROM record_versions v JOIN record_events e USING(tenant_id,event_id)
             WHERE v.tenant_id=$1 AND v.record_id=$2 ORDER BY e.seq")
                .bind(t).bind(record).fetch_all(&mut *conn).await?;
            (json!(rows), json!({"record_id":record}))
        }
        Action::Verify if auth.access_role == "reviewer" => {
            let check = ledger::verify_chain(conn, t, ctx.attempt).await?;
            let versions: Vec<Uuid> =
                sqlx::query_scalar("SELECT version_id FROM record_versions WHERE tenant_id=$1")
                    .bind(t)
                    .fetch_all(&mut *conn)
                    .await?;
            for id in &versions {
                versions::load(conn, t, *id).await?;
            }
            (check, json!({"versions":versions.len()}))
        }
        Action::Events { after, through } if auth.access_role == "reviewer" => {
            let high: i64 = sqlx::query_scalar("SELECT seq FROM record_heads WHERE tenant_id=$1")
                .bind(t)
                .fetch_one(&mut *conn)
                .await?;
            let end = through.unwrap_or(high);
            if after < 0 || end < after || end > high {
                return Err(Error::Invalid);
            }
            let page=sqlx::query_as::<_,Event>("SELECT seq,event_id,body,digest FROM record_events WHERE tenant_id=$1 AND seq>$2 AND seq<=$3 ORDER BY seq LIMIT 100")
                .bind(t).bind(after).bind(end).fetch_all(&mut *conn).await?;
            for e in &page {
                e.verify(t)?;
            }
            (json!({"through":end,"events":page}), json!({"after":after,"through":end}))
        }
        Action::Verify | Action::Events { .. } => return Err(Error::Denied),
        _ if auth.access_role != "writer" => return Err(Error::Denied),
        change => return versions::mutate(conn, ctx, auth.principal_id, change, fingerprint).await,
    };
    ctx.append(conn, "authorized", details).await?;
    Ok(output)
}
