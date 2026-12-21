//! Strict restore validation against a pinned independent witness and a
//! pre-backup control fingerprint. Never advance a cursor or repair a mismatch.
use super::*;

#[derive(clap::Args)]
pub struct Recovery {
    #[command(flatten)]
    trust: Trust,
    /// SHA-256 emitted by recovery-checkpoint before the backup.
    #[arg(long)]
    checkpoint: String,
}

impl Recovery {
    pub async fn verify(self, pool: &PgPool) -> Result<()> {
        let started = std::time::Instant::now();
        let state = self.trust.inspect(pool).await?;
        ensure!(
            hash(&jcs(&state)?) == self.checkpoint,
            "Restored state differs from the approved checkpoint"
        );
        println!("{}", json!({"verified":state,"verification_ms":started.elapsed().as_millis()}));
        Ok(())
    }
}

impl Trust {
    pub async fn checkpoint(&self, pool: &PgPool) -> Result<()> {
        let state = self.inspect(pool).await?;
        println!("{}", json!({"checkpoint":hash(&jcs(&state)?),"state":state}));
        Ok(())
    }

    async fn inspect(&self, pool: &PgPool) -> Result<Value> {
        let t = self.tenant_id;
        let cursor = self.scan()?;
        self.require_latest(&cursor)?;
        ensure!(!self.path(cursor.seq + 1, false).try_exists()?, "Unwitnessed archive tail");
        let mut tx = pool.begin().await?;
        sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ").execute(&mut *tx).await?;
        sqlx::query("SET LOCAL TIME ZONE 'UTC'").execute(&mut *tx).await?;
        let rows:Vec<(i64,i64,Vec<u8>,String)>=sqlx::query_as(
            "SELECT first_seq,last_seq,event_hash,receipt_hash FROM record_anchor_receipts WHERE tenant_id=$1 ORDER BY first_seq")
            .bind(t).fetch_all(&mut *tx).await?;
        ensure!(rows == cursor.batches, "Restored delivery receipts diverge from the witness");
        let check = ledger::check_range(&mut tx, t, None)
            .await
            .map_err(|e| anyhow::anyhow!("Restored ledger verification failed: {e:?}"))?;
        ensure!(
            check["through"].as_str() == Some(cursor.seq.to_string().as_str())
                && check["head"] == hex(&cursor.last),
            "Restored head does not match witness"
        );
        ensure!(
            check["unresolved_attempts"] == json!([]),
            "Unresolved attempts require investigation"
        );
        let ids: Vec<Uuid> =
            sqlx::query_scalar("SELECT version_id FROM record_versions WHERE tenant_id=$1")
                .bind(t)
                .fetch_all(&mut *tx)
                .await?;
        for id in &ids {
            versions::load(&mut tx, t, *id)
                .await
                .map_err(|e| anyhow::anyhow!("Invalid restored version {id}: {e:?}"))?;
        }
        // Hash database-produced text locally. No credentials, tokens or key
        // material are printed. Stable ordering is independent of insertion order.
        let controls: String =
            sqlx::query_scalar(include_str!("recovery.sql")).bind(t).fetch_one(&mut *tx).await?;
        let incomplete: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT ingress_id FROM record_ingress
            WHERE tenant_id=$1 GROUP BY ingress_id HAVING count(*)<>2)",
        )
        .bind(t)
        .fetch_one(&mut *tx)
        .await?;
        ensure!(!incomplete, "Unresolved ingress requires investigation");
        let holds: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM record_active_holds WHERE tenant_id=$1")
                .bind(t)
                .fetch_one(&mut *tx)
                .await?;
        let protections:bool=sqlx::query_scalar("SELECT count(*)=14 AND bool_and(tgenabled IN ('O','A')) FROM pg_trigger
          WHERE (tgrelid,tgname) IN (('record_ingress'::regclass,'immutable_ingress'),('record_publications'::regclass,'immutable_publication'),('record_clock_faults'::regclass,'immutable_clock'),('record_clock_samples'::regclass,'immutable_clock'),('record_clock_reviews'::regclass,'immutable_clock'),
          ('record_clock_policy'::regclass,'immutable_clock'),('record_clock_samples'::regclass,'evaluate_clock'),
          ('record_clock_reviews'::regclass,'review_clock'),
          ('record_versions'::regclass,'immutable_rows'),
          ('record_events'::regclass,'immutable_rows'),('record_results'::regclass,'immutable_rows'),
          ('record_outbox'::regclass,'immutable_rows'),
          ('record_anchor_receipts'::regclass,'immutable_receipts'),('record_versions'::regclass,'block_preserved_tombstone'))")
            .fetch_one(&mut *tx).await?;
        ensure!(protections, "Required record protections disabled or missing");
        tx.commit().await?;
        Ok(json!({"domain":"tarbox.recovery.v1","tenant_id":t,"receipt":cursor.previous,
            "through":check["through"],"head":check["head"],"versions":ids.len().to_string(),
            "active_holds":holds.to_string(),"controls_sha256":hash(controls.as_bytes())}))
    }
}
