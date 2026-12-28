//! Docker driver: generates a Dockerfile from the detected stack, builds the
//! image (streamed into deployment logs) and runs it as a container mapped to
//! the allocated host port. `deploy::runner` supervises containers and local
//! processes with the same code.

use crate::deploy::detect;
use crate::deploy::process::{self, Group, Ran};
use crate::logs;
use crate::models::Deployment;
use crate::state::AppState;
use anyhow::{bail, Context, Result};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;
use tokio::io::AsyncReadExt;
use tokio::process::{Child, Command};
use tokio_util::sync::CancellationToken;

/// Images belong to releases: a rollback or restart reuses the one built earlier.
fn image_tag(release_id: &str) -> String {
    format!("stratos-local:{}", release_id.get(..8).unwrap_or(release_id))
}

fn release_id(dep: &Deployment) -> &str {
    dep.release_id.as_deref().unwrap_or(&dep.id)
}

pub fn container_name(deployment_id: &str) -> String {
    format!("stratos-{deployment_id}")
}

/// Generate a Dockerfile for the detected stack, unless the source already
/// has one (then None → use the existing file).
pub fn dockerfile_for(dir: &Path) -> Result<Option<String>> {
    if dir.join("Dockerfile").is_file() {
        return Ok(None);
    }

    if dir.join("package.json").is_file() {
        let pkg: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(dir.join("package.json")).context("reading package.json")?,
        )?;
        let scripts = pkg.get("scripts").cloned().unwrap_or(serde_json::json!({}));
        let has_build = scripts.get("build").is_some();

        let start_cmd: Vec<String> = match scripts.get("start").and_then(|s| s.as_str()) {
            // Exec form when the start script is a direct node invocation:
            // lets SIGTERM reach the app instead of npm's wrapper.
            Some(s) if s.trim().starts_with("node ") => {
                s.split_whitespace().map(str::to_string).collect()
            }
            Some(_) => vec!["npm".into(), "start".into()],
            None => {
                let main = pkg
                    .get("main")
                    .and_then(|m| m.as_str())
                    .unwrap_or("index.js")
                    .to_string();
                vec!["node".into(), main]
            }
        };
        let cmd_json = serde_json::to_string(&start_cmd)?;

        let df = format!(
            "FROM node:22-alpine\n\
             WORKDIR /app\n\
             COPY package*.json ./\n\
             RUN {install}\n\
             COPY . .\n\
             {build_line}\
             CMD {cmd_json}\n",
            // Build tools are usually dev dependencies: install them, then drop them again.
            install = if has_build { "npm install --include=dev" } else { "npm install --omit=dev" },
            build_line = if has_build { "RUN npm run build && npm prune --omit=dev\n" } else { "" },
        );
        return Ok(Some(df));
    }

    if dir.join("Cargo.toml").is_file() {
        let name = detect::cargo_binary_name(dir)
            .context("Cargo.toml: could not determine [package] name")?;
        let df = format!(
            "FROM rust:1-alpine AS build\n\
             WORKDIR /src\n\
             COPY . .\n\
             RUN cargo build --release\n\n\
             FROM alpine:3.20\n\
             COPY --from=build /src/target/release/{name} /app\n\
             CMD [\"/app\"]\n",
        );
        return Ok(Some(df));
    }

    if dir.join("requirements.txt").is_file() {
        let entry = detect::python_entry(dir)?;
        let df = format!(
            "FROM python:3.12-slim\n\
             WORKDIR /app\n\
             COPY requirements.txt .\n\
             RUN pip install --no-cache-dir -r requirements.txt\n\
             COPY . .\n\
             CMD [\"python3\", \"{entry}\"]\n",
        );
        return Ok(Some(df));
    }

    if dir.join("pyproject.toml").is_file() {
        let entry = detect::python_entry(dir)?;
        let df = format!(
            "FROM python:3.12-slim\n\
             WORKDIR /app\n\
             COPY pyproject.toml .\n\
             COPY . .\n\
             RUN pip install --no-cache-dir .\n\
             CMD [\"python3\", \"{entry}\"]\n",
        );
        return Ok(Some(df));
    }

    if dir.join("index.html").is_file() {
        // The image fills in ${PORT} when it starts.
        let df = "FROM nginx:alpine\n\
                  COPY . /usr/share/nginx/html\n\
                  RUN mkdir -p /etc/nginx/templates && \
                  echo 'server { listen ${PORT}; root /usr/share/nginx/html; }' > /etc/nginx/templates/default.conf.template\n";
        return Ok(Some(df.to_string()));
    }

    bail!("docker driver: could not detect project type and no Dockerfile exists")
}

