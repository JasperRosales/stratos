mod api;
mod backup;
mod cli;
mod client;
mod config;
mod db;
mod deploy;
mod error;
mod events;
mod gateway;
mod logs;
mod models;
mod monitor;
mod server;
mod state;

use clap::Parser;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    // Apps run as the same user, which would let them read the API key from /proc/<pid>/environ.
    #[cfg(target_os = "linux")]
    // SAFETY: only sets a flag on this process; children start with the default again.
    unsafe {
        libc::prctl(libc::PR_SET_DUMPABLE, 0);
    }

    match cli::Cli::parse().command {
        cli::Command::Serve(args) => {
            tracing_subscriber::fmt()
                .with_env_filter(
                    tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "stratos=info".into()),
                )
                .init();
            server::run(args).await
        }
        other => cli::run(other).await,
    }
}
