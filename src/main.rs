use anyhow::Context;
use clap::Parser;
use tracing_subscriber::EnvFilter;

use avmm::api;
use avmm::config::{Cli, Command, Settings};
use avmm::manager::Manager;
use avmm::prereqs;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    init_tracing();

    let cli = Cli::parse();
    let settings = match Settings::from_global(cli.global) {
        Ok(settings) => settings,
        Err(message) => {
            eprintln!("error: {message}");
            std::process::exit(2);
        }
    };

    match cli.command {
        Command::Serve { listen } => serve(settings, listen).await,
        Command::Doctor => {
            let report = prereqs::check(&settings).await;
            println!("{}", serde_json::to_string_pretty(&report)?);
            if report.ready {
                Ok(())
            } else {
                eprintln!("not ready: one or more required host prerequisites are missing");
                std::process::exit(1);
            }
        }
    }
}

fn init_tracing() {
    let filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new("avmm=info,warn"));
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false)
        .init();
}

async fn serve(settings: Settings, listen: String) -> anyhow::Result<()> {
    let manager = Manager::init(settings).await?;

    let listener = tokio::net::TcpListener::bind(&listen)
        .await
        .with_context(|| format!("failed to bind {listen}"))?;
    let local_addr = listener.local_addr()?;

    tracing::info!(
        listen = %local_addr,
        data_dir = %manager.settings.data_dir.display(),
        cvd_home = %manager.settings.cvd_home.display(),
        default_build = %manager.settings.default_build,
        "avmm API server listening"
    );
    if !cfg!(target_os = "linux") {
        tracing::warn!(
            "Cuttlefish requires a Linux host with KVM; this host is '{}' so device creation will fail until avmm runs on Linux",
            std::env::consts::OS
        );
    }

    axum::serve(listener, api::router(manager))
        .with_graceful_shutdown(shutdown_signal())
        .await
        .context("HTTP server error")?;
    Ok(())
}

async fn shutdown_signal() {
    let _ = tokio::signal::ctrl_c().await;
    tracing::info!("shutdown signal received; stopping HTTP server");
}
