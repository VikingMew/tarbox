use super::{metrics::METRICS, *};
use std::time::Duration;

pub(super) enum Message {
    Event(Box<CreateAuditLogInput>, Option<oneshot::Sender<()>>),
    Flush(oneshot::Sender<()>),
    Shutdown(oneshot::Sender<()>),
}
impl Writer {
    pub fn with_config(pool: &PgPool, config: AuditConfig) -> anyhow::Result<Self> {
        config.validate()?;
        let (queue, rx) = mpsc::channel(config.queue_size);
        let failures = prometheus::IntCounter::new("writer_failures", "Failed rows")?;
        tokio::spawn(worker(pool.clone(), rx, config.clone(), failures.clone()));
        Ok(Self {
            queue,
            config: std::sync::Arc::new(config),
            failures,
            sampler: Default::default(),
        })
    }
    async fn send(&self, m: Message) -> anyhow::Result<()> {
        self.queue.send(m).await.map_err(|_| anyhow::anyhow!("Audit worker closed"))
    }
    pub async fn record(&self, e: CreateAuditLogInput) -> anyhow::Result<()> {
        self.send(Message::Event(Box::new(e), None)).await
    }
    pub async fn record_sync(&self, e: CreateAuditLogInput) -> anyhow::Result<()> {
        let (ack, done) = oneshot::channel();
        self.send(Message::Event(Box::new(e), Some(ack))).await?;
        Ok(done.await?)
    }
    pub async fn flush(&self) -> anyhow::Result<()> {
        self.drain_samples().await?;
        let (ack, done) = oneshot::channel();
        self.send(Message::Flush(ack)).await?;
        done.await?;
        anyhow::ensure!(self.failures.get() == 0, "An audit batch failed");
        Ok(())
    }
    pub async fn shutdown(&self) -> anyhow::Result<()> {
        self.drain_samples().await?;
        let (ack, done) = oneshot::channel();
        self.send(Message::Shutdown(ack)).await?;
        done.await?;
        anyhow::ensure!(self.failures.get() == 0, "An audit batch failed");
        Ok(())
    }
}
async fn worker(
    pool: PgPool,
    mut rx: mpsc::Receiver<Message>,
    cfg: AuditConfig,
    failures: prometheus::IntCounter,
) {
    let repo = AuditLogOperations::new(&pool);
    let mut stop = vec![];
    while let Some(first) = rx.recv().await {
        let mut events = Vec::with_capacity(cfg.batch_size);
        let mut acks = vec![];
        let deadline = tokio::time::Instant::now() + Duration::from_millis(cfg.batch_timeout_ms);
        let mut next = Some(first);
        while let Some(m) = next {
            match m {
                Message::Event(e, ack) => {
                    events.push(*e);
                    if let Some(a) = ack {
                        acks.push(a);
                    }
                }
                Message::Flush(a) => {
                    acks.push(a);
                    break;
                }
                Message::Shutdown(a) => {
                    rx.close();
                    stop.push(a);
                    break;
                }
            }
            if events.len() >= cfg.batch_size {
                break;
            }
            next = match rx.try_recv() {
                Ok(m) => Some(m),
                Err(_) if !acks.is_empty() || cfg.batch_timeout_ms == 0 => None,
                Err(_) => tokio::time::timeout_at(deadline, rx.recv()).await.ok().flatten(),
            };
        }
        if !events.is_empty() {
            let _timer = METRICS.latency.start_timer();
            let n = events.len() as u64;
            METRICS.size.observe(n as f64);
            let mut result = repo.insert_batch(&events).await;
            for delay in [5, 25, 125] {
                // Only retry confirmed rollbacks or failures before connection acquisition.
                let transient =
                    match result.as_ref().err().and_then(|e| e.downcast_ref::<sqlx::Error>()) {
                        Some(sqlx::Error::PoolTimedOut) => true,
                        Some(sqlx::Error::Database(e)) => {
                            matches!(e.code().as_deref(), Some("40001" | "40P01"))
                        }
                        _ => false,
                    };
                if !transient {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(delay)).await;
                result = repo.insert_batch(&events).await;
            }
            if let Err(e) = result {
                tracing::error!(error=%e,count=n,"Audit batch failed");
                failures.inc_by(n);
                METRICS.dropped.inc_by(n);
                continue;
            }
            METRICS.recorded.inc_by(n);
        }
        for a in acks {
            let _ = a.send(());
        }
    }
    for a in stop {
        let _ = a.send(());
    }
}
