//! Docker deployment driver: generates a Dockerfile from the detected stack,
//! builds the image (streamed into deployment logs), runs a container mapped
//! to the allocated host port, and supervises it with the same lifecycle
//! semantics as the process driver (restart with backoff, graceful stop,
//! health checks).

use crate::deploy::detect;
use crate::deploy::runner::{self, START_TIMEOUT};
use crate::logs;
use crate::models::Deployment;
use crate::state::AppState;
use anyhow::{bail, Context, Result};
use std::path::Path;
use std::time::{Duration, Instant};
use tokio::io::AsyncWriteExt;
use tokio::process::Command;
use tokio_util::sync::CancellationToken;

const MAX_RESTARTS: u32 = 3;

pub fn image_tag(dep: &Deployment) -> String {
    format!("stratos-local:{}", &dep.id[..8])
}

pub fn container_name(dep: &Deployment) -> String {
    format!("stratos-{}", dep.id)
}

/// Generate a Dockerfile for the detected stack, unless the source already
/// has one (then None → use the existing file). Returns (dockerfile, is_nginx).
pub fn dockerfile_for(dir: &Path) -> Result<(Option<String>, bool)> {
    if dir.join("Dockerfile").is_file() {
        return Ok((None, false));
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
                s.trim().split_whitespace().map(str::to_string).collect()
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
             RUN npm install --omit=dev\n\
             COPY . .\n\
             {build_line}\n\
             CMD {cmd_json}\n",
            build_line = if has_build { "RUN npm run build" } else { "" },
        );
        return Ok((Some(df), false));
    }

    if dir.join("Cargo.toml").is_file() {
        let name = detect::cargo_package_name(dir)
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
        return Ok((Some(df), false));
    }

    if dir.join("requirements.txt").is_file() {
        let entry = detect::python_entry(dir)
            .context("python project: no app.py/main.py/server.py/run.py entrypoint found")?;
        let df = format!(
            "FROM python:3.12-slim\n\
             WORKDIR /app\n\
             COPY requirements.txt .\n\
             RUN pip install --no-cache-dir -r requirements.txt\n\
             COPY . .\n\
             CMD [\"python3\", \"{entry}\"]\n",
        );
        return Ok((Some(df), false));
    }

    if dir.join("pyproject.toml").is_file() {
        let entry = detect::python_entry(dir)
            .context("python project: no app.py/main.py/server.py/run.py entrypoint found")?;
        let df = format!(
            "FROM python:3.12-slim\n\
             WORKDIR /app\n\
             COPY pyproject.toml .\n\
             COPY . .\n\
             RUN pip install --no-cache-dir .\n\
             CMD [\"python3\", \"{entry}\"]\n",
        );
        return Ok((Some(df), false));
    }

    if dir.join("index.html").is_file() {
        let df = "FROM nginx:alpine\nCOPY . /usr/share/nginx/html\n".to_string();
        return Ok((Some(df), true));
    }

    bail!("docker driver: could not detect project type and no Dockerfile exists")
}

/// Which container port the app listens on, and whether to inject PORT.
/// Generated nginx (static) images listen on 80; everything else gets PORT.
fn container_port(dep: &Deployment, host_port: u16) -> (u16, bool) {
    let dir = Path::new(&dep.source_dir);
    let app_port_style = dir.join("Dockerfile").is_file()
        || dir.join("package.json").is_file()
        || dir.join("Cargo.toml").is_file()
        || dir.join("requirements.txt").is_file()
        || dir.join("pyproject.toml").is_file();
    if app_port_style {
        // The container listens on the same port number as the host mapping,
        // so the TCP health checker works unchanged.
        (host_port, true)
    } else {
        (80, false)
    }
}

/// `docker build` with every output line streamed into the deployment logs.
/// Pass `dockerfile = Some(content)` to build from stdin (-f -).
async fn build_image(
    state: &AppState,
    dep: &Deployment,
    dir: &str,
    tag: &str,
    dockerfile: Option<&str>,
) -> Result<()> {
    let mut cmd = Command::new("docker");
    cmd.args(["build", "--progress=plain", "-t", tag]);
    if dockerfile.is_some() {
        cmd.args(["-f", "-"]);
    }
    cmd.arg(dir)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .stdin(if dockerfile.is_some() {
            std::process::Stdio::piped()
        } else {
            std::process::Stdio::null()
        })
        .kill_on_drop(true);
    let mut child = cmd.spawn()?;

    if let Some(df) = dockerfile {
        if let Some(mut stdin) = child.stdin.take() {
            stdin.write_all(df.as_bytes()).await.ok();
            stdin.shutdown().await.ok();
        }
    }

    let stdout = child.stdout.take().expect("piped stdout");
    let stderr = child.stderr.take().expect("piped stderr");
    let dep_id = dep.id.clone();
    let s1 = tokio::spawn(runner::stream_lines(
        state.clone(),
        dep_id.clone(),
        "build",
        stdout,
    ));
    let s2 = tokio::spawn(runner::stream_lines(state.clone(), dep_id, "build", stderr));

    let status = child.wait().await?;
    let _ = s1.await;
    let _ = s2.await;

    if !status.success() {
        bail!("docker build failed with exit code {:?}", status.code());
    }
    Ok(())
}

