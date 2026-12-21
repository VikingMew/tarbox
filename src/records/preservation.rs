//! Preservation changes are themselves append-only ledger events. Releasing
//! one hold does not change other holds or a record's retention deadline.
use super::*;
use crate::Timestamp;

async fn custodian(conn: &mut PgConnection, ctx: &Context) -> Result<()> {
    let a = &ctx.actor;
    if a["kind"] != "user" || a["role"] != "reviewer" || !a["delegated_by"].is_null() {
        return Err(Error::Denied);
    }
    sqlx::query(
        "SELECT 1 FROM record_custodians WHERE tenant_id=$1
        AND principal_id::text=$2 AND issuer=$3 AND subject=$4 FOR SHARE",
    )
    .bind(ctx.tenant)
    .bind(a["principal_id"].as_str())
    .bind(a["issuer"].as_str())
    .bind(a["subject"].as_str())
    .fetch_optional(conn)
    .await?
    .ok_or(Error::Denied)?;
    Ok(())
}

pub(super) async fn status(conn: &mut PgConnection, t: Uuid, record: Uuid) -> Result<Value> {
    sqlx::query_scalar(
        "SELECT jsonb_build_object(
        'record_id',record_id,'holds',ARRAY(SELECT event_id FROM record_active_holds
            WHERE tenant_id=$1 AND record_id=$2 ORDER BY seq),
        'retain_until',(SELECT max(retain_until) FROM record_preservation
            WHERE tenant_id=$1 AND record_id=$2),
        'retained',EXISTS(SELECT 1 FROM record_preservation WHERE tenant_id=$1
            AND record_id=$2 AND retain_until>clock_timestamp()))
        FROM record_current WHERE tenant_id=$1 AND record_id=$2",
    )
    .bind(t)
    .bind(record)
    .fetch_optional(conn)
    .await?
    .ok_or(Error::Missing)
}

pub(super) async fn check_delete(conn: &mut PgConnection, t: Uuid, record: Uuid) -> Result<()> {
    let state = status(conn, t, record).await?;
    if state["retained"] != false || state["holds"] != json!([]) {
        return Err(Error::Preserved);
    }
    Ok(())
}

async fn active(conn: &mut PgConnection, t: Uuid, id: Uuid) -> Result<Uuid> {
    sqlx::query_scalar(
        "SELECT record_id FROM record_active_holds WHERE tenant_id=$1 AND event_id=$2",
    )
    .bind(t)
    .bind(id)
    .fetch_optional(conn)
    .await?
    .ok_or(Error::Conflict)
}

pub(super) async fn change(
    conn: &mut PgConnection,
    ctx: &Context,
    action: Action,
    fingerprint: &[u8],
) -> Result<Value> {
    custodian(conn, ctx).await?;
    let t = ctx.tenant;
    let digest = hex(fingerprint);
    if let Some((id, body)) = sqlx::query_as::<_, (Uuid, Value)>(
        "SELECT event_id,body FROM record_events
        WHERE tenant_id=$1 AND body->>'outcome'='preserved' AND body#>>'{actor,principal_id}'=$2
        AND body->>'request_id'=$3",
    )
    .bind(t)
    .bind(ctx.actor["principal_id"].as_str())
    .bind(ctx.request.to_string())
    .fetch_optional(&mut *conn)
    .await?
    {
        if body["details"]["request_digest"] != digest {
            return Err(Error::Conflict);
        }
        ctx.append(conn, "replay", json!({"event_id":id})).await?;
        return Ok(json!({"event_id":id,"details":body["details"]}));
    }
    let (record, reason, mut details) = match action {
        Action::PlaceHold { record, reason, case_ref } => {
            if case_ref.trim().is_empty() {
                return Err(Error::Invalid);
            }
            status(conn, t, record).await?;
            (record, reason, json!({"case_ref":case_ref}))
        }
        Action::ExtendRetention { record, reason, until } => {
            status(conn, t, record).await?;
            let limit: Timestamp = sqlx::query_scalar(
                "SELECT greatest(clock_timestamp(),max(retain_until))
                FROM record_preservation WHERE tenant_id=$1 AND record_id=$2",
            )
            .bind(t)
            .bind(record)
            .fetch_one(&mut *conn)
            .await?;
            if until.timestamp_micros() <= limit.timestamp_micros() {
                return Err(Error::Conflict);
            }
            (record, reason, json!({"until":until.micros_rfc3339()}))
        }
        Action::RequestRelease { hold, reason } => {
            (active(conn, t, hold).await?, reason, json!({"hold_id":hold}))
        }
        Action::ReleaseHold { proposal, reason } => {
            let (hold, requester, policy): (Uuid, Value, String) = sqlx::query_as(
                "SELECT p.hold_id,p.actor,e.body->>'policy_id' FROM record_preservation p
                 JOIN record_events e USING(tenant_id,event_id) WHERE p.tenant_id=$1
                 AND p.event_id=$2 AND p.operation='request_release'",
            )
            .bind(t)
            .bind(proposal)
            .fetch_optional(&mut *conn)
            .await?
            .ok_or(Error::Missing)?;
            // An outstanding proposal loses authority when its initiating
            // access or custodial grant is revoked.
            let valid=sqlx::query("SELECT 1 FROM record_grants c JOIN record_custodians g
                USING(tenant_id,principal_id,issuer,subject)
                WHERE tenant_id=$1 AND c.grant_id::text=$2 AND principal_id::text=$3
                  AND issuer=$4 AND subject=$5 AND c.kind='user' AND c.access_role='reviewer'
                  AND c.delegated_by IS NULL AND c.revoked_at IS NULL AND c.expires_at>clock_timestamp()
                FOR SHARE").bind(t).bind(requester.get("grant_id").unwrap_or(&requester["credential_id"]).as_str())
                .bind(requester["principal_id"].as_str()).bind(requester["issuer"].as_str())
                .bind(requester["subject"].as_str()).fetch_optional(&mut *conn).await?;
            if valid.is_none() {
                return Err(Error::Denied);
            }
            if requester["principal_id"] == ctx.actor["principal_id"]
                || (requester["subject"] == ctx.actor["subject"]
                    && requester["issuer"] == ctx.actor["issuer"])
                || policy != ctx.policy.to_string()
            {
                return Err(Error::Denied);
            }
            (active(conn, t, hold).await?, reason, json!({"hold_id":hold,"proposal_id":proposal}))
        }
        _ => return Err(Error::Invalid),
    };
    if reason.code.trim().is_empty() || reason.description.trim().is_empty() {
        return Err(Error::Invalid);
    }
    details["record_id"] = json!(record);
    details["request_digest"] = json!(digest);
    details["reason"] = json!(reason);
    let event = ctx.append(conn, "preserved", details.clone()).await?;
    Ok(json!({"event_id":event,"details":details}))
}
