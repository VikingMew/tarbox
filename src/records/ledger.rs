use super::*;
use crate::Timestamp;

pub(super) fn canonical(value: &Value) -> Result<Vec<u8>> {
    serde_json_canonicalizer::to_vec(value).map_err(internal)
}

pub(super) fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    let mut s = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        write!(s, "{byte:02x}").unwrap();
    }
    s
}

fn event_hash(body: &Value) -> Result<Vec<u8>> {
    Ok(Sha256::new()
        .chain_update(b"tarbox.audit.v1\0")
        .chain_update(canonical(body)?)
        .finalize()
        .to_vec())
}

#[derive(Serialize, Deserialize, sqlx::FromRow)]
#[serde(deny_unknown_fields)]
pub(super) struct Event {
    pub seq: i64,
    pub event_id: Uuid,
    pub body: Value,
    pub digest: Vec<u8>,
}

impl Event {
    pub fn verify(&self, tenant: Uuid) -> Result<()> {
        if self.body["tenant_id"] != json!(tenant)
            || self.body["event_id"] != json!(self.event_id)
            || self.body["seq"].as_str() != Some(self.seq.to_string().as_str())
            || self.digest != event_hash(&self.body)?
        {
            return Err(Error::Integrity);
        }
        Ok(())
    }
}

pub(super) struct Context {
    pub tenant: Uuid,
    pub attempt: Uuid,
    pub ingress: Uuid,
    pub received: Timestamp,
    pub actor: Value,
    pub policy: Uuid,
    pub publication: String,
    pub request: Uuid,
    pub operation: &'static str,
}

impl Context {
    // The head lock is held through COMMIT. No sequence is consumed on rollback.
    pub async fn lock(&self, conn: &mut PgConnection) -> Result<()> {
        sqlx::query("SET LOCAL lock_timeout = '5s'").execute(&mut *conn).await?;
        sqlx::query("INSERT INTO record_heads(tenant_id) VALUES($1) ON CONFLICT DO NOTHING")
            .bind(self.tenant)
            .execute(&mut *conn)
            .await?;
        sqlx::query("SELECT seq FROM record_heads WHERE tenant_id=$1 FOR UPDATE")
            .bind(self.tenant)
            .fetch_one(conn)
            .await?;
        Ok(())
    }

    pub async fn append(
        &self,
        conn: &mut PgConnection,
        outcome: &str,
        details: Value,
    ) -> Result<Uuid> {
        // Wait for any in-flight monitor/reviewer transaction, then read
        // its committed sample in a fresh READ COMMITTED snapshot.
        sqlx::query("SELECT 1 FROM record_clock_policy WHERE tenant_id=$1 FOR SHARE")
            .bind(self.tenant)
            .fetch_optional(&mut *conn)
            .await?;
        let (seq,prev,now,prior):(i64,Vec<u8>,Timestamp,Option<Timestamp>)=sqlx::query_as(
            "SELECT seq+1,digest,clock_timestamp(),recorded_at FROM record_heads WHERE tenant_id=$1 FOR UPDATE")
            .bind(self.tenant).fetch_one(&mut *conn).await?;
        if seq > 1 {
            let last = sqlx::query_as::<_, Event>(
                "SELECT seq,event_id,body,digest FROM record_events WHERE tenant_id=$1 AND seq=$2",
            )
            .bind(self.tenant)
            .bind(seq - 1)
            .fetch_optional(&mut *conn)
            .await?
            .ok_or(Error::Integrity)?;
            last.verify(self.tenant)?;
            if last.digest != prev {
                return Err(Error::Integrity);
            }
        }
        if prior.is_some_and(|time| time > now) {
            tracing::error!(tenant=%self.tenant,attempt=%self.attempt,"database clock regression");
            return Err(Error::Clock);
        }
        let (trusted, clock) = clock::check(conn, self.tenant, now).await?;
        if !trusted && !matches!(outcome, "attempt" | "failure") {
            tracing::error!(tenant=%self.tenant,attempt=%self.attempt,"record clock is untrusted");
            return Err(Error::Clock);
        }
        let id = if outcome == "attempt" { self.attempt } else { Uuid::new_v4() };
        let body = json!({"schema_version":"1","tenant_id":self.tenant,"seq":seq.to_string(),
            "event_id":id,"attempt_id":self.attempt,"ingress_id":self.ingress,"request_id":self.request,"policy_id":self.policy,"policy_sha256":self.publication,
            "actor":self.actor,"operation":self.operation,"outcome":outcome,"details":details,
            "received_at":self.received.micros_rfc3339(),
            "recorded_at":now.micros_rfc3339(),
            "clock":clock,"prev_hash":hex(&prev)});
        let digest = event_hash(&body)?;
        sqlx::query(
            "INSERT INTO record_events(tenant_id,seq,event_id,body,digest) VALUES($1,$2,$3,$4,$5)",
        )
        .bind(self.tenant)
        .bind(seq)
        .bind(id)
        .bind(body)
        .bind(&digest)
        .execute(&mut *conn)
        .await?;
        sqlx::query("INSERT INTO record_outbox(tenant_id,seq,destination) VALUES($1,$2,'anchor'),($1,$2,'archive')")
            .bind(self.tenant).bind(seq).execute(&mut *conn).await?;
        sqlx::query("UPDATE record_heads SET seq=$2,digest=$3,recorded_at=$4 WHERE tenant_id=$1")
            .bind(self.tenant)
            .bind(seq)
            .bind(digest)
            .bind(now)
            .execute(conn)
            .await?;
        Ok(id)
    }
}

