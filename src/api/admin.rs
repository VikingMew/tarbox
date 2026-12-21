//! Tenant lifecycle is deliberately served on a separate listener with an
//! independent credential. No ordinary tenant token reaches this router.
use super::*;

pub fn admin_router(pool: PgPool, secret: &str) -> anyhow::Result<Router> {
    anyhow::ensure!(
        secret.len() >= 32
            && secret.bytes().all(|b| b.is_ascii_graphic())
            && std::env::var("TARBOX_API_TOKEN").as_deref() != Ok(secret),
        "Use an independent high-entropy admin credential"
    );
    let key = blake3::hash(format!("Bearer {secret}").as_bytes());
    Ok(Router::new()
        .route("/openapi.json", get(schema::tenants))
        .route("/tenants", get(all).post(add))
        .route("/tenants/{id}", get(one).delete(remove_tenant))
        .layer(middleware::from_fn_with_state((key, None), authenticate))
        .layer(middleware::map_response(error_response))
        .with_state(pool))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Name {
    name: String,
}

async fn all(State(pool): State<PgPool>) -> Result<Json<Vec<Tenant>>> {
    Ok(Json(TenantOperations::new(&pool).list().await.map_err(internal)?))
}
async fn one(State(pool): State<PgPool>, Path(id): Path<Uuid>) -> Result<Json<Tenant>> {
    Ok(Json(
        TenantOperations::new(&pool)
            .get_by_id(id)
            .await
            .map_err(internal)?
            .ok_or(ApiError(StatusCode::NOT_FOUND))?,
    ))
}
async fn add(
    State(pool): State<PgPool>,
    Json(q): Json<Name>,
) -> Result<(StatusCode, Json<Tenant>)> {
    if q.name.trim().is_empty() || q.name.len() > 253 || q.name.contains(['/', '\0']) {
        return Err(ApiError(StatusCode::BAD_REQUEST));
    }
    let mut tx = pool.begin().await.map_err(internal)?;
    let row = TenantOperations::insert_tenant(&mut tx, CreateTenantInput { tenant_name: q.name })
        .await
        .map_err(|e| {
            if let Some(sqlx::Error::Database(db)) = e.downcast_ref::<sqlx::Error>()
                && db.is_unique_violation()
            {
                ApiError(StatusCode::CONFLICT)
            } else {
                internal(e)
            }
        })?;
    record(&mut tx, &row, "create_tenant").await?;
    tx.commit().await.map_err(internal)?;
    Ok((StatusCode::CREATED, Json(row)))
}

async fn record(conn: &mut sqlx::PgConnection, row: &Tenant, op: &str) -> Result<()> {
    sqlx::query(
        "INSERT INTO audit_logs(tenant_id,operation,uid,gid,path,metadata)
        VALUES($1,$2,-1,-1,$3,'{\"actor\":\"rest-admin\"}'::jsonb)",
    )
    .bind(row.tenant_id)
    .bind(op)
    .bind(&row.tenant_name)
    .execute(conn)
    .await
    .map_err(internal)?;
    Ok(())
}
async fn remove_tenant(
    State(pool): State<PgPool>,
    Path(id): Path<Uuid>,
    Json(q): Json<Name>,
) -> Result<StatusCode> {
    let mut tx = pool.begin().await.map_err(internal)?;
    let row = sqlx::query_as::<_, Tenant>("SELECT * FROM tenants WHERE tenant_id=$1 FOR UPDATE")
        .bind(id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(internal)?
        .ok_or(ApiError(StatusCode::NOT_FOUND))?;
    if row.tenant_name != q.name || row.quota_bytes.is_some() {
        return Err(ApiError(StatusCode::CONFLICT));
    }
    let result = sqlx::query(
        "DELETE FROM tenants WHERE tenant_id=$1
        AND NOT EXISTS(SELECT 1 FROM record_policy WHERE tenant_id=$1)
        AND NOT EXISTS(SELECT 1 FROM mount_entries WHERE tenant_id=$1)",
    )
    .bind(id)
    .execute(&mut *tx)
    .await
    .map_err(internal)?;
    if result.rows_affected() == 0 {
        return Err(ApiError(StatusCode::CONFLICT));
    }
    record(&mut tx, &row, "delete_tenant").await?;
    tx.commit().await.map_err(internal)?;
    Ok(StatusCode::NO_CONTENT)
}
