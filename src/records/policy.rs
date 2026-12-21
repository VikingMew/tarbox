//! An independent deployment pin prevents replay of a previously valid
//! publication even if the database is restored to an older state.
use super::{Store, ledger::hex};
use crate::Timestamp;
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

async fn settings(conn: &mut PgConnection, t: Uuid) -> Result<Value> {
    Ok(sqlx::query_scalar(
        "SELECT jsonb_build_object('policy_id',p.policy_id,
        'max_bytes',p.max_bytes::text,'max_pending',a.max_pending::text,
        'max_delay_seconds',a.max_delay_seconds,'sources',c.sources,
        'max_skew_ms',c.max_skew_ms,'max_age_seconds',c.max_age_seconds)
        FROM record_policy p JOIN record_anchor_policy a USING(tenant_id)
        JOIN record_clock_policy c USING(tenant_id) WHERE tenant_id=$1 FOR SHARE OF p,a,c",
    )
    .bind(t)
    .fetch_one(conn)
    .await?)
}

pub async fn message(
    pool: &PgPool,
    tenant: Uuid,
    admin: Uuid,
    class: &str,
    expires: Timestamp,
) -> Result<Vec<u8>> {
    ensure!(
        !admin.is_nil() && !class.trim().is_empty() && expires > Timestamp::now(),
        "Invalid publication metadata"
    );
    let mut tx = pool.begin().await?;
    let controls = settings(&mut tx, tenant).await?;
    let generation: i64 = sqlx::query_scalar(
        "SELECT coalesce(max(generation),0)+1 FROM record_publications WHERE tenant_id=$1",
    )
    .bind(tenant)
    .fetch_one(&mut *tx)
    .await?;
    let statement = json!({"domain":"tarbox.policy.v1","tenant_id":tenant,"generation":generation.to_string(),
        "administrator":admin,"record_class":class,"expires_at":expires,"settings":controls});
    Ok(serde_json_canonicalizer::to_vec(&statement)?)
}

pub async fn publish(pool: &PgPool, bytes: &[u8]) -> Result<String> {
    let s: Value = serde_json::from_slice(bytes)?;
    let tenant = serde_json::from_value(s["tenant_id"].clone())?;
    let expected = message(
        pool,
        tenant,
        serde_json::from_value(s["administrator"].clone())?,
        s["record_class"].as_str().context("Missing class")?,
        serde_json::from_value(s["expires_at"].clone())?,
    )
    .await?;
    ensure!(expected == bytes, "Obsolete or noncanonical policy");
    let seq: i64 = s["generation"].as_str().context("Missing generation")?.parse()?;
    let id: Uuid = serde_json::from_value(s["settings"]["policy_id"].clone())?;
    let mut tx = pool.begin().await?;
    sqlx::query("SELECT 1 FROM record_policy WHERE tenant_id=$1 FOR UPDATE")
        .bind(tenant)
        .fetch_one(&mut *tx)
        .await?;
    ensure!(settings(&mut tx, tenant).await? == s["settings"], "Settings changed");
    sqlx::query("INSERT INTO record_publications(tenant_id,generation,policy_id,statement) VALUES($1,$2,$3,$4)")
        .bind(tenant).bind(seq).bind(id).bind(s).execute(&mut *tx).await?;
    tx.commit().await?;
    Ok(hex(&Sha256::digest(bytes)))
}

impl Store {
    pub(super) async fn validate(&self, conn: &mut PgConnection) -> Result<Uuid> {
        let settings = settings(conn, self.tenant).await?;
        let (s, generation, id, now): (Value, i64, Uuid, Timestamp) = sqlx::query_as(
            "SELECT statement,generation,policy_id,clock_timestamp() FROM record_publications
            WHERE tenant_id=$1 ORDER BY generation DESC LIMIT 1",
        )
        .bind(self.tenant)
        .fetch_one(conn)
        .await?;
        let bytes = serde_json_canonicalizer::to_vec(&s)?;
        ensure!(hex(&Sha256::digest(&bytes)) == self.pin, "Publication pin mismatch");
        let expires: Timestamp = serde_json::from_value(s["expires_at"].clone())?;
        let admin: Uuid = serde_json::from_value(s["administrator"].clone())?;
        ensure!(
            s["domain"] == "tarbox.policy.v1"
                && s["tenant_id"] == json!(self.tenant)
                && s["generation"].as_str() == Some(generation.to_string().as_str())
                && s["settings"] == settings
                && settings["policy_id"] == json!(id)
                && expires > now
                && expires > Timestamp::now()
                && !admin.is_nil()
                && s["record_class"].as_str().is_some_and(|v| !v.trim().is_empty()),
            "Policy invalid, expired or changed"
        );
        Ok(admin)
    }
}

pub async fn router(
    pool: PgPool,
    tenant: Uuid,
    pin: String,
    gateway_token: &str,
) -> Result<axum::Router> {
    let store = Store { pool, tenant, pin, gateway: crate::upstream::gateway_key(gateway_token)? };
    store.validate(&mut *store.pool.acquire().await?).await?;
    Ok(axum::Router::new()
        .route("/records", axum::routing::post(super::handle))
        .layer(axum::middleware::from_fn_with_state(store.clone(), super::ingress::observe))
        .with_state(store))
}
