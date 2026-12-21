use crate::storage::models::mount_entry::*;
use anyhow::{Result, ensure};
pub(crate) fn mode(source: &MountSource, mode: MountMode) -> Result<()> {
    ensure!(
        match source {
            MountSource::Host { .. } => true,
            MountSource::WorkingLayer => mode != MountMode::CopyOnWrite,
            _ => mode != MountMode::ReadWrite,
        },
        "Invalid mode for mount source"
    );
    Ok(())
}
pub fn validate(e: &CreateMountEntry) -> Result<()> {
    let path = e.virtual_path.to_str().ok_or_else(|| anyhow::anyhow!("Invalid path"))?;
    ensure!(
        super::io::clean(path)? == path
            && !(path == "/" && e.is_file)
            && !e.virtual_path.starts_with("/.tarbox"),
        "Invalid mount path"
    );
    ensure!(
        !e.name.trim().is_empty() && e.name.len() <= 255 && !e.name.contains('/'),
        "Invalid mount name"
    );
    mode(&e.source, e.mode)?;
    match &e.source {
        MountSource::Host { path } => ensure!(
            path.is_absolute() && !path.components().any(|x| x == std::path::Component::ParentDir),
            "Invalid host path"
        ),
        MountSource::Layer { subpath, .. } | MountSource::Published { subpath, .. } => {
            if let Some(p) = subpath {
                super::io::clean(&format!("/{}", p.display()))?;
            }
        }
        _ => (),
    }
    Ok(())
}

use crate::storage::PgMountEntryRepository;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::PgPool;
use std::path::PathBuf;
use uuid::Uuid;

