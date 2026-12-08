use std::path::PathBuf;
use std::process::Command as ProcessCommand;
use std::sync::Arc;

use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand};
use notify::{RecommendedWatcher, RecursiveMode, Watcher};
use tokio::sync::mpsc;
use uuid::Uuid;

use rice::config::Config;
use rice::init::initialize_project;
use rice::routing::PathRegistry;
use rice::server;
use rice::sync::SyncEngine;
use rice::tree::create_merged_project;

#[derive(Parser)]
#[command(
    name = "rice",
    version,
    about = "Studio-first Roblox project synchronization"
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    Init {
        #[arg(default_value = ".")]
        path: PathBuf,
    },
    Serve {
        #[arg(short, long, default_value = "sync.toml")]
        config: PathBuf,
        #[arg(long)]
        port: Option<u16>,
        #[arg(long)]
        token: Option<String>,
    },
    Build {
        #[arg(short, long, default_value = "sync.toml")]
        config: PathBuf,
        #[arg(short, long)]
        output: PathBuf,
    },
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    match Cli::parse().command {
        Commands::Init { path } => {
            initialize_project(&path)?;
            println!("Initialized Rice project in {}", path.display());
        }
        Commands::Serve {
            config,
            port,
            token,
        } => {
            let mut config = Config::load(&config)?;
            if let Some(port) = port {
                if port == 0 {
                    bail!("--port must be between 1 and 65535");
                }
                config.server.port = port;
            }

            let engine = Arc::new(SyncEngine::new(config.clone())?);
            let _watcher = install_watcher(engine.clone(), config.root.clone())?;
            let token = token.unwrap_or_else(|| Uuid::new_v4().to_string());
            println!(
                "Rice is listening on http://127.0.0.1:{}",
                config.server.port
            );
            println!("Paste this token into plugin/Rice.plugin.lua; do not commit it:\n{token}");
            server::serve(engine, config.server.port, token).await?;
        }
        Commands::Build { config, output } => {
            let config = Config::load(&config)?;
            let registry = PathRegistry::scan(&config)?;
            let generated = create_merged_project(&config, &registry)?;
            let result = ProcessCommand::new("rojo")
                .arg("build")
                .arg(&generated.manifest_path)
                .arg("--output")
                .arg(&output)
                .status()
                .with_context(|| {
                    "starting `rojo build`; install Rojo and ensure `rojo` is on PATH"
                });
            generated.cleanup();
            let status = result?;
            if !status.success() {
                bail!("rojo build exited with status {status}");
            }
        }
    }
    Ok(())
}

fn install_watcher(engine: Arc<SyncEngine>, root: PathBuf) -> Result<RecommendedWatcher> {
    let (sender, mut receiver) = mpsc::channel::<notify::Result<notify::Event>>(512);
    let mut watcher = notify::recommended_watcher(move |result| {
        let _ = sender.blocking_send(result);
    })?;
    watcher.watch(&root, RecursiveMode::Recursive)?;

    tokio::spawn(async move {
        while let Some(result) = receiver.recv().await {
            match result {
                Ok(event) => {
                    for path in event.paths {
                        if let Err(error) = engine.on_fs_path(&path).await {
                            tracing::error!(
                                "filesystem sync failed for {}: {error:#}",
                                path.display()
                            );
                        }
                    }
                }
                Err(error) => tracing::error!("filesystem watcher error: {error}"),
            }
        }
    });
    Ok(watcher)
}
