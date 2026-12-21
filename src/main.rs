mod cli;
use anyhow::Result;
use clap::{Parser, Subcommand};
use std::sync::Arc;
use tarbox::config::DatabaseConfig;
use tarbox::fs::FileSystem;
use tarbox::fuse::{MountOptions, mount, unmount};
use tarbox::storage::{
    CreateTenantInput, DatabasePool, InodeType, LayerOperations, TenantOperations, TenantRepository,
};
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt};
use uuid::Uuid;

#[derive(Parser)]
#[command(name = "tarbox")]
#[command(about = "PostgreSQL-based filesystem for AI agents", long_about = None)]
struct Cli {
    #[command(subcommand)]
    command: Commands,

    #[arg(long, global = true, help = "Tenant name (required for file operations)")]
    tenant: Option<String>,
}

#[derive(Subcommand)]
enum Commands {
    /// Archive pending events and publish independent hash receipts.
    Anchor(tarbox::archive::Worker),
    /// Verify record archives against an independent witness without database access.
    VerifyArchive(tarbox::archive::Trust),
    /// Capture tenant controls and fully witnessed ledger state before backup.
    RecoveryCheckpoint(tarbox::archive::Trust),
    /// Reconcile an isolated restored database against a trusted checkpoint.
    VerifyRecovery(tarbox::archive::Recovery),
    /// Verify and extract an offline review bundle, optionally including a PDF.
    ExportArchive(tarbox::archive::Export),
    /// Write canonical policy bytes to stdout for independent approval.
    PolicyMessage {
        #[arg(long)]
        tenant_id: Uuid,
        #[arg(long)]
        administrator: Uuid,
        #[arg(long)]
        record_class: String,
        #[arg(long)]
        expires_at: tarbox::Timestamp,
    },
    /// Validate and append a policy. Prints its SHA-256 pin.
    PublishPolicy {
        #[arg(long)]
        message: std::path::PathBuf,
    },
    /// Serve controlled records behind a gateway using TARBOX_RECORD_GATEWAY_TOKEN.
    ServeRecords {
        #[arg(long)]
        tenant_id: Uuid,
        #[arg(long)]
        policy_pin: String,
        #[arg(long, default_value = "127.0.0.1:8081")]
        listen: std::net::SocketAddr,
    },
    /// Query a tenant's append-only filesystem log as JSON Lines.
    Audit(cli::audit::Audit),
    /// Serve tenant administration only, using TARBOX_ADMIN_TOKEN.
    ServeAdmin {
        #[arg(long, default_value = "127.0.0.1:8082")]
        listen: std::net::SocketAddr,
    },
    /// Serve one tenant using TARBOX_API_TOKEN or TARBOX_FILE_GATEWAY_TOKEN.
    Serve {
        #[arg(long, default_value = "127.0.0.1:8080")]
        listen: std::net::SocketAddr,
    },
    #[command(about = "Initialize database schema")]
    Init,

    #[command(subcommand, about = "Tenant management commands")]
    Tenant(TenantCommands),

    #[command(about = "Create directory")]
    Mkdir {
        #[arg(help = "Directory path to create")]
        path: String,
    },

    #[command(about = "List directory contents")]
    Ls {
        #[arg(default_value = "/", help = "Directory path to list")]
        path: String,
    },

    #[command(about = "Remove empty directory")]
    Rmdir {
        #[arg(help = "Directory path to remove")]
        path: String,
    },

    #[command(about = "Create empty file")]
    Touch {
        #[arg(help = "File path to create")]
        path: String,
    },

    #[command(about = "Write content to file")]
    Write {
        #[arg(help = "File path")]
        path: String,
        #[arg(help = "Content to write")]
        content: String,
    },

    #[command(about = "Read and display file content")]
    Cat {
        #[arg(help = "File path to read")]
        path: String,
    },

    #[command(about = "Remove file")]
    Rm {
        #[arg(help = "File path to remove")]
        path: String,
    },

    #[command(about = "Display file or directory information")]
    Stat {
        #[arg(help = "Path to stat")]
        path: String,
    },

