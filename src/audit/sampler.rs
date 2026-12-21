use super::*;
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
#[derive(Default)]
pub(super) struct Sampler {
    window: Option<(Instant, u32)>,
    reads: HashMap<String, (Instant, Option<CreateAuditLogInput>)>,
}
impl Sampler {
    pub fn allow(&mut self, rate: f64, limit: Option<u32>) -> bool {
        if rate < 1. && (Uuid::new_v4().as_u128() >> 96) as f64 >= rate * 4294967296. {
            return false;
        }
        if let Some(max) = limit {
            let slot = self.window.get_or_insert((Instant::now(), 0));
            if slot.0.elapsed() >= Duration::from_secs(1) {
                *slot = (Instant::now(), 0)
            }
            if slot.1 >= max {
                return false;
            }
            slot.1 += 1;
        }
        true
    }
}
type Shared = Arc<Mutex<Sampler>>;
impl Writer {
    pub(super) fn sample(&self, e: CreateAuditLogInput, rate: f64) -> Option<CreateAuditLogInput> {
        let cfg = &self.config.sampling;
        let mut state = self.sampler.lock().unwrap();
        if cfg.smart_window_ms == 0 {
            return state.allow(rate, cfg.per_second).then_some(e);
        }
        let key =
            json!([e.tenant_id, e.operation, e.path, e.metadata.as_ref()?["identity"]]).to_string();
        if let Some((_, last)) = state.reads.get_mut(&key) {
            *last = Some(e);
            return None;
        }
        if state.reads.len() >= self.config.queue_size {
            return Some(e);
        }
        let start = Instant::now();
        state.reads.insert(key.clone(), (start, None));
        let writer = self.clone();
        let delay = Duration::from_millis(cfg.smart_window_ms);
        tokio::spawn(async move {
            tokio::time::sleep(delay).await;
            // Reserve before removing the buffered tail. Flush sees either the
            // tail in the map or its message already queued, even under backpressure.
            let Ok(slot) = writer.queue.reserve().await else { return };
            let mut state = writer.sampler.lock().unwrap();
            if state.reads.get(&key).is_some_and(|v| v.0 == start)
                && let Some((_, Some(event))) = state.reads.remove(&key)
            {
                slot.send(queue::Message::Event(Box::new(event), None));
            }
        });
        Some(e)
    }
    pub(super) async fn drain_samples(&self) -> anyhow::Result<()> {
        let pending: Vec<_> =
            self.sampler.lock().unwrap().reads.drain().filter_map(|(_, (_, v))| v).collect();
        for e in pending {
            self.record(e).await?;
        }
        Ok(())
    }
}
pub(super) type State = Shared;
