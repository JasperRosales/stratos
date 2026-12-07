mod api;
mod client;
mod config;
mod db;
mod deploy;
mod error;
mod logs;
mod models;
mod monitor;
mod state;

use clap::{Parser, Subcommand};
use std::time::Duration;

#[derive(Parser)]
#[command(
    name = "stratos",
    version,
    about = "Mini cloud platform: deploy apps from source, manage environments, stream logs, monitor services."
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Run the Stratos API server
    Serve {
        #[arg(long, env = "STRATOS_PORT", default_value_t = 7100)]
        port: u16,
        #[arg(long, env = "STRATOS_DB", default_value = "data/stratos.db")]
        db: String,
        /// Require this key in X-API-Key on every /api request
        #[arg(long, env = "STRATOS_API_KEY")]
        api_key: Option<String>,
        #[arg(long, env = "STRATOS_PORT_BASE", default_value_t = 18080)]
        port_base: u16,
        /// Default deployment driver for deploys that don't specify one
        #[arg(long, env = "STRATOS_DRIVER", default_value = "process")]
        driver: String,
        /// Address to listen on; 0.0.0.0 accepts outside connections (needed on Render or in a container)
        #[arg(long, env = "STRATOS_BIND", default_value = "127.0.0.1")]
        bind: std::net::IpAddr,
    },
    /// Deploy an app from a local source directory (auto-detects Node/Rust/Python/static).
    /// Add --docker to build a Docker image and run the app as a container.
    Deploy {
        /// Path to the app's source directory
        source: String,
        #[arg(long)]
        app: String,
        #[arg(long, default_value = "prod")]
        env: String,
        #[arg(long)]
        build_command: Option<String>,
        #[arg(long)]
        start_command: Option<String>,
        /// Build a Docker image and run the app as a container
        #[arg(long)]
        docker: bool,
        #[arg(long, default_value = "http://127.0.0.1:7100")]
        host: String,
    },
    /// Show platform/deployment status
    Status {
        /// Optional deployment id; omit to list recent deployments
        id: Option<String>,
        #[arg(long, default_value = "http://127.0.0.1:7100")]
        host: String,
    },
    /// Show logs for a deployment (use -f to follow)
    Logs {
        id: String,
        #[arg(short, long)]
        follow: bool,
        #[arg(long, default_value_t = 100)]
        tail: usize,
        #[arg(long, default_value = "http://127.0.0.1:7100")]
        host: String,
    },
    /// Stop a running deployment
    Stop {
        id: String,
        #[arg(long, default_value = "http://127.0.0.1:7100")]
        host: String,
    },
    /// Restart a stopped/crashed deployment
    Start {
        id: String,
        #[arg(long, default_value = "http://127.0.0.1:7100")]
        host: String,
    },
    /// List apps (or create one with --create)
    Apps {
        #[arg(long)]
        create: Option<String>,
        #[arg(long, default_value = "http://127.0.0.1:7100")]
        host: String,
    },
    /// Set an environment variable for an app's environment
    SetVar {
        app: String,
        env: String,
        /// KEY=VALUE
        pair: String,
        #[arg(long, default_value = "http://127.0.0.1:7100")]
        host: String,
    },
}

