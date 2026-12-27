//! Command-line client.

use crate::client::{Client, DeployOptions};
use crate::config::ServeArgs;
use anyhow::{bail, Context, Result};
use clap::{Args, Parser, Subcommand};
use serde_json::{json, Value};
use std::path::Path;

#[derive(Parser)]
#[command(
    name = "stratos",
    version,
    about = "Mini cloud platform: deploy apps from source, manage environments, stream logs, monitor services."
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Args)]
pub struct Server {
    /// Stratos server to talk to
    #[arg(long, env = "STRATOS_HOST", default_value = "http://127.0.0.1:7100")]
    host: String,
}

#[derive(Subcommand)]
pub enum Command {
    /// Run the Stratos server: API, dashboard and gateway
    Serve(ServeArgs),
    /// Deploy an app from a source directory (auto-detects Node/Rust/Python/static).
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
        /// Build and run in the source directory itself instead of a snapshot of it
        #[arg(long)]
        in_place: bool,
        #[command(flatten)]
        server: Server,
    },
    /// Show what is running, or one deployment in detail
    Status {
        /// Deployment id (or its first characters), <app> or <app>/<env>
        target: Option<String>,
        #[command(flatten)]
        server: Server,
    },
    /// Show logs (use -f to follow)
    Logs {
        /// Deployment id (or its first characters), <app> or <app>/<env>
        target: String,
        #[arg(short, long)]
        follow: bool,
        #[arg(long, default_value_t = 100)]
        tail: usize,
        #[command(flatten)]
        server: Server,
    },
    /// Stop a running deployment
    Stop {
        /// Deployment id (or its first characters), <app> or <app>/<env>
        target: String,
        #[command(flatten)]
        server: Server,
    },
    /// Restart a stopped/crashed deployment
    Start {
        /// Deployment id (or its first characters), <app> or <app>/<env>
        target: String,
        #[command(flatten)]
        server: Server,
    },
    /// Switch an app back to its previous release, without rebuilding
    Rollback {
        app: String,
        #[arg(long, default_value = "prod")]
        env: String,
        #[command(flatten)]
        server: Server,
    },
    /// List apps (or create one with --create)
    Apps {
        #[arg(long)]
        create: Option<String>,
        #[command(flatten)]
        server: Server,
    },
    /// Set an environment variable for an app's environment
    SetVar {
        app: String,
        env: String,
        /// KEY=VALUE
        pair: String,
        #[command(flatten)]
        server: Server,
    },
}

pub async fn run(cmd: Command) -> Result<()> {
    match cmd {
        Command::Serve(_) => unreachable!("handled in main"),
        Command::Deploy { source, app, env, build_command, start_command, docker, in_place, server } => {
            // The server resolves the path, and its working directory isn't ours.
            let source = match std::fs::canonicalize(&source) {
                Ok(path) => path.to_string_lossy().into_owned(),
                Err(_) if Path::new(&source).is_absolute() => source, // may exist on a remote server
                Err(e) => bail!("cannot access {source}: {e}"),
            };
            let options = DeployOptions { source, app, env, build_command, start_command, docker, in_place };
            Client::new(&server.host)?.deploy_and_wait(options).await
        }
        Command::Status { target: Some(target), server } => {
            let c = Client::new(&server.host)?;
            let id = resolve(&c, &target).await?;
            let detail = c.get(&format!("/api/deployments/{id}")).await?;
            println!("{}", serde_json::to_string_pretty(&detail)?);
            Ok(())
        }
        Command::Status { target: None, server } => print_overview(&Client::new(&server.host)?).await,
        Command::Logs { target, follow, tail, server } => {
            let c = Client::new(&server.host)?;
            let id = resolve(&c, &target).await?;
            if follow {
                return c.follow_logs(&id, tail).await;
            }
            for row in list(c.get(&format!("/api/deployments/{id}/logs?limit={tail}")).await?) {
                crate::client::print_log(&row);
            }
            Ok(())
        }
        Command::Stop { target, server } => {
            let c = Client::new(&server.host)?;
            let id = resolve(&c, &target).await?;
            c.post_empty(&format!("/api/deployments/{id}/stop")).await?;
            println!("stopped {id}");
            Ok(())
        }
        Command::Start { target, server } => {
            let c = Client::new(&server.host)?;
            let id = resolve(&c, &target).await?;
            let v = c.post_empty(&format!("/api/deployments/{id}/start")).await?;
            println!("restarted as deployment {}", text(&v["id"]));
            Ok(())
        }
        Command::Rollback { app, env, server } => {
            let c = Client::new(&server.host)?;
            let service = find_service(&c, &app, &env).await?;
            let v = c.post_empty(&format!("/api/environments/{}/rollback", text(&service["env_id"]))).await?;
            c.wait_until_live(text(&v["id"]), &app, &env).await
        }
        Command::Apps { create: Some(name), server } => {
            let v = Client::new(&server.host)?.post("/api/apps", json!({ "name": name })).await?;
            println!("created app {} ({})", text(&v["name"]), text(&v["id"]));
            Ok(())
        }
        Command::Apps { create: None, server } => {
            for app in list(Client::new(&server.host)?.get("/api/apps").await?) {
                println!("{}  {}", text(&app["name"]), text(&app["id"]));
            }
            Ok(())
        }
        Command::SetVar { app, env, pair, server } => {
            let (key, value) = pair.split_once('=').context("pair must be KEY=VALUE")?;
            let c = Client::new(&server.host)?;
            let service = find_service(&c, &app, &env).await?;
            c.put(&format!("/api/environments/{}/vars", text(&service["env_id"])), json!({ "key": key, "value": value }))
                .await?;
            println!("set {key} for {app}/{env} (applies when the app next starts)");
            Ok(())
        }
    }
}

