pub(in crate::api) use crate::composition::{
    catalog::{Change, Publish},
    config::{Entry, MountConfig},
};
use serde::Deserialize;
use uuid::Uuid;
#[derive(Deserialize)]
pub(in crate::api) struct Snapshot {
    pub(in crate::api) name: String,
    pub(in crate::api) description: Option<String>,
    #[serde(default)]
    pub(in crate::api) mounts: Vec<String>,
    #[serde(default)]
    pub(in crate::api) skip_unchanged: bool,
}
#[derive(Deserialize)]
pub(in crate::api) struct Restore {
    pub(in crate::api) layer_id: Uuid,
}

#[derive(Deserialize)]
pub(in crate::api) struct LayerPublication {
    pub(in crate::api) publish_name: String,
    pub(in crate::api) description: Option<String>,
    pub(in crate::api) scope: String,
    pub(in crate::api) allowed_tenants: Option<Vec<Uuid>>,
}