async fn run_client(cmd: Command) -> anyhow::Result<()> {
    match cmd {
        Command::Serve { .. } => unreachable!("handled in main"),
        Command::Deploy { source, app, env, build_command, start_command, docker, host } => {
            let c = client::Client::new(&host);
            c.deploy_and_wait(
                &source,
                &app,
                &env,
                build_command.as_deref(),
                start_command.as_deref(),
                if docker { Some("docker") } else { None },
            )
            .await?;
        }
        Command::Status { id, host } => {
            let c = client::Client::new(&host);
            match id {
                Some(id) => {
                    let d = c.get(&format!("/api/deployments/{id}")).await?;
                    println!("{}", serde_json::to_string_pretty(&d)?);
                }
                None => {
                    let deps = c.get("/api/deployments").await?;
                    let apps = c.get("/api/apps").await?;
                    println!("apps:");
                    if let Some(list) = apps.as_array() {
                        if list.is_empty() {
                            println!("  (none — deploy something with `stratos deploy <dir> --app <name>`)");
                        }
                        for a in list {
                            println!("  {}  {}", a["name"].as_str().unwrap_or("?"), a["description"].as_str().unwrap_or(""));
                        }
                    }
                    println!("\ndeployments:");
                    if let Some(list) = deps.as_array() {
                        if list.is_empty() {
                            println!("  (none)");
                        }
                        for d in list {
                            println!(
                                "  {:8}  {}  app={} env={} driver={} port={} restarts={}",
                                d["status"].as_str().unwrap_or("?"),
                                d["id"].as_str().unwrap_or("?"),
                                d["app_id"].as_str().unwrap_or("?"),
                                d["env_id"].as_str().unwrap_or("?"),
                                d["driver"].as_str().unwrap_or("process"),
                                d["port"].as_i64().map(|p| p.to_string()).unwrap_or("-".into()),
                                d["restarts"].as_i64().unwrap_or(0),
                            );
                        }
                    }
                }
            }
        }
        Command::Logs { id, follow, tail, host } => {
            let c = client::Client::new(&host);
            let mut after_id = 0i64;
            // First pull the tail, then optionally follow with incremental polling.
            let logs = c
                .get(&format!("/api/deployments/{id}/logs?limit={tail}"))
                .await?;
            if let Some(rows) = logs.as_array() {
                for r in rows {
                    after_id = after_id.max(r["id"].as_i64().unwrap_or(0));
                    println!("[{:<7}] {}", r["stream"].as_str().unwrap_or("?"), r["message"].as_str().unwrap_or(""));
                }
            }
            if follow {
                loop {
                    tokio::time::sleep(Duration::from_millis(800)).await;
                    let logs = c
                        .get(&format!("/api/deployments/{id}/logs?after_id={after_id}&limit=500"))
                        .await?;
                    if let Some(rows) = logs.as_array() {
                        for r in rows {
                            after_id = after_id.max(r["id"].as_i64().unwrap_or(0));
                            println!("[{:<7}] {}", r["stream"].as_str().unwrap_or("?"), r["message"].as_str().unwrap_or(""));
                        }
                    }
                }
            }
        }
        Command::Stop { id, host } => {
            let c = client::Client::new(&host);
            c.post_empty(&format!("/api/deployments/{id}/stop")).await?;
            println!("stop signalled for {id}");
        }
        Command::Start { id, host } => {
            let c = client::Client::new(&host);
            let v = c.post_empty(&format!("/api/deployments/{id}/start")).await?;
            println!("restarted as deployment {}", v["id"].as_str().unwrap_or("?"));
        }
        Command::Apps { create, host } => {
            let c = client::Client::new(&host);
            if let Some(name) = create {
                let v = c.post("/api/apps", serde_json::json!({ "name": name })).await?;
                println!("created app {} ({})", v["name"].as_str().unwrap_or("?"), v["id"].as_str().unwrap_or("?"));
            } else {
                let apps = c.get("/api/apps").await?;
                for a in apps.as_array().unwrap_or(&vec![]) {
                    println!("{}  {}", a["name"].as_str().unwrap_or("?"), a["id"].as_str().unwrap_or("?"));
                }
            }
        }
        Command::SetVar { app, env, pair, host } => {
            let (key, value) = pair
                .split_once('=')
                .ok_or_else(|| anyhow::anyhow!("pair must be KEY=VALUE"))?;
            let c = client::Client::new(&host);
            // Resolve env id via app detail.
            let apps = c.get("/api/apps").await?;
            let app_id = apps
                .as_array()
                .and_then(|l| l.iter().find(|a| a["name"] == app))
                .and_then(|a| a["id"].as_str())
                .ok_or_else(|| anyhow::anyhow!("app '{app}' not found"))?
                .to_string();
            let detail = c.get(&format!("/api/apps/{app_id}")).await?;
            let env_id = detail["environments"]
                .as_array()
                .and_then(|l| l.iter().find(|e| e["name"] == env))
                .and_then(|e| e["id"].as_str())
                .ok_or_else(|| anyhow::anyhow!("env '{env}' not found for app '{app}' (deploy first, or it is created on deploy)"))?
                .to_string();
            c.put_var(&env_id, key, value).await?;
            println!("set {key} for {app}/{env} (applies on next deployment)");
        }
    }
    Ok(())
}

impl client::Client {
    pub async fn put_var(&self, env_id: &str, key: &str, value: &str) -> anyhow::Result<()> {
        self.put(
            &format!("/api/environments/{env_id}/vars"),
            serde_json::json!({ "key": key, "value": value }),
        )
        .await
        .map(|_| ())
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();

    match cli.command {
        Command::Serve { port, db, api_key, port_base, driver, bind } => {
            tracing_subscriber::fmt()
                .with_env_filter(
                    tracing_subscriber::EnvFilter::try_from_default_env()
                        .unwrap_or_else(|_| "stratos=info,tower_http=warn".into()),
                )
                .init();

            let cfg = config::Config::from_args(port, db, api_key, port_base, driver);
            let pool = db::connect(&cfg).await?;
            let st = state::new(pool, cfg);
            monitor::reconcile_at_boot(&st).await;

            tokio::spawn(monitor::health_loop(st.clone()));
            tokio::spawn(monitor::metrics_loop(st.clone()));

            let app = api::routes(st.clone());
            let addr = std::net::SocketAddr::from((bind, port));
            let listener = tokio::net::TcpListener::bind(addr).await?;
            tracing::info!("stratos api listening on http://{addr}");
            tracing::info!("app port range starts at {}", st.cfg.public_port());

            // Ctrl-C: stop all supervised deployments, then exit.
            let shutdown_state = st.clone();
            axum::serve(listener, app)
                .with_graceful_shutdown(async move {
                    let _ = tokio::signal::ctrl_c().await;
                    tracing::info!("shutting down; stopping all deployments");
                    for entry in shutdown_state.procs.iter() {
                        entry.token.cancel();
                    }
                })
                .await?;
        }
        other => run_client(other).await?,
    }
    Ok(())
}
