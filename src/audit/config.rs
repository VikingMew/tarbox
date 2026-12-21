use super::Level;
use anyhow::{Result, ensure};
use serde::Deserialize;
use uuid::Uuid;

#[derive(Deserialize, Clone, Debug)]
#[serde(default, deny_unknown_fields)]
pub struct AuditConfig {
    pub level: Level,
    pub queue_size: usize,
    pub batch_size: usize,
    pub batch_timeout_ms: u64,
    pub text_diff: bool,
    pub max_diff_bytes: usize,
    pub rules: Vec<Rule>,
    pub sampling: Sampling,
}
#[derive(Deserialize, Clone, Debug)]
#[serde(deny_unknown_fields)]
pub struct Rule {
    pub path: Option<String>,
    pub tenant_id: Option<Uuid>,
    pub level: Level,
    pub rate: Option<f64>,
}
#[derive(Deserialize, Clone, Debug)]
#[serde(default, deny_unknown_fields)]
pub struct Sampling {
    pub read_operations: f64,
    pub getattr_operations: f64,
    pub list_operations: f64,
    pub per_second: Option<u32>,
    pub smart_window_ms: u64,
}
impl Default for Sampling {
    fn default() -> Self {
        Self {
            read_operations: 1.,
            getattr_operations: 1.,
            list_operations: 1.,
            per_second: None,
            smart_window_ms: 0,
        }
    }
}
impl Default for AuditConfig {
    fn default() -> Self {
        Self {
            level: Level::Standard,
            queue_size: 8192,
            batch_size: 256,
            batch_timeout_ms: 2,
            text_diff: true,
            max_diff_bytes: 1 << 20,
            rules: vec![],
            sampling: Sampling::default(),
        }
    }
}
impl AuditConfig {
    pub fn parse(s: &str) -> Result<Self> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct File {
            audit: AuditConfig,
        }
        let config = toml::from_str::<File>(s)?.audit;
        config.validate()?;
        Ok(config)
    }
    pub fn validate(&self) -> Result<()> {
        let s = &self.sampling;
        ensure!(
            (1..=1_000_000).contains(&self.queue_size)
                && (1..=4096).contains(&self.batch_size)
                && self.batch_timeout_ms <= 60000,
            "Invalid queue or batch settings"
        );
        ensure!(s.smart_window_ms <= 60000 && s.per_second != Some(0), "Invalid sampler limits");
        for rate in [s.read_operations, s.getattr_operations, s.list_operations]
            .into_iter()
            .chain(self.rules.iter().filter_map(|r| r.rate))
        {
            ensure!((0.0..=1.0).contains(&rate), "Invalid sample rate");
        }
        for rule in &self.rules {
            ensure!(rule.path.is_some() || rule.tenant_id.is_some(), "Empty audit rule");
            if let Some(p) = &rule.path {
                ensure!(
                    p.starts_with('/') && !p.strip_suffix("/*").unwrap_or(p).contains('*'),
                    "Use absolute paths with optional /* suffix"
                );
            }
        }
        Ok(())
    }
    pub fn load() -> Result<Self> {
        let mut config = match std::env::var_os("TARBOX_AUDIT_CONFIG") {
            Some(path) => Self::parse(&std::fs::read_to_string(path)?)?,
            None => Self::default(),
        };
        if let Ok(level) = std::env::var("TARBOX_AUDIT_LEVEL") {
            config.level = serde_json::from_value(serde_json::Value::String(level))?;
        }
        if let Ok(rate) = std::env::var("TARBOX_AUDIT_READ_RATE") {
            let r = rate.parse()?;
            config.sampling.read_operations = r;
            config.sampling.list_operations = r;
            config.sampling.getattr_operations = r;
        }
        config.validate()?;
        Ok(config)
    }
    pub fn select(&self, tenant: Uuid, path: &str, op: &str) -> (Level, f64) {
        let rate = match op {
            "read" => self.sampling.read_operations,
            "stat" => self.sampling.getattr_operations,
            "list" => self.sampling.list_operations,
            _ => 1.,
        };
        let normalized = crate::fs::path::normalize_path(path).unwrap_or_else(|_| path.to_owned());
        for r in &self.rules {
            if r.tenant_id.is_some_and(|id| id != tenant) {
                continue;
            }
            if r.path.as_deref().is_none_or(|p| {
                p.strip_suffix('*').map_or(normalized == p, |prefix| normalized.starts_with(prefix))
            }) {
                return (r.level, r.rate.unwrap_or(rate));
            }
        }
        (self.level, rate)
    }
}