#[derive(Debug, Serialize, Deserialize)]
pub struct MountConfig {
    pub mounts: Vec<Entry>,
}
#[derive(Debug, Serialize, Deserialize)]
pub struct Entry {
    #[serde(default)]
    pub name: String,
    #[serde(alias = "virtual_path")]
    pub path: PathBuf,
    #[serde(default)]
    pub source: String,
    pub mode: MountMode,
    #[serde(default, alias = "is_file")]
    pub file: bool,
    #[serde(default = "enabled")]
    pub enabled: bool,
    #[serde(alias = "source_subpath", skip_serializing_if = "Option::is_none")]
    pub subpath: Option<PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub metadata: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub host_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none", alias = "source_publish_name")]
    pub published_layer_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_mount_id: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_tenant_id: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_layer_id: Option<Uuid>,
}
fn enabled() -> bool {
    true
}
impl Entry {
    fn label(&self) -> String {
        if self.name.is_empty() {
            self.path
                .file_name()
                .map(|v| v.to_string_lossy().to_string())
                .unwrap_or_else(|| "root".into())
        } else {
            self.name.clone()
        }
    }
    fn spec(&self) -> Result<String> {
        if !self.source.is_empty() {
            ensure!(self.source_type.is_none(), "Ambiguous mount source");
            return Ok(self.source.clone());
        }
        Ok(
            match self
                .source_type
                .as_deref()
                .or(self.published_layer_name.as_ref().map(|_| "published"))
            {
                Some("working_layer") => "working_layer".into(),
                Some("host") => format!(
                    "host:{}",
                    self.host_path.as_ref().ok_or_else(|| anyhow::anyhow!("Missing host path"))?
                ),
                Some("published") => format!(
                    "published:{}",
                    self.published_layer_name
                        .as_ref()
                        .ok_or_else(|| anyhow::anyhow!("Missing publish name"))?
                ),
                Some("layer") => format!(
                    "layer:{}:{}",
                    self.source_mount_id
                        .or(self.source_tenant_id)
                        .or(self.source_layer_id)
                        .ok_or_else(|| anyhow::anyhow!("Missing layer source"))?,
                    self.source_layer_id.map(|v| v.to_string()).unwrap_or_else(|| "current".into())
                ),
                _ => anyhow::bail!("Unknown mount source"),
            },
        )
    }
    fn parse(&self) -> Result<CreateMountEntry> {
        let spec = self.spec()?;
        let subpath = self.subpath.clone();
        let source = match spec.split_once(':') {
            _ if spec == "working_layer" => MountSource::WorkingLayer,
            Some(("host", path)) => MountSource::Host { path: path.into() },
            Some(("published", n)) if !n.trim().is_empty() => {
                MountSource::Published { publish_name: n.into(), subpath }
            }
            Some(("layer", s))
                if s.split_once(':').is_some_and(|(a, b)| !a.is_empty() && !b.is_empty()) =>
            {
                MountSource::Layer { source_mount_id: Uuid::nil(), layer_id: None, subpath }
            }
            _ => anyhow::bail!("Invalid mount source"),
        };
        ensure!(
            self.subpath.is_none()
                || matches!(source, MountSource::Layer { .. } | MountSource::Published { .. }),
            "Subpath requires a layer"
        );
        let e = CreateMountEntry {
            name: self.label(),
            virtual_path: self.path.clone(),
            source,
            mode: self.mode,
            is_file: self.file,
            metadata: self.metadata.clone(),
        };
        validate(&e)?;
        Ok(e)
    }
    async fn resolve(&self, pool: &PgPool, t: Uuid) -> Result<CreateMountEntry> {
        let mut e = self.parse()?;
        if let MountSource::Layer { .. } = &e.source {
            let spec = self.spec()?;
            let (owner, target) = spec[6..].split_once(':').unwrap();
            let rows:Vec<(Uuid,Uuid,Uuid,bool,Option<String>)>=sqlx::query_as(
 "SELECT s.tenant_id,s.mount_entry_id,l.layer_id,l.is_working,p.publish_name
 FROM mount_entries s JOIN tenants t USING(tenant_id) JOIN layers l USING(tenant_id,mount_entry_id)
 LEFT JOIN published_mounts p ON p.mount_entry_id=s.mount_entry_id AND
 ((p.target_type='working_layer' AND l.is_working) OR p.layer_id=l.layer_id)
 AND (p.scope='public' OR $3=ANY(p.allowed_tenants))
 WHERE s.enabled AND s.source_type='working_layer'
 AND ($1 IN (t.tenant_name,t.tenant_id::text,s.mount_entry_id::text,l.layer_id::text) OR (s.tenant_id=$3 AND s.name=$1))
 AND (($2='current' AND l.is_working) OR ($2 IN (l.layer_name,l.layer_id::text) AND NOT l.is_working))
 AND (s.tenant_id=$3 OR p.publish_id IS NOT NULL)")
 .bind(owner).bind(target).bind(t).fetch_all(pool).await?;
            ensure!(rows.len() == 1, "Layer unavailable, ambiguous or access denied");
            let (tenant, id, layer, working, published) = &rows[0];
            ensure!(self.source_tenant_id.is_none_or(|x| x == *tenant), "Source tenant mismatch");
            e.source = if *tenant == t {
                MountSource::Layer {
                    source_mount_id: *id,
                    layer_id: (!working).then_some(*layer),
                    subpath: self.subpath.clone(),
                }
            } else {
                MountSource::Published {
                    publish_name: published
                        .clone()
                        .ok_or_else(|| anyhow::anyhow!("Access denied"))?,
                    subpath: self.subpath.clone(),
                }
            };
        }
        Ok(e)
    }
}

impl MountConfig {
    pub fn validate(&self) -> Result<()> {
        let mut names = std::collections::HashSet::new();
        for (i, e) in self.mounts.iter().enumerate() {
            let m = e.parse()?;
            ensure!(names.insert(m.name), "Duplicate mount name");
            ensure!(
                !self.mounts[..i]
                    .iter()
                    .any(|v| v.path.starts_with(&e.path) || e.path.starts_with(&v.path)),
                "MountPathConflict"
            );
        }
        Ok(())
    }
    pub async fn apply(&self, pool: &PgPool, t: Uuid, replace: bool) -> Result<Vec<MountEntry>> {
        self.validate()?;
        let mut inputs = vec![];
        for e in &self.mounts {
            inputs.push((e.resolve(pool, t).await?, e.enabled))
        }
        PgMountEntryRepository::new(pool.clone()).apply(t, inputs, replace).await
    }
    pub fn export(mounts: &[MountEntry]) -> Self {
        Self {
            mounts: mounts
                .iter()
                .map(|m| {
                    let (source, subpath) = match &m.source {
                        MountSource::WorkingLayer => ("working_layer".into(), None),
                        MountSource::Host { path } => (format!("host:{}", path.display()), None),
                        MountSource::Published { publish_name, subpath } => {
                            (format!("published:{publish_name}"), subpath.clone())
                        }
                        MountSource::Layer { source_mount_id, layer_id, subpath } => (
                            format!(
                                "layer:{source_mount_id}:{}",
                                layer_id
                                    .map(|id| id.to_string())
                                    .unwrap_or_else(|| "current".into())
                            ),
                            subpath.clone(),
                        ),
                    };
                    Entry {
                        name: m.name.clone(),
                        path: m.virtual_path.clone(),
                        mode: m.mode,
                        file: m.is_file,
                        enabled: m.enabled,
                        metadata: m.metadata.clone(),
                        source,
                        subpath,
                        source_type: None,
                        host_path: None,
                        published_layer_name: None,
                        source_mount_id: None,
                        source_tenant_id: None,
                        source_layer_id: None,
                    }
                })
                .collect(),
        }
    }
}

pub fn describe(m: &MountEntry) -> Value {
    let mut v = json!({"mount_entry_id":m.mount_entry_id,"tenant_id":m.tenant_id,"name":m.name,"virtual_path":m.virtual_path,"is_file":m.is_file,"mode":m.mode,"enabled":m.enabled,"current_layer_id":m.current_layer_id,"metadata":m.metadata,"created_at":m.created_at,"updated_at":m.updated_at});
    let source = match &m.source {
        MountSource::WorkingLayer => json!({"source_type":"working_layer"}),
        MountSource::Host { path } => json!({"source_type":"host","host_path":path}),
        MountSource::Published { publish_name, subpath } => {
            json!({"source_type":"published","published_layer_name":publish_name,"source_subpath":subpath})
        }
        MountSource::Layer { source_mount_id, layer_id, subpath } => {
            json!({"source_type":"layer","source_mount_id":source_mount_id,"source_tenant_id":m.tenant_id,"source_layer_id":layer_id,"source_subpath":subpath})
        }
    };
    v.as_object_mut().unwrap().extend(source.as_object().unwrap().clone());
    v
}

#[cfg(test)]
mod tests {
    use super::*;
    fn entry(source: &str, mode: &str) -> Value {
        json!({"path":"/work","mode":mode,"source":source})
    }
    fn valid(v: Value) -> bool {
        serde_json::from_value::<MountConfig>(json!({"mounts":[v]}))
            .is_ok_and(|c| c.validate().is_ok())
    }
    macro_rules! check {
        ($name:ident,$spec:expr,$ok:expr) => {
            #[test]
            fn $name() {
                assert_eq!(valid($spec), $ok);
            }
        };
    }
    check!(working_read, entry("working_layer", "ro"), true);
    check!(working_write, entry("working_layer", "rw"), true);
    check!(working_cow, entry("working_layer", "cow"), false);
    check!(host_read, entry("host:/usr", "ro"), true);
    check!(host_write, entry("host:/shared", "rw"), true);
    check!(host_copy, entry("host:/shared", "cow"), true);
    check!(relative_host, entry("host:relative", "ro"), false);
    check!(host_escape, entry("host:/mnt/../secrets", "ro"), false);
    check!(published_empty, entry("published:", "ro"), false);
    check!(public_write, entry("published:m", "rw"), false);
    check!(public_cow, entry("published:m", "cow"), true);
    check!(layer_write, entry("layer:t:v", "rw"), false);
    check!(layer_read, entry("layer:t:v", "ro"), true);
    check!(layer_cow, entry("layer:t:current", "cow"), true);
    check!(missing_layer, entry("layer:t", "ro"), false);
    check!(invalid_protocol, entry("http://host", "ro"), false);
    check!(invalid_mode, entry("working_layer", "write"), false);
    check!(invalid_path, json!({"source":"working_layer","mode":"rw","path":"a"}), false);
    check!(escape, json!({"source":"working_layer","mode":"rw","path":"/a/.."}), false);
    check!(
        control_path,
        json!({"source":"working_layer","mode":"rw","path":"/.tarbox/secret"}),
        false
    );
    check!(file_root, json!({"source":"working_layer","mode":"rw","path":"/","file":true}), false);
    check!(
        subpath_escape,
        json!({"source":"published:m","mode":"cow","path":"/data","subpath":"../other"}),
        false
    );
    check!(
        unsupported_subpath,
        json!({"source":"working_layer","mode":"rw","path":"/data","subpath":"/a"}),
        false
    );
    check!(
        invalid_name,
        json!({"name":"a/b","source":"working_layer","mode":"ro","path":"/data"}),
        false
    );
    check!(
        dto_work,
        json!({"name":"w","virtual_path":"/w","source_type":"working_layer","mode":"rw"}),
        true
    );
    check!(
        dto_host,
        json!({"virtual_path":"/x","source_type":"host","host_path":"/srv","mode":"rw"}),
        true
    );
    check!(
        dto_pub,
        json!({"virtual_path":"/x","source_type":"published","published_layer_name":"share","mode":"ro"}),
        true
    );
    check!(
        dto_layer,
        json!({"virtual_path":"/x","source_type":"layer","source_mount_id":Uuid::new_v4(),"mode":"ro"}),
        true
    );
    check!(dto_missing_host, json!({"virtual_path":"/x","source_type":"host","mode":"ro"}), false);
    check!(
        dto_missing_name,
        json!({"virtual_path":"/x","source_type":"published","mode":"ro"}),
        false
    );
    check!(dto_missing_id, json!({"virtual_path":"/x","source_type":"layer","mode":"ro"}), false);
    check!(
        dto_ambiguous,
        json!({"virtual_path":"/x","source":"working_layer","source_type":"host","mode":"ro"}),
        false
    );