/// `docker run -d` with host-port mapping, env vars and no daemon restart
/// policy (the Stratos supervisor owns restarts).
async fn run_container(
    dep: &Deployment,
    tag: &str,
    host_port: u16,
    cport: u16,
    inject_port: bool,
    vars: &[(String, String)],
) -> Result<String> {
    let mut cmd = Command::new("docker");
    cmd.args([
        "run",
        "-d",
        "--name",
        &container_name(dep),
        "--restart",
        "no",
        "-p",
        &format!("127.0.0.1:{host_port}:{cport}"),
        "-e",
        &format!("STRATOS_DEPLOYMENT_ID={}", dep.id),
    ]);
    if inject_port {
        cmd.args(["-e", &format!("PORT={cport}")]);
    }
    for (k, v) in vars {
        cmd.args(["-e", &format!("{k}={v}")]);
    }
    cmd.arg(tag);

    let out = cmd.output().await?;
    if !out.status.success() {
        bail!("docker run failed: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

enum Inspect {
    Running,
    Exited(i32),
    Gone,
}

async fn inspect_state(cid: &str) -> Inspect {
    let out = Command::new("docker")
        .args(["inspect", "-f", "{{.State.Running}} {{.State.ExitCode}}", cid])
        .output()
        .await;
    match out {
        Ok(o) if o.status.success() => {
            let s = String::from_utf8_lossy(&o.stdout);
            let mut it = s.split_whitespace();
            let running = it.next().map(|v| v == "true").unwrap_or(false);
            let code = it.next().and_then(|v| v.parse::<i32>().ok()).unwrap_or(-1);
            if running { Inspect::Running } else { Inspect::Exited(code) }
        }
        _ => Inspect::Gone,
    }
}

/// `docker stop` + `docker rm -f` (idempotent; errors ignored).
async fn remove_container(name: &str) {
    let _ = Command::new("docker")
        .args(["stop", "-t", "5", name])
        .output()
        .await;
    let _ = Command::new("docker").args(["rm", "-f", name]).output().await;
}

/// Follow container logs into the log pipeline until the container exits.
async fn follow_logs(state: AppState, dep_id: String, name: String) {
    let mut child = match Command::new("docker")
        .args(["logs", "--follow", "--tail", "all", &name])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
    {
        Ok(c) => c,
        Err(_) => return,
    };
    let stdout = child.stdout.take().expect("piped stdout");
    let stderr = child.stderr.take().expect("piped stderr");
    let s1 = tokio::spawn(runner::stream_lines(state.clone(), dep_id.clone(), "stdout", stdout));
    let s2 = tokio::spawn(runner::stream_lines(state, dep_id, "stderr", stderr));
    let _ = child.wait().await;
    let _ = s1.await;
    let _ = s2.await;
}

/// One CPU% + memory-MB sample from `docker stats --no-stream`.
pub async fn container_stats(dep: &Deployment) -> Option<(f64, f64)> {
    let out = Command::new("docker")
        .args([
            "stats",
            "--no-stream",
            "--format",
            "{{.CPUPerc}} {{.MemUsage}}",
            &container_name(dep),
        ])
        .output()
        .await
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8_lossy(&out.stdout);
    let mut it = s.split_whitespace();
    let cpu = it.next()?.trim_end_matches('%').parse::<f64>().ok()?;
    let mem_tok = it.next()?;
    let (num, unit) = mem_tok.split_at(mem_tok.find(|c: char| c.is_alphabetic())?);
    let num: f64 = num.parse().ok()?;
    // Docker reports "MiB"/"KiB"/"GiB" (binary) or kB/MB/GB (decimal).
    let unit = unit.trim_end_matches('B').trim_end_matches('b');
    let factor = match unit {
        "Ki" => 1024.0,
        "Mi" => 1024.0 * 1024.0,
        "Gi" => 1024.0 * 1024.0 * 1024.0,
        "k" | "K" => 1e3,
        "M" => 1e6,
        "G" => 1e9,
        _ => 1.0,
    };
    Some((cpu, num * factor / (1024.0 * 1024.0)))
}

/// Force-remove the container and its image (used by the delete path).
pub async fn force_remove(dep: &Deployment) {
    remove_container_only(dep).await;
    let _ = Command::new("docker")
        .args(["rmi", "-f", &image_tag(dep)])
        .output()
        .await;
}

/// Remove just the container (keep the image; used by reconcile/restart paths).
pub async fn remove_container_only(dep: &Deployment) {
    remove_container(&container_name(dep)).await;
}

/// Full docker-mode supervision: run → wait up → poll exit → restart.
pub async fn supervise_docker(state: AppState, dep: Deployment, host_port: u16, token: CancellationToken) {
    logs::system(
        &state,
        &dep.id,
        &format!("container deployment active on http://127.0.0.1:{host_port}"),
    )
    .await;
    let mut restarts: u32 = 0;

    loop {
        runner::set_status(&state, &dep.id, "starting").await;

        let (cport, inject_port) = container_port(&dep, host_port);
        let vars = runner::load_env_vars(&state, &dep.env_id).await;
        let name = container_name(&dep);

        // Clean any leftover container from a previous attempt.
        remove_container(&name).await;

        let cid = match run_container(&dep, &image_tag(&dep), host_port, cport, inject_port, &vars).await {
            Ok(c) => c,
            Err(e) => {
                logs::system(&state, &dep.id, &format!("docker run failed: {e}")).await;
                runner::set_status(&state, &dep.id, "failed").await;
                state.procs.remove(&dep.id);
                return;
            }
        };
        sqlx::query("UPDATE deployments SET container_id = ?, pid = NULL WHERE id = ?")
            .bind(&cid)
            .bind(&dep.id)
            .execute(&state.db)
            .await
            .ok();

        let log_task = tokio::spawn(follow_logs(state.clone(), dep.id.clone(), name.clone()));

        // Poll: wait for the port, detect exit, or cancellation.
        let deadline = Instant::now() + START_TIMEOUT;
        let mut up = false;
        let exit: Option<i32> = loop {
            if token.is_cancelled() {
                break None;
            }
            match inspect_state(&cid).await {
                Inspect::Running => {}
                Inspect::Exited(code) => break Some(code),
                Inspect::Gone => break Some(-1),
            }
            if !up && tokio::net::TcpStream::connect(("127.0.0.1", host_port)).await.is_ok() {
                up = true;
                runner::set_status(&state, &dep.id, "running").await;
                logs::system(&state, &dep.id, &format!("service is up on port {host_port}")).await;
            }
            if !up && Instant::now() > deadline {
                logs::system(
                    &state,
                    &dep.id,
                    &format!("service did not open port {host_port} within {}s", START_TIMEOUT.as_secs()),
                )
                .await;
                remove_container(&name).await;
                runner::set_status(&state, &dep.id, "failed").await;
                log_task.abort();
                state.procs.remove(&dep.id);
                return;
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        };

        log_task.abort();

        // Cancellation always means "stopped" (covers the stop race too).
        if token.is_cancelled() {
            remove_container(&name).await;
            runner::set_status(&state, &dep.id, "stopped").await;
            logs::system(&state, &dep.id, "deployment stopped").await;
            state.procs.remove(&dep.id);
            return;
        }

        let code = exit.unwrap_or(-1);
        remove_container(&name).await; // free the name before any re-run

        if code == 0 {
            runner::set_status(&state, &dep.id, "stopped").await;
            logs::system(&state, &dep.id, "container exited cleanly").await;
            state.procs.remove(&dep.id);
            return;
        }

        restarts += 1;
        sqlx::query("UPDATE deployments SET restarts = ? WHERE id = ?")
            .bind(restarts as i64)
            .bind(&dep.id)
            .execute(&state.db)
            .await
            .ok();

        if restarts > MAX_RESTARTS {
            runner::set_status(&state, &dep.id, "crashed").await;
            logs::system(
                &state,
                &dep.id,
                &format!("container keeps crashing (exit {code}); giving up after {MAX_RESTARTS} restarts"),
            )
            .await;
            state.procs.remove(&dep.id);
            return;
        }

        let backoff = Duration::from_secs(2u64.pow(restarts.min(4)));
        logs::system(
            &state,
            &dep.id,
            &format!("container exited with code {code}; restarting in {backoff:?} (attempt {restarts}/{MAX_RESTARTS})"),
        )
        .await;
        runner::set_status(&state, &dep.id, "starting").await;
        tokio::select! {
            _ = tokio::time::sleep(backoff) => {}
            _ = token.cancelled() => {
                runner::set_status(&state, &dep.id, "stopped").await;
                state.procs.remove(&dep.id);
                return;
            }
        }
    }
}

/// Build phase for docker deployments (runs inside kick_off's task).
pub async fn build_phase(state: &AppState, dep: &Deployment) -> Result<()> {
    runner::set_status(state, &dep.id, "building").await;
    let (dockerfile, is_nginx) = dockerfile_for(Path::new(&dep.source_dir))?;
    let tag = image_tag(dep);
    match &dockerfile {
        Some(_df) => {
            logs::system(
                state,
                &dep.id,
                &format!(
                    "building image {tag} (generated {} Dockerfile)",
                    if is_nginx { "nginx" } else { "multi-stage" }
                ),
            )
            .await;
        }
        None => logs::system(state, &dep.id, &format!("building image {tag} (Dockerfile from source)")).await,
    }
    build_image(state, dep, &dep.source_dir, &tag, dockerfile.as_deref()).await
}
