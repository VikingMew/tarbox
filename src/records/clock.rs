//! Bind each decision to the latest independently reviewed monitor interval.
//! Never use a client-supplied timestamp to open the write gate.
use super::*;
use crate::Timestamp;

#[derive(sqlx::FromRow)]
struct Sample {
    evidence: Value,
    max_skew_ms: i32,
    valid: bool,
}

pub(super) async fn check(
    conn: &mut PgConnection,
    tenant: Uuid,
    now: Timestamp,
) -> Result<(bool, Value)> {
    let sample = sqlx::query_as::<_, Sample>(
        "SELECT jsonb_build_object('sample',s.sample::text,'monitor',s.monitor,'sources',s.readings,
             'synchronized',s.synchronized,'healthy',s.healthy,'incident',s.incident::text,
             'received_at',s.received_at,'reviewed_sample',r.sample::text,'reviewer',r.reviewer,
             'reviewed_at',r.reviewed_at,'max_skew_ms',p.max_skew_ms,'max_age_seconds',p.max_age_seconds) evidence,
             p.max_skew_ms, s.healthy AND r.sample IS NOT NULL AND r.reviewed_at<=$2
               AND $2 BETWEEN s.received_at AND s.received_at+interval '1 second'*p.max_age_seconds AS valid
         FROM record_clock_policy p
         JOIN LATERAL (SELECT * FROM record_clock_samples WHERE tenant_id=p.tenant_id ORDER BY sample DESC LIMIT 1) s ON true
         LEFT JOIN LATERAL (SELECT * FROM record_clock_reviews WHERE tenant_id=p.tenant_id
            AND sample BETWEEN s.incident AND s.sample
            AND sample>coalesce((SELECT max(last_sample) FROM record_clock_faults WHERE tenant_id=p.tenant_id),0)
            ORDER BY sample DESC LIMIT 1) r ON true
         WHERE p.tenant_id=$1")
        .bind(tenant).bind(now).fetch_optional(conn).await?;
    let Some(sample) = sample else {
        return Ok((false, json!({"trusted":false,"reason":"no_clock_sample"})));
    };
    let delta = Timestamp::now() - now;
    let trusted =
        sample.valid && delta.abs() <= time::Duration::milliseconds(sample.max_skew_ms.into());
    Ok((
        trusted,
        json!({"trusted":trusted,"service_delta_us":delta.whole_microseconds().to_string(),"monitor":sample.evidence}),
    ))
}

pub(super) async fn fault(conn: &mut PgConnection, ctx: &Context) -> Result<()> {
    sqlx::query("INSERT INTO record_clock_faults(tenant_id,attempt_id,request_id,operation,actor,last_sample)
        SELECT $1,$2,$3,$4,$5,coalesce(max(sample),0) FROM record_clock_samples WHERE tenant_id=$1
        ON CONFLICT(tenant_id,attempt_id) DO NOTHING")
        .bind(ctx.tenant).bind(ctx.attempt).bind(ctx.request).bind(ctx.operation).bind(&ctx.actor)
        .execute(conn).await?;
    Ok(())
}
