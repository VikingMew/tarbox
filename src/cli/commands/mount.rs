use super::*;
#[derive(Subcommand)]
pub enum Mount {
    /// Atomically replace the mount map with a TOML file.
    Apply {
        #[arg(long, short)]
        config: PathBuf,
    },
    /// List configured mounts including disabled entries.
    List {
        #[arg(long, conflicts_with = "toml")]
        json: bool,
        #[arg(long)]
        toml: bool,
    },
    /// Save a reusable TOML configuration.
    Export {
        #[arg(long, short)]
        output: PathBuf,
    },
    /// Check syntax, modes and path conflicts without connecting.
    Validate {
        #[arg(long, short)]
        config: PathBuf,
    },
    /// Delete all mount entries and their local chains.
    Clear,
    /// Delete a mount and its local layers.
    Remove {
        #[arg(long, short)]
        mount: String,
    },
    /// Enable a configured mount.
    Enable {
        #[arg(long, short)]
        mount: String,
    },
    /// Disable a mount without deleting its history.
    Disable {
        #[arg(long, short)]
        mount: String,
    },
    /// Change permissions or visibility.
    Update {
        #[arg(long, short)]
        mount: String,
        #[arg(long,value_parser=["ro","rw","cow"])]
        mode: Option<String>,
        #[arg(long)]
        enabled: Option<bool>,
    },
    /// Resolve a virtual path to its source.
    Resolve { path: String },
    /// List a mount's layers and snapshot IDs.
    Layers {
        #[arg(long, short)]
        mount: String,
    },
    /// Fork a working layer from a snapshot and preserve the old head.
    Restore {
        #[arg(long, short)]
        mount: String,
        #[arg(long)]
        layer: String,
    },
}
pub(super) async fn mount(c: &Catalog<'_>, cmd: Mount) -> Result<()> {
    use Mount::*;
    let repo = c.mounts();
    let patch = |n: String, mode, enabled| async move {
        let m = c.named(&n).await?;
        let row = c
            .mounts()
            .update_mount_entry(
                m.mount_entry_id,
                UpdateMountEntry { mode, enabled, metadata: None },
            )
            .await?;
        print(&describe(&row))
    };
    match cmd {
        Apply { config } => {
            let rows = load(&config)?.apply(c.pool, c.tenant, true).await?;
            println!("Applied {} mounts", rows.len())
        }
        List { json, toml } => {
            let rows = repo.list_mount_entries(c.tenant).await?;
            if json {
                return print(&rows.iter().map(describe).collect::<Vec<_>>());
            }
            let cfg = MountConfig::export(&rows);
            if toml {
                print!("{}", toml::to_string_pretty(&cfg)?)
            } else {
                println!("NAME\tPATH\tSOURCE\tMODE\tENABLED");
                for m in cfg.mounts {
                    println!(
                        "{}\t{}\t{}\t{}\t{}",
                        m.name,
                        m.path.display(),
                        m.source,
                        m.mode.as_str(),
                        m.enabled
                    )
                }
            }
        }
        Export { output } => fs::write(
            output,
            toml::to_string_pretty(&MountConfig::export(
                &repo.list_mount_entries(c.tenant).await?,
            ))?,
        )?,
        Clear => {
            repo.set_mount_entries(c.tenant, vec![]).await?;
        }
        Remove { mount } => {
            repo.delete_mount_entry(c.named(&mount).await?.mount_entry_id).await?;
        }
        Enable { mount } => patch(mount, None, Some(true)).await?,
        Disable { mount } => patch(mount, None, Some(false)).await?,
        Update { mount, mode, enabled } => {
            ensure!(mode.is_some() || enabled.is_some(), "Provide --mode or --enabled");
            patch(mount, mode.as_deref().and_then(MountMode::parse_mode), enabled).await?
        }
        Resolve { path } => print(&c.resolve(&path).await?)?,
        Layers { mount } => print(
            &LayerOperations::new(c.pool)
                .get_mount_layers(c.named(&mount).await?.mount_entry_id)
                .await?,
        )?,
        Restore { mount, layer: target } => {
            let (_, id) = layer(c, Some(&mount), &target).await?;
            print(&LayerOperations::new(c.pool).restore_mount(c.tenant, &mount, id).await?)?
        }
        Validate { .. } => unreachable!(),
    }
    Ok(())
}
