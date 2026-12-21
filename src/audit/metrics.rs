use prometheus::{Encoder, Histogram, HistogramOpts, IntCounter, Registry, TextEncoder};
use std::sync::LazyLock;

pub(super) struct Metrics {
    pub recorded: IntCounter,
    pub dropped: IntCounter,
    pub latency: Histogram,
    pub size: Histogram,
}
pub(super) static METRICS: LazyLock<Metrics> = LazyLock::new(|| Metrics {
    recorded: IntCounter::new("tarbox_audit_events_total", "Committed events").unwrap(),
    dropped: IntCounter::new("tarbox_audit_dropped_total", "Failed asynchronous events").unwrap(),
    latency: Histogram::with_opts(HistogramOpts::new(
        "tarbox_audit_write_latency",
        "Batch write seconds",
    ))
    .unwrap(),
    size: Histogram::with_opts(
        HistogramOpts::new("tarbox_audit_batch_size", "Batch rows")
            .buckets(vec![1., 16., 64., 128., 256., 512., 1024., 4096.]),
    )
    .unwrap(),
});
impl super::Writer {
    pub fn queued(&self) -> usize {
        self.queue.max_capacity() - self.queue.capacity()
    }
    pub fn healthy(&self) -> bool {
        !self.queue.is_closed() && self.failures.get() == 0
    }
    pub fn prometheus(&self) -> Result<String, prometheus::Error> {
        let r = Registry::new();
        let q = prometheus::IntGauge::new("tarbox_audit_queue_size", "Pending queue messages")?;
        q.set(self.queued() as i64);
        r.register(Box::new(q))?;
        r.register(Box::new(METRICS.recorded.clone()))?;
        r.register(Box::new(METRICS.dropped.clone()))?;
        r.register(Box::new(METRICS.latency.clone()))?;
        r.register(Box::new(METRICS.size.clone()))?;
        let mut buf = Vec::new();
        TextEncoder::new().encode(&r.gather(), &mut buf)?;
        Ok(String::from_utf8_lossy(&buf).into_owned())
    }
}