    /// Snapshot selected mounts or all working mounts.
    Snapshot(cli::Snapshot),
    /// Publish a working mount or fixed snapshot, or list publications.
    Publish(cli::Publication),
    /// Withdraw a named mount publication.
    Unpublish {
        #[arg(long, short)]
        mount: String,
    },
    /// Discover and administer published layers.
    #[command(subcommand)]
    Layer(cli::Layer),
    #[command(
        about = "Mount via FUSE or manage a tenant composition",
        subcommand_precedence_over_arg = true
    )]
    Mount {
        #[arg(help = "Mount point directory")]
        mountpoint: Option<String>,
        #[command(subcommand)]
        action: Option<cli::Mount>,

        #[arg(long, help = "Allow other users to access")]
        allow_other: bool,

        #[arg(long, help = "Allow root to access")]
        allow_root: bool,

        #[arg(long, help = "Mount as read-only")]
        read_only: bool,
    },

    #[command(about = "Unmount FUSE filesystem")]
    Umount {
        #[arg(help = "Mount point directory")]
        mountpoint: String,
    },

    #[command(about = "Start CSI gRPC server")]
    Csi {
        #[arg(
            long,
            default_value = "unix:///var/lib/kubelet/plugins/tarbox.csi.io/csi.sock",
            help = "CSI endpoint (unix socket)"
        )]
        endpoint: String,

        #[arg(long, default_value = "all", help = "Run mode: controller, node, or all")]
        mode: String,

        #[arg(long, default_value = "tarbox-node", help = "Node ID (required for node mode)")]
        node_id: String,

        #[arg(long, default_value = ":9090", help = "Metrics address")]
        metrics_addr: String,
    },
}

#[derive(Subcommand)]
enum TenantCommands {
    #[command(about = "Create new tenant")]
    Create {
        #[arg(help = "Tenant name")]
        name: String,
    },

    #[command(about = "Display tenant information")]
    Info {
        #[arg(help = "Tenant name")]
        name: String,
    },

    #[command(about = "List all tenants")]
    List,