fn text(v: &Value) -> &str {
    v.as_str().unwrap_or("?")
}

fn list(v: Value) -> Vec<Value> {
    match v {
        Value::Array(items) => items,
        _ => Vec::new(),
    }
}

async fn find_service(c: &Client, app: &str, env: &str) -> Result<Value> {
    list(c.get("/api/overview").await?["services"].take())
        .into_iter()
        .find(|s| s["app_name"] == app && s["env_name"] == env)
        .with_context(|| format!("no environment '{env}' of app '{app}' (it is created by the first deploy)"))
}

/// Turn what the user typed into a deployment id: `<app>/<env>`, `<app>` (its
/// prod), a full id, or the unambiguous start of one.
async fn resolve(c: &Client, target: &str) -> Result<String> {
    if target.len() == 36 && target.matches('-').count() == 4 {
        return Ok(target.to_string());
    }
    let (app, env) = target.split_once('/').unwrap_or((target, "prod"));
    if let Ok(service) = find_service(c, app, env).await {
        // Prefer the newest: after a failed deploy, that is the one to look at.
        return service["latest"]["id"]
            .as_str()
            .map(str::to_string)
            .with_context(|| format!("nothing has been deployed to {app}/{env} yet"));
    }
    let mut matches = list(c.get("/api/deployments").await?);
    matches.retain(|d| target.len() >= 4 && text(&d["id"]).starts_with(target));
    match matches.as_slice() {
        [only] => Ok(text(&only["id"]).to_string()),
        [] => bail!("no app or recent deployment matches '{target}'"),
        _ => bail!("'{target}' matches {} deployments; type more of the id", matches.len()),
    }
}

async fn print_overview(c: &Client) -> Result<()> {
    let services = list(c.get("/api/overview").await?["services"].take());
    if services.is_empty() {
        println!("nothing deployed yet: try `stratos deploy <dir> --app <name>`");
        return Ok(());
    }
    let mut table = vec![["SERVICE", "STATUS", "DEPLOYMENT", "CPU", "MEMORY", "RESTARTS", "URL"].map(String::from)];
    for s in &services {
        let (serving, latest) = (&s["serving"], &s["latest"]);
        let shown = if serving.is_null() { latest } else { serving };
        let mut status = shown["status"].as_str().unwrap_or("empty").to_string();
        if !serving.is_null() && latest["id"] != serving["id"] {
            status += &format!(" (newest: {})", text(&latest["status"]));
        }
        let sample = s["metrics"].as_array().and_then(|m| m.last());
        let number = |key: &str, unit: &str| {
            sample.and_then(|m| m[key].as_f64()).map_or("-".into(), |v| format!("{v:.1}{unit}"))
        };
        table.push([
            format!("{}/{}", text(&s["app_name"]), text(&s["env_name"])),
            status,
            shown["id"].as_str().map_or("-".into(), |id| id.chars().take(8).collect()),
            number("cpu_percent", "%"),
            number("mem_mb", " MB"),
            shown["restarts"].as_i64().unwrap_or(0).to_string(),
            if serving.is_null() { "-".into() } else { c.url_of(&s["address"]) },
        ]);
    }
    let width = |col: usize| table.iter().map(|row| row[col].chars().count()).max().unwrap_or(0);
    let widths: Vec<usize> = (0..7).map(width).collect();
    for row in &table {
        let line: Vec<String> = row.iter().zip(&widths).map(|(cell, w)| format!("{cell:<w$}")).collect();
        println!("{}", line.join("  ").trim_end());
    }
    Ok(())
}