    macro_rules! toml_case {
        ($name:ident,$fields:expr,$ok:expr) => {
            #[test]
            fn $name() {
                let config = format!("[[mounts]]\n{}", $fields);
                let parsed = toml::from_str::<MountConfig>(&config);
                assert_eq!(parsed.as_ref().is_ok_and(|c| c.validate().is_ok()), $ok);
                if $ok {
                    let c = parsed.unwrap();
                    let text = toml::to_string(&c).unwrap();
                    let d: MountConfig = toml::from_str(&text).unwrap();
                    assert_eq!(
                        d.mounts[0].parse().unwrap().source,
                        c.mounts[0].parse().unwrap().source
                    );
                }
            }
        };
    }
    toml_case!(named, "name='x'\npath='/x'\nsource='working_layer'\nmode='rw'", true);
    toml_case!(unnamed, "path='/x'\nsource='working_layer'\nmode='rw'", true);
    toml_case!(file, "file=true\npath='/x'\nsource='host:/data/file'\nmode='ro'", true);
    toml_case!(off, "enabled=false\npath='/x'\nsource='published:data'\nmode='cow'", true);
    toml_case!(sub, "path='/x'\nsource='layer:t:v'\nsubpath='/dir'\nmode='ro'", true);
    toml_case!(no_mode, "path='/x'\nsource='working_layer'", false);
    toml_case!(no_path, "mode='ro'\nsource='working_layer'", false);
    toml_case!(wrong_type, "path='/x'\nsource='working_layer'\nmode='ro'\nfile=1", false);
    toml_case!(
        nested,
        "path='/x'\nsource='working_layer'\nmode='rw'\n[[mounts]]\npath='/x/y'\nsource='working_layer'\nmode='ro'",
        false
    );
    toml_case!(
        duplicate,
        "name='x'\npath='/y'\nsource='working_layer'\nmode='rw'\n[[mounts]]\npath='/x'\nsource='working_layer'\nmode='ro'",
        false
    );
}
