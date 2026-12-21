use anyhow::Result;
use std::{fs, path::Path};
use tarbox::composition::config::MountConfig;
pub(crate) fn load(path: &Path) -> Result<MountConfig> {
    let cfg: MountConfig = toml::from_str(&fs::read_to_string(path)?)?;
    cfg.validate()?;
    Ok(cfg)
}
