use super::*;

#[derive(sqlx::FromRow)]
pub(super) struct Version {
    pub record_id: Uuid,
    pub path: String,
    pub content: Vec<u8>,
    pub manifest: Value,
    kind: String,
    parent_id: Option<Uuid>,
    source_id: Option<Uuid>,
    pub(super) event_id: Uuid,
}

pub(super) fn checksums(data: &[u8]) -> Value {
    let chunks: Vec<_> = data
        .chunks(65536)
        .enumerate()
        .map(|(i, chunk)| {
            json!({
                "offset":(i*65536).to_string(),"size":chunk.len().to_string(),
                "hash":blake3::hash(chunk).to_string()
            })
        })
        .collect();
    json!({"algorithm":"BLAKE3","bytes":data.len().to_string(),"hash":blake3::hash(data).to_string(),"chunks":chunks})
}

pub(super) async fn load(conn: &mut PgConnection, t: Uuid, id: Uuid) -> Result<Version> {
    let v=sqlx::query_as::<_,Version>("SELECT record_id,path,content,manifest,kind,parent_id,source_id,event_id FROM record_versions
        WHERE tenant_id=$1 AND version_id=$2").bind(t).bind(id).fetch_optional(&mut *conn).await?.ok_or(Error::Missing)?;
    let e = sqlx::query_as::<_, Event>(
        "SELECT seq,event_id,body,digest FROM record_events WHERE tenant_id=$1 AND event_id=$2",
    )
    .bind(t)
    .bind(v.event_id)
    .fetch_one(conn)
    .await?;
    e.verify(t)?;
    if e.body["details"]["manifest_digest"] != blake3::hash(&canonical(&v.manifest)?).to_string()
        || v.manifest["content"] != checksums(&v.content)
        || v.manifest["record_id"] != json!(v.record_id)
        || v.manifest["version_id"] != json!(id)
        || v.manifest["path"] != v.path
        || v.manifest["kind"] != v.kind
        || v.manifest["parent"] != json!(v.parent_id)
        || v.manifest["source"] != json!(v.source_id)
    {
        return Err(Error::Integrity);
    }
    Ok(v)
}

fn decode(data: String, m: &Metadata) -> Result<(Vec<u8>, Value)> {
    if [&m.encoding, &m.media_type, &m.source_id].iter().any(|s| s.trim().is_empty()) {
        return Err(Error::Invalid);
    }
    Ok((STANDARD.decode(data).map_err(|_| Error::Invalid)?, json!(m)))
}

pub(super) async fn mutate(
    conn: &mut PgConnection,
    ctx: &Context,
    principal: Uuid,
    action: Action,
    fingerprint: &[u8],
) -> Result<Value> {
    let t = ctx.tenant;
    if let Some((digest,id))=sqlx::query_as::<_,(Vec<u8>,Uuid)>("SELECT request_digest,version_id FROM record_results WHERE tenant_id=$1 AND principal_id=$2 AND request_id=$3")
        .bind(t).bind(principal).bind(ctx.request).fetch_optional(&mut *conn).await?{
        if digest!=fingerprint{return Err(Error::Conflict)}
        let v=load(conn,t,id).await?;
        ctx.append(conn,"replay",json!({"version_id":id})).await?;
        return Ok(json!({"record_id":v.record_id,"version_id":id}))
    }
    let snapshot = if let Action::Restore { snapshot: Some(snapshot), source, .. } = &action {
        let set = lineage::get(conn, t, *snapshot).await?;
        if !set["members"]
            .as_array()
            .is_some_and(|rows| rows.iter().any(|m| m["version_id"] == json!(source)))
        {
            return Err(Error::Conflict);
        }
        Some(*snapshot)
    } else {
        None
    };
    let (parent, reason) = match &action {
        Action::Create { .. } => (None, None),
        Action::Correct { parent, reason, .. }
        | Action::Rename { parent, reason, .. }
        | Action::Delete { parent, reason }
        | Action::Restore { parent, reason, .. } => (Some(*parent), Some(reason)),
        _ => return Err(Error::Invalid),
    };
    if reason.is_some_and(|r| r.code.trim().is_empty() || r.description.trim().is_empty()) {
        return Err(Error::Invalid);
    }
    let reason = json!(reason);
    let old = if let Some(id) = parent {
        let v = load(conn, t, id).await?;
        let current: Uuid = sqlx::query_scalar(
            "SELECT version_id FROM record_current WHERE tenant_id=$1 AND record_id=$2 FOR UPDATE",
        )
        .bind(t)
        .bind(v.record_id)
        .fetch_one(&mut *conn)
        .await?;
        if current != id || (v.kind == "tombstone" && !matches!(action, Action::Restore { .. })) {
            return Err(Error::Conflict);
        }
        if matches!(action, Action::Delete { .. }) {
            preservation::check_delete(conn, t, v.record_id).await?;
        }
        Some(v)
    } else {
        None
    };
    let before = json!(old.as_ref().map(|v| &v.manifest["content"]["hash"]));
    let prior_path = old.as_ref().map(|v| v.path.clone());
    let record = old.as_ref().map(|v| v.record_id).unwrap_or_else(Uuid::new_v4);
    let (kind, path, content, metadata, source) = match (action, old) {
        (Action::Create { path, data, metadata, source }, None) => {
            if let Some(id) = source {
                if load(conn, t, id).await?.kind == "tombstone" {
                    return Err(Error::Invalid);
                }
                if metadata.context.get("program_version").is_none_or(|v| v.trim().is_empty()) {
                    return Err(Error::Invalid);
                }
            }
            let (bytes, m) = decode(data, &metadata)?;
            (if source.is_some() { "derived" } else { "original" }, path, bytes, m, source)
        }
        (Action::Correct { data, metadata, .. }, Some(v)) => {
            let (bytes, m) = decode(data, &metadata)?;
            ("correction", v.path, bytes, m, None)
        }
        (Action::Rename { path, .. }, Some(v)) => {
            ("rename", path, v.content, v.manifest["metadata"].clone(), None)
        }
        (Action::Delete { .. }, Some(v)) => ("tombstone", v.path, Vec::new(), Value::Null, None),
        (Action::Restore { source, .. }, Some(v)) => {
            let src = load(conn, t, source).await?;
            if src.record_id != record || src.kind == "tombstone" {
                return Err(Error::Invalid);
            }
            ("restore", v.path, src.content, src.manifest["metadata"].clone(), Some(source))
        }
        _ => return Err(Error::Invalid),
    };
    if crate::fs::path::normalize_path(&path).ok().as_ref() != Some(&path)
        || path == "/"
        || path.split('/').any(|s| matches!(s, "." | ".."))
    {
        return Err(Error::Invalid);
    }
    let occupied:bool=sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM record_current WHERE tenant_id=$1 AND live_path=$2 AND record_id<>$3)")
        .bind(t).bind(&path).bind(record).fetch_one(&mut *conn).await?;
    if occupied {
        return Err(Error::Conflict);
    }
    let updated = sqlx::query(
        "UPDATE record_heads h SET retained_bytes=retained_bytes+$2 FROM record_policy p
        WHERE h.tenant_id=$1 AND p.tenant_id=h.tenant_id AND retained_bytes<=max_bytes-$2",
    )
    .bind(t)
    .bind(content.len() as i64)
    .execute(&mut *conn)
    .await?;
    if updated.rows_affected() != 1 {
        return Err(Error::Quota);
    }
    let id = Uuid::new_v4();
    let manifest = json!({"snapshot":snapshot,"version_id":id,"record_id":record,"parent":parent,"source":source,
        "kind":kind,"path":path,"metadata":metadata,"content":checksums(&content)});
    let details = json!({"snapshot":snapshot,"version_id":id,"record_id":record,"parent":parent,"source":source,"kind":kind,
        "prior_path":prior_path,"path":path,"reason":reason,"before_hash":before,"after_hash":manifest["content"]["hash"],
        "manifest_digest":blake3::hash(&canonical(&manifest)?).to_string()});
    let event = ctx.append(conn, "success", details).await?;
    sqlx::query("INSERT INTO record_versions(tenant_id,record_id,version_id,parent_id,source_id,event_id,path,kind,content,manifest)
        VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10)")
        .bind(t).bind(record).bind(id).bind(parent).bind(source).bind(event).bind(&path)
        .bind(kind).bind(content).bind(manifest).execute(&mut *conn).await?;
    sqlx::query("INSERT INTO record_current(tenant_id,record_id,version_id,live_path) VALUES($1,$2,$3,$4)
        ON CONFLICT(tenant_id,record_id) DO UPDATE SET version_id=excluded.version_id,live_path=excluded.live_path")
        .bind(t).bind(record).bind(id).bind((kind!="tombstone").then_some(path)).execute(&mut *conn).await?;
    sqlx::query("INSERT INTO record_results(tenant_id,principal_id,request_id,request_digest,version_id) VALUES($1,$2,$3,$4,$5)")
        .bind(t).bind(principal).bind(ctx.request).bind(fingerprint).bind(id).execute(conn).await?;
    Ok(json!({"record_id":record,"version_id":id}))
}
