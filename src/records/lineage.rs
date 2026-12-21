//! Sealed snapshots of the record namespace. Every member is a permanent
//! version ID. Neither current paths nor ordinary filesystem layers are roots.
use super::*;

async fn members(conn: &mut PgConnection, t: Uuid, before: i64) -> Result<Value> {
    let rows:Vec<Value>=sqlx::query_scalar(
        "WITH latest AS (SELECT DISTINCT ON (record_id) record_id,version_id,path,kind,e.digest,e.seq
         FROM record_versions JOIN record_events e USING(tenant_id,event_id)
         WHERE tenant_id=$1 AND seq<$2 ORDER BY record_id,seq DESC)
         SELECT jsonb_build_object('record_id',record_id,'version_id',version_id,'path',path,
            'event_hash',encode(digest,'hex')) FROM latest WHERE kind<>'tombstone' ORDER BY record_id")
        .bind(t).bind(before).fetch_all(conn).await?;
    Ok(Value::Array(rows))
}

pub(super) async fn validate(conn: &mut PgConnection, t: Uuid, event: &Event) -> Result<()> {
    event.verify(t)?;
    if event.body["details"]["head"] != event.body["prev_hash"]
        || event.body["details"]["through"].as_str() != Some((event.seq - 1).to_string().as_str())
        || event.body["operation"] != "snapshot"
        || event.body["outcome"] != "sealed"
        || event.body["details"]["members"] != members(conn, t, event.seq).await?
    {
        return Err(Error::Integrity);
    }
    Ok(())
}

pub(super) async fn get(conn: &mut PgConnection, t: Uuid, id: Uuid) -> Result<Value> {
    let event = sqlx::query_as::<_, Event>(
        "SELECT seq,event_id,body,digest FROM record_events
        WHERE tenant_id=$1 AND event_id=$2 AND body->>'outcome'='sealed'",
    )
    .bind(t)
    .bind(id)
    .fetch_optional(&mut *conn)
    .await?
    .ok_or(Error::Missing)?;
    validate(conn, t, &event).await?;
    Ok(event.body["details"].clone())
}

pub(super) async fn seal(conn: &mut PgConnection, ctx: &Context, name: String) -> Result<Value> {
    if name.trim().is_empty() || name.len() > 255 {
        return Err(Error::Invalid);
    }
    let t = ctx.tenant;
    if let Some((id, prior)) = sqlx::query_as::<_, (Uuid, Value)>(
        "SELECT event_id,body->'details' FROM record_events
        WHERE tenant_id=$1 AND body->>'outcome'='sealed' AND body->>'request_id'=$2
        AND body#>>'{actor,principal_id}'=$3",
    )
    .bind(t)
    .bind(ctx.request.to_string())
    .bind(ctx.actor["principal_id"].as_str())
    .fetch_optional(&mut *conn)
    .await?
    {
        if prior["name"] != name {
            return Err(Error::Conflict);
        }
        ctx.append(conn, "replay", json!({"snapshot":id})).await?;
        return Ok(json!({"snapshot":id,"details":prior}));
    }
    if sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS(SELECT 1 FROM mount_entries WHERE tenant_id=$1 AND enabled)",
    )
    .bind(t)
    .fetch_one(&mut *conn)
    .await?
    {
        return Err(Error::Conflict);
    }
    let check = ledger::verify_chain(conn, t, ctx.attempt).await?;
    let set = members(conn, t, i64::MAX).await?;
    for member in set.as_array().ok_or(Error::Integrity)? {
        let id =
            serde_json::from_value(member["version_id"].clone()).map_err(|_| Error::Integrity)?;
        versions::load(conn, t, id).await?;
    }
    let details =
        json!({"name":name,"members":set,"through":check["through"],"head":check["head"]});
    let id = ctx.append(conn, "sealed", details.clone()).await?;
    Ok(json!({"snapshot":id,"details":details}))
}

pub(super) async fn trace(conn: &mut PgConnection, t: Uuid, id: Uuid) -> Result<Value> {
    versions::load(conn, t, id).await?;
    let rows: Vec<Value> =
        sqlx::query_scalar(include_str!("lineage.sql")).bind(t).bind(id).fetch_all(conn).await?;
    Ok(Value::Array(rows))
}