pub(super) fn merkle(mut nodes: Vec<Vec<u8>>) -> Result<String> {
    if nodes.is_empty() {
        return Err(Error::Integrity);
    }
    for node in &mut nodes {
        *node = Sha256::new().chain_update([0]).chain_update(&*node).finalize().to_vec();
    }
    while nodes.len() > 1 {
        nodes = nodes
            .chunks(2)
            .map(|pair| match pair {
                [a, b] => Sha256::new()
                    .chain_update([1])
                    .chain_update(a)
                    .chain_update(b)
                    .finalize()
                    .to_vec(),
                _ => pair[0].clone(),
            })
            .collect()
    }
    Ok(hex(&nodes[0]))
}

pub(super) async fn verify_chain(
    conn: &mut PgConnection,
    tenant: Uuid,
    current: Uuid,
) -> Result<Value> {
    check_range(conn, tenant, Some(current)).await
}

pub(super) async fn check_range(
    conn: &mut PgConnection,
    tenant: Uuid,
    current: Option<Uuid>,
) -> Result<Value> {
    let (end, digest): (i64, Vec<u8>) =
        sqlx::query_as("SELECT seq,digest FROM record_heads WHERE tenant_id=$1")
            .bind(tenant)
            .fetch_one(&mut *conn)
            .await?;
    let mut seq = 0;
    let mut prev = vec![0; 32];
    let mut leaves = Vec::new();
    let mut pending = std::collections::BTreeMap::new();
    while seq < end {
        let events=sqlx::query_as::<_,Event>("SELECT seq,event_id,body,digest FROM record_events WHERE tenant_id=$1 AND seq>$2 AND seq<=$3 ORDER BY seq LIMIT 512")
            .bind(tenant).bind(seq).bind(end).fetch_all(&mut *conn).await?;
        if events.is_empty() {
            return Err(Error::Integrity);
        }
        for e in events {
            e.verify(tenant)?;
            if e.body["outcome"] == "sealed" {
                lineage::validate(conn, tenant, &e).await?;
            }
            seq += 1;
            if e.seq != seq || e.body["prev_hash"] != hex(&prev) {
                return Err(Error::Integrity);
            }
            let attempt: Uuid = serde_json::from_value(e.body["attempt_id"].clone())
                .map_err(|_| Error::Integrity)?;
            let binding = json!([
                e.body["actor"],
                e.body["ingress_id"],
                e.body["request_id"],
                e.body["operation"],
                e.body["policy_id"],
                e.body["policy_sha256"]
            ]);
            // Legacy outcomes remain hash-covered historical data only.
            match e.body["outcome"].as_str() {
                Some("attempt") if attempt == e.event_id => {
                    pending.insert(attempt, binding);
                }
                Some(
                    "sealed" | "preserved" | "signed" | "success" | "failure" | "authorized"
                    | "replay",
                ) if pending.remove(&attempt).as_ref() == Some(&binding) => {}
                _ => return Err(Error::Integrity),
            }
            prev = e.digest;
            leaves.push(prev.clone());
        }
    }
    let valid: bool = sqlx::query_scalar(include_str!("reconcile.sql"))
        .bind(tenant)
        .fetch_one(&mut *conn)
        .await?;
    if !valid || prev != digest || current.is_some_and(|id| pending.remove(&id).is_none()) {
        return Err(Error::Integrity);
    }
    Ok(
        json!({"through":end.to_string(),"head":hex(&prev),"merkle_root":merkle(leaves)?,"externally_verified":false,"unresolved_attempts":pending.keys().collect::<Vec<_>>()}),
    )
}