/// Build the image for a new release from the source in `dir`, streaming every
/// output line into the deployment logs.
pub async fn build(
    state: &AppState,
    dep: &Deployment,
    dir: &Path,
    timeout: Duration,
    cancel: &CancellationToken,
) -> Result<Ran> {
    let mut dockerfile = dockerfile_for(dir)?;
    let vars: Vec<(String, String)> = sqlx::query_as("SELECT key, value FROM env_vars WHERE env_id = ? ORDER BY key")
        .bind(&dep.env_id)
        .fetch_all(&state.db)
        .await?;
    if let Some(content) = &mut dockerfile {
        // The build sees only the arguments it declares.
        let args: String = vars.iter().map(|(name, _)| format!("ARG {name}\n")).collect();
        content.insert_str(content.find('\n').map_or(0, |end| end + 1), &args);
    }
    let tag = image_tag(&dep.id);
    let origin = if dockerfile.is_some() { "generated Dockerfile" } else { "Dockerfile from source" };
    logs::system(state, &dep.id, &format!("building image {tag} ({origin})")).await;

    let mut cmd = Command::new("docker");
    cmd.args(["build", "--progress=plain", "-t", &tag]);
    // Dropped (and deleted) when the build is over.
    let mut _scratch = None;
    if let Some(content) = &dockerfile {
        let scratch = Scratch::new()?;
        let file = scratch.0.join("Dockerfile");
        std::fs::write(&file, content)?;
        if !dir.join(".dockerignore").exists() {
            // What the image installs or compiles itself would only slow down the upload, and clash.
            std::fs::write(scratch.0.join("Dockerfile.dockerignore"), ".git\nnode_modules\ntarget\n.venv\n")?;
        }
        cmd.arg("-f").arg(file);
        _scratch = Some(scratch);
    }
    for (name, value) in &vars {
        // Without a value, docker takes it from its own environment: it doesn't show in the list of processes.
        cmd.args(["--build-arg", name]).env(name, value);
    }
    cmd.arg(dir).stdin(Stdio::null());
    Ok(process::run(state, &dep.id, cmd, timeout, cancel).await?)
}

/// Temporary directory, deleted on drop.
struct Scratch(std::path::PathBuf);