    #[command(about = "Delete tenant and all its data")]
    Delete {
        #[arg(help = "Tenant name")]
        name: String,
    },
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::registry()
        .with(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "tarbox=info".into()),
        )
        .with(tracing_subscriber::fmt::layer().with_writer(std::io::stderr))
        .init();

    let cli = Cli::parse();
    let config = DatabaseConfig {
        url: std::env::var("DATABASE_URL")
            .unwrap_or_else(|_| "postgres://postgres:postgres@localhost:5432/tarbox".into()),
        max_connections: 10,
        min_connections: 2,
    };

    match cli.command {
        Commands::Anchor(worker) => worker.run(&sqlx::PgPool::connect(&config.url).await?).await,
        Commands::VerifyArchive(trust) => trust.verify(),
        Commands::RecoveryCheckpoint(trust) => {
            trust.checkpoint(&sqlx::PgPool::connect(&config.url).await?).await
        }
        Commands::VerifyRecovery(recovery) => {
            recovery.verify(&sqlx::PgPool::connect(&config.url).await?).await
        }
        Commands::ExportArchive(export) => export.run(),
        Commands::PolicyMessage { tenant_id, administrator, record_class, expires_at } => {
            use std::io::Write;
            let bytes = tarbox::policy::message(
                &sqlx::PgPool::connect(&config.url).await?,
                tenant_id,
                administrator,
                &record_class,
                expires_at,
            )
            .await?;
            std::io::stdout().write_all(&bytes)?;
            Ok(())
        }
        Commands::PublishPolicy { message } => {
            let pin = tarbox::policy::publish(
                &sqlx::PgPool::connect(&config.url).await?,
                &std::fs::read(message)?,
            )
            .await?;
            println!("{pin}");
            Ok(())
        }
        Commands::ServeRecords { tenant_id, policy_pin, listen } => {
            let app = tarbox::policy::router(
                sqlx::PgPool::connect(&config.url).await?,
                tenant_id,
                policy_pin,
                &std::env::var("TARBOX_RECORD_GATEWAY_TOKEN")?,
            )
            .await?;
            let listener = tokio::net::TcpListener::bind(listen).await?;
            axum::serve(listener, app)
                .with_graceful_shutdown(async {
                    let _ = tokio::signal::ctrl_c().await;
                })
                .await?;
            Ok(())
        }
        Commands::Audit(cmd) => {
            let tenant = get_tenant_id(&config, &cli.tenant).await?;
            cmd.run(&sqlx::PgPool::connect(&config.url).await?, tenant).await
        }
        Commands::ServeAdmin { listen } => {
            let app = tarbox::api::admin_router(
                sqlx::PgPool::connect(&config.url).await?,
                &std::env::var("TARBOX_ADMIN_TOKEN")?,
            )?;
            let listener = tokio::net::TcpListener::bind(listen).await?;
            axum::serve(listener, app)
                .with_graceful_shutdown(async {
                    let _ = tokio::signal::ctrl_c().await;
                })
                .await?;
            Ok(())
        }
        Commands::Serve { listen } => {
            let id = get_tenant_id(&config, &cli.tenant).await?;
            let pool = DatabasePool::new(&config).await?;
            FileSystem::new(pool.pool(), id).await?;
            let app = if std::env::var_os("TARBOX_FILE_GATEWAY_TOKEN").is_some() {
                tarbox::api::gateway_router(
                    pool.pool().clone(),
                    id,
                    &std::env::var("TARBOX_FILE_GATEWAY_TOKEN")?,
                )?
            } else {
                tarbox::api::router(pool.pool().clone(), id, &std::env::var("TARBOX_API_TOKEN")?)?
            };
            let listener = tokio::net::TcpListener::bind(listen).await?;
            axum::serve(listener, app)
                .with_graceful_shutdown(async {
                    let _ = tokio::signal::ctrl_c().await;
                })
                .await?;
            Ok(())
        }
        Commands::Init => {
            let pool = DatabasePool::new(&config).await?;
            pool.run_migrations().await?;
            println!("Database schema initialized successfully");
            Ok(())
        }
        Commands::Tenant(tenant_cmd) => {
            let pool = DatabasePool::new(&config).await?;
            let tenant_ops = TenantOperations::new(pool.pool());
            handle_tenant_command(tenant_cmd, tenant_ops).await
        }
        Commands::Mkdir { path } => {
            let tenant_id = get_tenant_id(&config, &cli.tenant).await?;
            let pool = DatabasePool::new(&config).await?;
            let fs = FileSystem::new(pool.pool(), tenant_id).await?;
            fs.create_directory(&path).await?;
            println!("Created directory: {}", path);
            Ok(())
        }
        Commands::Ls { path } => {
            let tenant_id = get_tenant_id(&config, &cli.tenant).await?;
            let pool = DatabasePool::new(&config).await?;
            let fs = FileSystem::new(pool.pool(), tenant_id).await?;
            let entries = fs.list_directory(&path).await?;
            for entry in entries {
                let suffix = if entry.inode_type == InodeType::Dir { "/" } else { "" };
                println!("{}{}", entry.name, suffix);
            }
            Ok(())
        }
        Commands::Rmdir { path } => {
            let tenant_id = get_tenant_id(&config, &cli.tenant).await?;
            let pool = DatabasePool::new(&config).await?;
            let fs = FileSystem::new(pool.pool(), tenant_id).await?;
            fs.remove_directory(&path).await?;
            println!("Removed directory: {}", path);
            Ok(())
        }
        Commands::Touch { path } => {
            let tenant_id = get_tenant_id(&config, &cli.tenant).await?;
            let pool = DatabasePool::new(&config).await?;
            let fs = FileSystem::new(pool.pool(), tenant_id).await?;
            fs.create_file(&path).await?;
            println!("Created file: {}", path);
            Ok(())
        }
        Commands::Write { path, content } => {
            let tenant_id = get_tenant_id(&config, &cli.tenant).await?;
            let pool = DatabasePool::new(&config).await?;
            let fs = FileSystem::new(pool.pool(), tenant_id).await?;
            fs.write_file(&path, content.as_bytes()).await?;
            println!("Wrote {} bytes to {}", content.len(), path);
            Ok(())
        }
        Commands::Cat { path } => {
            let tenant_id = get_tenant_id(&config, &cli.tenant).await?;
            let pool = DatabasePool::new(&config).await?;
            let fs = FileSystem::new(pool.pool(), tenant_id).await?;
            let data = fs.read_file(&path).await?;
            let content = String::from_utf8_lossy(&data);
            print!("{}", content);
            Ok(())
        }
        Commands::Rm { path } => {
            let tenant_id = get_tenant_id(&config, &cli.tenant).await?;
            let pool = DatabasePool::new(&config).await?;
            let fs = FileSystem::new(pool.pool(), tenant_id).await?;
            fs.delete_file(&path).await?;
            println!("Removed file: {}", path);
            Ok(())
        }
        Commands::Stat { path } => {
            let tenant_id = get_tenant_id(&config, &cli.tenant).await?;
            let pool = DatabasePool::new(&config).await?;
            let fs = FileSystem::new(pool.pool(), tenant_id).await?;
            let inode = fs.stat(&path).await?;
            println!("  File: {}", path);
            println!("  Size: {}", inode.size);
            println!("  Type: {:?}", inode.inode_type);
            println!("  Mode: {:o}", inode.mode);
            println!("   Uid: {}", inode.uid);
            println!("   Gid: {}", inode.gid);
            println!("Access: {}", inode.atime);
            println!("Modify: {}", inode.mtime);
            println!("Change: {}", inode.ctime);
            Ok(())
        }
        cmd @ (Commands::Snapshot(_)
        | Commands::Publish(_)
        | Commands::Unpublish { .. }
        | Commands::Layer(_)
        | Commands::Mount { action: Some(_), .. }) => cli::run(cmd, &config.url, cli.tenant).await,
        Commands::Mount { mountpoint, allow_other, allow_root, read_only, .. } => {
            let mountpoint = mountpoint
                .ok_or_else(|| anyhow::anyhow!("Provide a FUSE mountpoint or mount command"))?;
            let tenant_id = get_tenant_id(&config, &cli.tenant).await?;
            let pool = DatabasePool::new(&config).await?;

            let mount_options = MountOptions {
                allow_other,
                allow_root,
                read_only,
                fsname: Some(format!("tarbox:{}", cli.tenant.as_ref().unwrap())),
                auto_unmount: true,
            };

            println!("Mounting Tarbox filesystem at: {}", mountpoint);
            println!("Tenant: {}", cli.tenant.as_ref().unwrap());
            println!("Press Ctrl+C to unmount");

            let backend = Arc::new(
                tarbox::fuse::backend::TarboxBackend::new(Arc::new(pool.pool().clone()), tenant_id)
                    .await?,
            );
            let _session = mount(backend, &mountpoint, mount_options)?;

            // Keep the process running until Ctrl+C
            tokio::signal::ctrl_c().await?;

            println!("\nUnmounting filesystem...");
            Ok(())
        }
        Commands::Umount { mountpoint } => {
            unmount(&mountpoint)?;
            println!("Unmounted: {}", mountpoint);
            Ok(())
        }
        Commands::Csi { endpoint, mode, node_id, metrics_addr } => {
            handle_csi_command(config, endpoint, mode, node_id, metrics_addr).await
        }
    }
}

