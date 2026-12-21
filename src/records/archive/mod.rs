//! The archive worker runs separately from the application. The database
//! receipt is only a delivery cursor. Offline verification trusts a separate
//! append-only witness, and a separately retained receipt digest.
mod export;
mod recovery;
pub use export::Export;
pub use recovery::Recovery;

use super::{
    ledger::{self, Event, hex},
    versions,
};
use anyhow::{Context, Result, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::{PgConnection, PgPool};
use std::{
    collections::BTreeMap,
    fs,
    io::Write,
    path::{Path, PathBuf},
};
use uuid::Uuid;

#[derive(clap::Args)]
pub struct Trust {
    #[arg(long)]
    tenant_id: Uuid,
    /// Directory on the protected archive volume.
    #[arg(long)]
    store: PathBuf,
    /// Independent, append-only receipt directory.
    #[arg(long)]
    witness: PathBuf,
    /// Latest independent receipt hash. Required except for anchor, which accepts a prior pin.
    #[arg(long)]
    pinned_receipt: Option<String>,
}

#[derive(clap::Args)]
pub struct Worker {
    #[command(flatten)]
    trust: Trust,
    #[arg(long,default_value="128",value_parser=clap::value_parser!(i64).range(1..=1024))]
    batch_size: i64,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Receipt {
    statement: Value,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Item {
    event: Event,
    record: Option<Payload>,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Payload {
    manifest: Value,
    data: String,
}

fn jcs<T: Serialize>(value: &T) -> Result<Vec<u8>> {
    Ok(serde_json_canonicalizer::to_vec(value)?)
}
fn hash(data: &[u8]) -> String {
    hex(&Sha256::digest(data))
}
fn publish(path: &Path, bytes: &[u8]) -> Result<()> {
    let parent = path.parent().context("Missing archive directory")?;
    let mut tmp = tempfile::NamedTempFile::new_in(parent)?;
    tmp.write_all(bytes)?;
    tmp.as_file().sync_all()?;
    tmp.persist_noclobber(path)?;
    fs::File::open(parent)?.sync_all()?;
    Ok(())
}

struct Cursor {
    seq: i64,
    last: Vec<u8>,
    previous: String,
    batches: Vec<(i64, i64, Vec<u8>, String)>,
}
impl Default for Cursor {
    fn default() -> Self {
        Self { seq: 0, last: vec![0; 32], previous: "0".repeat(64), batches: Vec::new() }
    }
}

impl Cursor {
    fn statement(&self, tenant: Uuid, items: &[Item]) -> Result<Value> {
        let mut prev = &self.last;
        let mut hashes = Vec::new();
        for (offset, item) in items.iter().enumerate() {
            let e = &item.event;
            e.verify(tenant).map_err(|_| anyhow::anyhow!("Invalid event {}", e.seq))?;
            ensure!(
                e.seq == self.seq + 1 + offset as i64 && e.body["prev_hash"] == hex(prev),
                "Broken event link at {}",
                e.seq
            );
            ensure!(
                item.record.is_some() == (e.body["outcome"] == "success"),
                "Record coverage mismatch at {}",
                e.seq
            );
            if let Some(p) = &item.record {
                let data = STANDARD.decode(&p.data)?;
                let details = &e.body["details"];
                ensure!(
                    p.manifest["version_id"] == details["version_id"]
                        && p.manifest["record_id"] == details["record_id"]
                        && p.manifest["content"] == versions::checksums(&data)
                        && details["manifest_digest"]
                            == blake3::hash(&jcs(&p.manifest)?).to_string(),
                    "Bad archived version at {}",
                    e.seq
                );
            }
            prev = &e.digest;
            hashes.push(prev.clone());
        }
        let root = ledger::merkle(hashes).map_err(|_| anyhow::anyhow!("Empty archive"))?;
        Ok(json!({"domain":"tarbox.anchor.v2","tenant_id":tenant,
            "hash":"SHA-256","first":(self.seq+1).to_string(),
            "last":(self.seq+items.len() as i64).to_string(),"count":items.len().to_string(),
            "root":root,"head":hex(prev),"previous":self.previous,
            "archive_sha256":hash(&jcs(&items)?)}))
    }
    fn advance(&mut self, items: &[Item], receipt: &Receipt) -> Result<()> {
        let last = &items.last().context("Empty archive")?.event;
        self.last = last.digest.clone();
        self.previous = hash(&jcs(receipt)?);
        self.batches.push((self.seq + 1, last.seq, self.last.clone(), self.previous.clone()));
        self.seq = last.seq;
        Ok(())
    }
}

impl Trust {
    fn path(&self, first: i64, witness: bool) -> PathBuf {
        let base = if witness { &self.witness } else { &self.store };
        base.join(format!("{}-{first:020}.json", self.tenant_id))
    }
    fn scan(&self) -> Result<Cursor> {
        self.scan_with(|_, _| Ok(()))
    }
    fn scan_with(
        &self,
        mut on_batch: impl FnMut(&[Item], &Receipt) -> Result<()>,
    ) -> Result<Cursor> {
        ensure!(
            self.witness.canonicalize()? != self.store.canonicalize()?,
            "Separate witness directory required"
        );
        let prefix = format!("{}-", self.tenant_id);
        let mut files = Vec::new();
        for entry in fs::read_dir(&self.witness)? {
            let entry = entry?;
            if entry.file_name().to_string_lossy().starts_with(&prefix) {
                ensure!(entry.file_type()?.is_file(), "Unexpected witness entry");
                files.push(entry.path());
            }
        }
        files.sort();
        let mut cursor = Cursor::default();
        for path in files {
            ensure!(path == self.path(cursor.seq + 1, true), "Missing or reordered receipt");
            let r: Receipt = serde_json::from_slice(&fs::read(path)?)?;
            let bytes =
                fs::read(self.path(cursor.seq + 1, false)).context("Missing witnessed batch")?;
            let items: Vec<Item> = serde_json::from_slice(&bytes)?;
            ensure!(
                bytes == jcs(&items)? && r.statement == cursor.statement(self.tenant_id, &items)?,
                "Archive does not match witness"
            );
            cursor.advance(&items, &r)?;
            on_batch(&items, &r)?;
        }
        if let Some(pin) = &self.pinned_receipt {
            ensure!(
                cursor.batches.iter().any(|b| &b.3 == pin),
                "Pinned receipt missing from witness chain"
            );
        }
        Ok(cursor)
    }
    fn require_latest(&self, cursor: &Cursor) -> Result<()> {
        ensure!(
            cursor.seq > 0 && self.pinned_receipt.as_ref() == Some(&cursor.previous),
            "Provide the independently pinned latest receipt with --pinned-receipt"
        );
        Ok(())
    }
    pub fn verify(&self) -> Result<()> {
        let cursor = self.scan()?;
        self.require_latest(&cursor)?;
        println!(
            "{}",
            json!({"tenant_id":self.tenant_id,"verified_through":cursor.seq.to_string(),
            "receipt_hash":cursor.previous,"head":hex(&cursor.last),"batches":cursor.batches.len(),
            "unwitnessed_batch":self.path(cursor.seq+1,false).try_exists()?})
        );
        Ok(())
    }
}

pub(super) async fn gate(conn: &mut PgConnection, t: Uuid) -> super::Result<()> {
    let overdue:bool=sqlx::query_scalar("SELECT EXISTS(
        SELECT 1 FROM record_anchor_policy p JOIN record_heads h USING(tenant_id)
        LEFT JOIN LATERAL (SELECT last_seq FROM record_anchor_receipts WHERE tenant_id=p.tenant_id
            ORDER BY last_seq DESC LIMIT 1) a ON true
        JOIN record_events e ON e.tenant_id=p.tenant_id AND e.seq=coalesce(a.last_seq,0)+1
        WHERE p.tenant_id=$1 AND (h.seq-coalesce(a.last_seq,0)>p.max_pending
            OR (e.body->>'recorded_at')::timestamptz + make_interval(secs=>p.max_delay_seconds) < clock_timestamp()))")
        .bind(t).fetch_one(conn).await?;
    if overdue {
        tracing::error!(tenant=%t,"External anchor overdue");
        return Err(super::Error::Unavailable);
    }
    Ok(())
}

impl Worker {
    async fn acknowledge(&self, pool: &PgPool, cursor: &Cursor) -> Result<()> {
        let t = self.trust.tenant_id;
        let mut tx = pool.begin().await?;
        let rows: Vec<(i64,i64,Vec<u8>,String)> = sqlx::query_as(
            "SELECT first_seq,last_seq,event_hash,receipt_hash FROM record_anchor_receipts WHERE tenant_id=$1 ORDER BY first_seq")
            .bind(t).fetch_all(&mut *tx).await?;
        ensure!(cursor.batches.starts_with(&rows), "Witness rollback or fork");
        for (first, last, digest, receipt) in cursor.batches.iter().skip(rows.len()) {
            let count=sqlx::query("INSERT INTO record_anchor_receipts(tenant_id,first_seq,last_seq,event_hash,receipt_hash)
                SELECT tenant_id,$2,seq,digest,$5 FROM record_events WHERE tenant_id=$1 AND seq=$3 AND digest=$4")
                .bind(t).bind(first).bind(last).bind(digest).bind(receipt).execute(&mut *tx).await?;
            ensure!(count.rows_affected() == 1, "Database missing witnessed event");
        }
        tx.commit().await?;
        Ok(())
    }

    pub async fn run(&self, pool: &PgPool) -> Result<()> {
        let mut cursor = self.trust.scan()?;
        let t = self.trust.tenant_id;
        let mut tx = pool.begin().await?;
        sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ").execute(&mut *tx).await?;
        let high: i64 = sqlx::query_scalar(
            "SELECT coalesce((SELECT seq FROM record_heads WHERE tenant_id=$1),0)",
        )
        .bind(t)
        .fetch_one(&mut *tx)
        .await?;
        ensure!(high >= cursor.seq, "Database truncated behind independent witness");
        if cursor.seq > 0 {
            let pinned: Vec<u8> = sqlx::query_scalar(
                "SELECT digest FROM record_events WHERE tenant_id=$1 AND seq=$2",
            )
            .bind(t)
            .bind(cursor.seq)
            .fetch_one(&mut *tx)
            .await?;
            ensure!(pinned == cursor.last, "Database fork at witnessed head");
        }
        if high > 0 {
            ledger::check_range(&mut tx, t, None)
                .await
                .map_err(|e| anyhow::anyhow!("Ledger verification failed: {e:?}"))?;
        }
        tx.commit().await?;
        self.acknowledge(pool, &cursor).await?;
        while cursor.seq < high {
            let first = cursor.seq + 1;
            let archive = self.trust.path(first, false);
            let pending = if archive.try_exists()? { Some(fs::read(&archive)?) } else { None };
            let limit = match &pending {
                Some(bytes) => {
                    let count = serde_json::from_slice::<Vec<Item>>(bytes)?.len();
                    ensure!((1..=1024).contains(&count), "Invalid pending batch size");
                    count as i64
                }
                None => self.batch_size,
            };
            let events=sqlx::query_as::<_,Event>("SELECT e.seq,event_id,body,digest FROM record_events e
                JOIN record_outbox o USING(tenant_id,seq) WHERE tenant_id=$1 AND e.seq BETWEEN $2 AND $3
                AND destination='anchor' ORDER BY e.seq LIMIT $4")
                .bind(t).bind(first).bind(high).bind(limit).fetch_all(pool).await?;
            let mut items = Vec::new();
            for event in events {
                let record = if event.body["outcome"] == "success" {
                    let id = serde_json::from_value(event.body["details"]["version_id"].clone())?;
                    let v = versions::load(&mut *pool.acquire().await?, t, id)
                        .await
                        .map_err(|e| anyhow::anyhow!("Version validation failed: {e:?}"))?;
                    ensure!(event.event_id == v.event_id, "Version references another event");
                    Some(Payload { manifest: v.manifest, data: STANDARD.encode(v.content) })
                } else {
                    None
                };
                items.push(Item { event, record });
            }
            // Retry the exact prefix left by a crash between the two durable writes.
            if let Some(pending) = pending {
                ensure!(pending == jcs(&items)?, "Pending archive mismatch");
            }
            let r = Receipt { statement: cursor.statement(t, &items)? };
            let bytes = jcs(&items)?;
            if !archive.try_exists()? {
                publish(&archive, &bytes)?;
            }
            ensure!(fs::read(&archive)? == bytes, "Archive readback mismatch");
            publish(&self.trust.path(first, true), &jcs(&r)?)?;
            cursor.advance(&items, &r)?;
            self.acknowledge(pool, &cursor).await?;
        }
        println!(
            "{}",
            json!({"tenant_id":t,"through":cursor.seq.to_string(),"receipt_hash":cursor.previous})
        );
        Ok(())
    }
}