impl Scratch {
    fn new() -> std::io::Result<Self> {
        let dir = std::env::temp_dir().join(format!("stratos-build-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&dir)?;
        Ok(Self(dir))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// `docker run -d` with host-port mapping, env vars and no daemon restart
/// policy (the Stratos supervisor owns restarts). The app listens on the same port
/// number inside the container as outside. Returns the container id.
async fn run_container(
    state: &AppState,
    dep: &Deployment,
    tag: &str,
    port: u16,
    vars: &[(String, String)],
) -> Result<String> {
    let storage = state.cfg.storage_dir(&dep.env_id);
    super::release::create_private(&state.cfg.data_dir.join("storage")).await?;
    super::release::create_private(&storage).await?;
    // Nobody else gets past the directory above, and the container may use any user id.
    tokio::fs::set_permissions(&storage, std::fs::Permissions::from_mode(0o777)).await?;

    let mut cmd = Command::new("docker");
    cmd.args([
        "run",
        "-d",
        "--name",
        &container_name(&dep.id),
        "--restart",
        "no",
        "-p",
        &format!("127.0.0.1:{port}:{port}"),
        "-e",
        &format!("STRATOS_DEPLOYMENT_ID={}", dep.id),
        "-v",
        &format!("{}:/data", storage.display()),
        "-e",
        "DATA_DIR=/data",
        "--memory",
        &state.cfg.app_memory.to_string(),
        "--memory-swap", // the same: no swap on top
        &state.cfg.app_memory.to_string(),
    ]);
    for (k, v) in vars {
        cmd.args(["-e", &format!("{k}={v}")]);
    }
    // Last, so that a user's variable can't point the app at the wrong port.
    cmd.args(["-e", &format!("PORT={port}")]);
    cmd.arg(tag);

    let out = cmd.output().await?;
    if !out.status.success() {
        bail!("{}", String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// A running container, with its output captured into the deployment's log.
pub struct Container {
    name: String,
    pub id: String,
    /// `docker wait`: exits when the container does and prints its exit code
    waiter: Child,
    logs: Group,
}

impl Container {
    pub async fn launch(state: &AppState, dep: &Deployment, port: u16, vars: Vec<(String, String)>) -> Result<Self> {
        let name = container_name(&dep.id);
        remove_container(&name).await; // left over from a previous attempt

        let id = run_container(state, dep, &image_tag(release_id(dep)), port, &vars).await?;

        let mut follow = Command::new("docker");
        follow.args(["logs", "--follow", "--tail", "all", &id]).stdin(Stdio::null());
        let logs = Group::spawn(state, &dep.id, follow, ["stdout", "stderr"])?;
        let waiter = Command::new("docker")
            .args(["wait", &id])
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()?;
        Ok(Self { name, id, waiter, logs })
    }

    /// Wait for the container to exit. Cancel-safe.
    pub async fn wait(&mut self) -> i32 {
        let _ = self.waiter.wait().await;
        let mut code = String::new();
        if let Some(mut out) = self.waiter.stdout.take() {
            let _ = out.read_to_string(&mut code).await;
        }
        code.trim().parse().unwrap_or(-1)
    }

    /// After the container has exited: keep its last output, then remove it.
    pub async fn reap(mut self) {
        let _ = tokio::time::timeout(Duration::from_secs(2), self.logs.wait()).await;
        self.logs.reap().await;
        remove_container(&self.name).await;
    }

    pub async fn stop(self) {
        let grace = process::STOP_GRACE.as_secs().to_string();
        let _ = Command::new("docker").args(["stop", "-t", &grace, &self.name]).output().await;
        self.reap().await;
    }
}

/// Did the kernel kill the app for going over its memory limit?
pub async fn ran_out_of_memory(name: &str) -> bool {
    let inspect = Command::new("docker").args(["inspect", "-f", "{{.State.OOMKilled}}", name]).output().await;
    inspect.is_ok_and(|out| out.stdout.starts_with(b"true"))
}

/// Kill the app; the supervisor notices that the container has exited.
pub async fn kill_container(name: &str) {
    let _ = Command::new("docker").args(["kill", name]).output().await;
}

/// `docker rm -f` (idempotent; errors ignored).
pub async fn remove_container(name: &str) {
    let _ = Command::new("docker").args(["rm", "-f", name]).output().await;
}

pub async fn remove_image(release_id: &str) {
    let _ = Command::new("docker").args(["rmi", "-f", &image_tag(release_id)]).output().await;
}

pub async fn image_exists(dep: &Deployment) -> bool {
    Command::new("docker")
        .args(["image", "inspect", "-f", "ok", &image_tag(release_id(dep))])
        .output()
        .await
        .is_ok_and(|out| out.status.success())
}

/// CPU% and memory (MB) of every running container, from a single `docker stats` call.
/// Returns (container name, cpu, memory). Asking for ours by name would fail for all of
/// them whenever one has just exited.
pub async fn stats() -> Vec<(String, f64, f64)> {
    let out = Command::new("docker")
        .args(["stats", "--no-stream", "--format", "{{.Name}} {{.CPUPerc}} {{.MemUsage}}"])
        .output()
        .await;
    match out {
        Ok(out) => String::from_utf8_lossy(&out.stdout).lines().filter_map(parse_stats).collect(),
        Err(_) => Vec::new(),
    }
}

fn parse_stats(line: &str) -> Option<(String, f64, f64)> {
    let mut it = line.split_whitespace();
    let name = it.next()?.to_string();
    let cpu = it.next()?.trim_end_matches('%').parse::<f64>().ok()?;
    let mem = it.next()?;
    let (num, unit) = mem.split_at(mem.find(|c: char| c.is_alphabetic())?);
    // Docker reports "MiB"/"KiB"/"GiB" (binary) or kB/MB/GB (decimal).
    let factor = match unit.trim_end_matches('B') {
        "Ki" => 1024.0,
        "Mi" => 1024.0 * 1024.0,
        "Gi" => 1024.0 * 1024.0 * 1024.0,
        "k" | "K" => 1e3,
        "M" => 1e6,
        "G" => 1e9,
        _ => 1.0,
    };
    Some((name, cpu, num.parse::<f64>().ok()? * factor / (1024.0 * 1024.0)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_docker_stats() {
        let (name, cpu, mem) = parse_stats("stratos-1 12.50% 1.5GiB / 7.6GiB").unwrap();
        assert_eq!((name.as_str(), cpu, mem), ("stratos-1", 12.5, 1536.0));
        assert!(parse_stats("stratos-1 -- -- / --").is_none());
    }
}