async fn handle_tenant_command(
    command: TenantCommands,
    tenant_ops: TenantOperations<'_>,
) -> Result<()> {
    match command {
        TenantCommands::Create { name } => {
            let tenant = tenant_ops.create(CreateTenantInput { tenant_name: name.clone() }).await?;
            println!("Created tenant: {}", name);
            println!("Tenant ID: {}", tenant.tenant_id);
            println!("Root inode: {}", tenant.root_inode_id);
            Ok(())
        }
        TenantCommands::Info { name } => {
            let tenant = tenant_ops.get_by_name(&name).await?;
            match tenant {
                Some(t) => {
                    println!("Tenant: {}", t.tenant_name);
                    println!("  ID: {}", t.tenant_id);
                    println!("  Root inode: {}", t.root_inode_id);
                    println!("  Created: {}", t.created_at);
                    Ok(())
                }
                None => {
                    eprintln!("Tenant not found: {}", name);
                    std::process::exit(1);
                }
            }
        }
        TenantCommands::List => {
            let tenants = tenant_ops.list().await?;
            if tenants.is_empty() {
                println!("No tenants found");
            } else {
                println!("Tenants:");
                for tenant in tenants {
                    println!("  {} ({})", tenant.tenant_name, tenant.tenant_id);
                }
            }
            Ok(())
        }
        TenantCommands::Delete { name } => {
            let tenant = tenant_ops.get_by_name(&name).await?;
            match tenant {
                Some(t) => {
                    tenant_ops.delete(t.tenant_id).await?;
                    println!("Deleted tenant: {}", name);
                    Ok(())
                }
                None => {
                    eprintln!("Tenant not found: {}", name);
                    std::process::exit(1);
                }
            }
        }
    }
}

async fn get_tenant_id(config: &DatabaseConfig, tenant_name: &Option<String>) -> Result<Uuid> {
    let name = tenant_name
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("--tenant option is required for file operations"))?;

    let pool = DatabasePool::new(config).await?;
    cli::tenant(pool.pool(), name).await
}

async fn handle_csi_command(
    config: DatabaseConfig,
    endpoint: String,
    mode: String,
    node_id: String,
    metrics_addr: String,
) -> Result<()> {
    use tarbox::csi::{
        ControllerService, CsiServer, IdentityService, MountManager, NodeService, SnapshotManager,
        TenantMapper,
    };

    println!("Starting Tarbox CSI Driver");
    println!("  Mode: {}", mode);
    println!("  Endpoint: {}", endpoint);
    println!("  Node ID: {}", node_id);
    println!("  Metrics: {}", metrics_addr);

    // Create pool and leak it to get 'static lifetime
    // This is safe because CSI server runs until process exit
    let pool = Box::leak(Box::new(DatabasePool::new(&config).await?));
    let pool_ref = pool.pool();

    // Create shared components
    let tenant_ops = Arc::new(TenantOperations::new(pool_ref));
    let layer_ops = Arc::new(LayerOperations::new(pool_ref));
    let tenant_mapper = Arc::new(TenantMapper::new(tenant_ops.clone(), layer_ops.clone()));
    let snapshot_manager = Arc::new(SnapshotManager::new(layer_ops.clone()));

    // Create Identity service (always needed)
    let identity = IdentityService::new();

    match mode.as_str() {
        "controller" => {
            println!("Starting in Controller mode...");
            let controller = ControllerService::new(
                tenant_mapper.clone(),
                snapshot_manager.clone(),
                tenant_ops.clone(),
            );

            CsiServer::serve_controller(identity, controller, endpoint).await?;
        }
        "node" => {
            println!("Starting in Node mode...");
            let mount_manager = Arc::new(MountManager::new(tenant_ops.clone()));

            let node = NodeService::with_node_id(tenant_mapper.clone(), mount_manager, node_id);

            CsiServer::serve_node(identity, node, endpoint).await?;
        }
        "all" => {
            println!("Starting in All mode (controller + node)...");
            let controller = ControllerService::new(
                tenant_mapper.clone(),
                snapshot_manager.clone(),
                tenant_ops.clone(),
            );

            let mount_manager = Arc::new(MountManager::new(tenant_ops.clone()));
            let node = NodeService::with_node_id(tenant_mapper.clone(), mount_manager, node_id);

            CsiServer::serve_all(identity, controller, node, endpoint).await?;
        }
        _ => {
            anyhow::bail!("Invalid mode: {}. Must be one of: controller, node, all", mode);
        }
    }

    Ok(())
}
