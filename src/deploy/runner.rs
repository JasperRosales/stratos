use crate::deploy::ports;
use crate::logs;
use crate::models::Deployment;
use crate::state::{AppState, ProcEntry};
use std::sync::atomic::Ordering;
use std::time::Duration;
use tokio::io::AsyncBufReadExt;
use tokio::process::{Child, Command};
use tokio_util::sync::CancellationToken;

/// Build timeout per deployment.
const BUILD_TIMEOUT: Duration = Duration::from_secs(600);
/// How long to wait for an app to start accepting TCP connections.
pub(crate) const START_TIMEOUT: Duration = Duration::from_secs(30);
/// Max automatic restarts before marking a deployment `crashed`.
const MAX_RESTARTS: u32 = 3;

pub async fn set_status(state: &AppState, id: &str, status: &str) {
    let q = match status {
        "running" => sqlx::query("UPDATE deployments SET status = ?, started_at = ? WHERE id = ?")
            .bind(status)
            .bind(chrono::Utc::now().to_rfc3339())
            .bind(id),
        _ => sqlx::query("UPDATE deployments SET status = ? WHERE id = ?").bind(status).bind(id),
    };
    if let Err(e) = q.execute(&state.db).await {
        tracing::error!(error = %e, deployment = id, "failed to set status");
    }
}

async fn set_pid(state: &AppState, id: &str, pid: i64) {
    let _ = sqlx::query("UPDATE deployments SET pid = ? WHERE id = ?")
        .bind(pid)
        .bind(id)
        .execute(&state.db)
        .await;
}

pub(crate) async fn load_env_vars(state: &AppState, env_id: &str) -> Vec<(String, String)> {
    sqlx::query_as::<_, (String, String)>("SELECT key, value FROM env_vars WHERE env_id = ?")
        .bind(env_id)
        .fetch_all(&state.db)
        .await
        .unwrap_or_default()
}

/// Run the build command, streaming every line into the deployment's logs.
/// Returns Ok(true) on exit code 0, Ok(false) on failure.
async fn run_build(state: &AppState, dep: &Deployment, build_cmd: &str, token: &CancellationToken) -> anyhow::Result<bool> {
    logs::system(state, &dep.id, &format!("building: {build_cmd}")).await;

    let mut child = Command::new("bash")
        .arg("-c")
        .arg(build_cmd)
        .current_dir(&dep.source_dir)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;

    let stdout = child.stdout.take().expect("piped stdout");
    let stderr = child.stderr.take().expect("piped stderr");
    let dep_id = dep.id.clone();
    let s1 = tokio::spawn(stream_lines(state.clone(), dep_id.clone(), "build", stdout));
    let s2 = tokio::spawn(stream_lines(state.clone(), dep_id, "build", stderr));

    let status = tokio::select! {
        st = child.wait() => st?,
        _ = token.cancelled() => {
            let _ = child.start_kill();
            anyhow::bail!("build cancelled");
        }
        _ = tokio::time::sleep(BUILD_TIMEOUT) => {
            let _ = child.start_kill();
            logs::system(state, &dep.id, "build timed out after 10m").await;
            return Ok(false);
        }
    };

    let _ = s1.await;
    let _ = s2.await;

    let ok = status.success();
    if ok {
        logs::system(state, &dep.id, "build succeeded").await;
    } else {
        logs::system(state, &dep.id, &format!("build failed with exit code {:?}", status.code())).await;
    }
    Ok(ok)
}

/// Spawn the app process and stream its stdout/stderr into the logs.
async fn spawn_app(
    state: &AppState,
    dep: &Deployment,
    port: u16,
) -> anyhow::Result<Child> {
    // Substitute {PORT} placeholders and export PORT for every app.
    let cmd = dep.start_command.clone().unwrap_or_default().replace("{PORT}", &port.to_string());
    let vars = load_env_vars(state, &dep.env_id).await;

    logs::system(state, &dep.id, &format!("starting: {cmd} (port {port})")).await;

    let mut command = Command::new("bash");
    command
        .arg("-c")
        .arg(&cmd)
        .current_dir(&dep.source_dir)
        .env("PORT", port.to_string())
        .env("STRATOS_DEPLOYMENT_ID", &dep.id)
        .env("STRATOS_ENV", &dep.env_id)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    // Own process group: lets us tear down the whole tree (npm → node, venv…).
    command.process_group(0);
    for (k, v) in vars {
        command.env(k, v);
    }

    let mut child = command.spawn()?;
    let pid = child.id().unwrap_or(0);

    let stdout = child.stdout.take().expect("piped stdout");
    let stderr = child.stderr.take().expect("piped stderr");
    let dep_id = dep.id.clone();
    tokio::spawn(stream_lines(state.clone(), dep_id.clone(), "stdout", stdout));
    tokio::spawn(stream_lines(state.clone(), dep_id, "stderr", stderr));

    set_pid(state, &dep.id, pid as i64).await;
    Ok(child)
}

pub(crate) async fn stream_lines(state: AppState, dep_id: String, stream: &str, reader: impl tokio::io::AsyncRead + Unpin + Send + 'static) {
    let mut lines = tokio::io::BufReader::new(reader).lines();
    let stream = stream.to_string();
    while let Ok(Some(line)) = lines.next_line().await {
        if line.len() > 8000 {
            continue; // sanity cap
        }
        logs::append(&state, &dep_id, &stream, &line).await;
    }
}

async fn wait_port(port: u16, timeout: Duration, token: &CancellationToken) -> bool {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        if token.is_cancelled() {
            return false;
        }
        if tokio::net::TcpStream::connect(("127.0.0.1", port)).await.is_ok() {
            return true;
        }
        if tokio::time::Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
}

/// Signal the whole process group of `pid` (children were spawned with
/// `process_group(0)`, so the child is its own group leader). Also signals
/// the pid directly in case the group has already dissolved.
fn kill_group(pid: u32, sig: i32) {
    unsafe {
        libc::kill(-(pid as i32), sig);
        libc::kill(pid as i32, sig);
    }
}

async fn supervise(state: AppState, dep: Deployment, port: u16, token: CancellationToken) {
    logs::system(&state, &dep.id, &format!("deployment active on http://127.0.0.1:{port}")).await;
    let mut restarts: u32 = 0;

    loop {
        set_status(&state, &dep.id, "starting").await;

        let mut child = match spawn_app(&state, &dep, port).await {
            Ok(c) => c,
            Err(e) => {
                logs::system(&state, &dep.id, &format!("failed to spawn: {e}")).await;
                set_status(&state, &dep.id, "failed").await;
                state.procs.remove(&dep.id);
                return;
            }
        };
        let pid = child.id().unwrap_or(0);
        if let Some(entry) = state.procs.get(&dep.id) {
            entry.pid.store(pid, Ordering::Relaxed);
        }

        // Phase 1: wait for the app to accept connections (or die early).
        let mut alive = true;
        let up = tokio::select! {
            up = wait_port(port, START_TIMEOUT, &token) => up,
            st = child.wait() => {
                alive = false;
                let _ = st;
                false
            }
        };

        if !token.is_cancelled() && alive && up {
            set_status(&state, &dep.id, "running").await;
            logs::system(&state, &dep.id, &format!("service is up on port {port}")).await;
        } else if alive && !up {
            // Never opened its port — treat as failed start.
            logs::system(&state, &dep.id, &format!("service did not open port {port} within {}s", START_TIMEOUT.as_secs())).await;
            let _ = child.start_kill();
            let _ = child.wait().await;
            set_status(&state, &dep.id, "failed").await;
            state.procs.remove(&dep.id);
            return;
        }

        // Phase 2: run until exit, cancellation (stop), or crash.
        let exit = tokio::select! {
            _ = token.cancelled() => {
                // Graceful stop: SIGTERM to the whole group, then SIGKILL after a grace period.
                kill_group(pid, libc::SIGTERM);
                logs::system(&state, &dep.id, "stop requested (SIGTERM to process group)").await;
                match tokio::time::timeout(Duration::from_secs(5), child.wait()).await {
                    Ok(_) => {}
                    Err(_) => {
                        kill_group(pid, libc::SIGKILL);
                        let _ = child.start_kill();
                        let _ = child.wait().await;
                    }
                }
                set_status(&state, &dep.id, "stopped").await;
                logs::system(&state, &dep.id, "deployment stopped").await;
                state.procs.remove(&dep.id);
                return;
            }
            st = child.wait(), if alive => st,
        };

        // alive == false means the child already exited during phase 1.
        let code = if alive { exit.ok().and_then(|s| s.code()) } else { None };
        let code = code.unwrap_or(-1);

        // Stop race: SIGTERM may have killed the child before select! picked
        // the cancellation branch. A cancelled token always means "stopped".
        if token.is_cancelled() {
            kill_group(pid, libc::SIGKILL); // reap group members (node under npm, …)
            set_status(&state, &dep.id, "stopped").await;
            logs::system(&state, &dep.id, "deployment stopped").await;
            state.procs.remove(&dep.id);
            return;
        }

        // Unexpected exit: reap the whole process group so no grandchildren
        // (node under npm, workers, …) survive holding the port.
        kill_group(pid, libc::SIGKILL);

        if code == 0 {
            set_status(&state, &dep.id, "stopped").await;
            logs::system(&state, &dep.id, "process exited cleanly").await;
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
            set_status(&state, &dep.id, "crashed").await;
            logs::system(&state, &dep.id, &format!("process keeps crashing (exit {code}); giving up after {MAX_RESTARTS} restarts")).await;
            state.procs.remove(&dep.id);
            return;
        }

        let backoff = Duration::from_secs(2u64.pow(restarts.min(4)));
        logs::system(&state, &dep.id, &format!("process exited with code {code}; restarting in {backoff:?} (attempt {restarts}/{MAX_RESTARTS})")).await;
        set_status(&state, &dep.id, "starting").await;
        tokio::select! {
            _ = tokio::time::sleep(backoff) => {}
            _ = token.cancelled() => {
                set_status(&state, &dep.id, "stopped").await;
                state.procs.remove(&dep.id);
                return;
            }
        }
    }
}

/// Full pipeline for one deployment: build (if any) then run/supervise.
/// Runs as the background task kicked off by the deploy API call. The
/// cancellation token is registered *before* building, so a stop request
/// during a long build cancels it too.
pub fn kick_off(state: AppState, mut dep: Deployment, build_cmd: Option<String>) {
    tokio::spawn(async move {
        let port = match dep.port {
            Some(p) => p as u16,
            None => match ports::allocate(&state).await {
                Ok(p) => p,
                Err(e) => {
                    logs::system(&state, &dep.id, &format!("port allocation failed: {e}")).await;
                    set_status(&state, &dep.id, "failed").await;
                    return;
                }
            },
        };
        // Persist the port: health checks, metrics display and the public URL read it from the DB.
        dep.port = Some(port as i64);
        let _ = sqlx::query("UPDATE deployments SET port = ? WHERE id = ?")
            .bind(port as i64)
            .bind(&dep.id)
            .execute(&state.db)
            .await;

        let token = CancellationToken::new();
        let container = (dep.driver == "docker").then(|| super::docker::container_name(&dep));
        let entry = ProcEntry::new(token.clone(), port, container);
        entry.pid.store(dep.pid.unwrap_or(0) as u32, Ordering::Relaxed);
        state.procs.insert(dep.id.clone(), entry);

        if dep.driver == "docker" {
            // Docker driver: the "build" step is `docker build` (Dockerfile
            // generated from the detected stack unless the source has one),
            // then the container is supervised like a process.
            match super::docker::build_phase(&state, &dep).await {
                Ok(()) => {}
                Err(_) if token.is_cancelled() => {
                    set_status(&state, &dep.id, "stopped").await;
                    logs::system(&state, &dep.id, "deployment cancelled during image build").await;
                    state.procs.remove(&dep.id);
                    return;
                }
                Err(e) => {
                    logs::system(&state, &dep.id, &format!("image build failed: {e}")).await;
                    set_status(&state, &dep.id, "failed").await;
                    state.procs.remove(&dep.id);
                    return;
                }
            }
            super::docker::supervise_docker(state, dep, port, token).await;
            return;
        }

        if let Some(build_cmd) = &build_cmd {
            set_status(&state, &dep.id, "building").await;
            match run_build(&state, &dep, build_cmd, &token).await {
                Ok(true) => {}
                Ok(false) => {
                    set_status(&state, &dep.id, "failed").await;
                    state.procs.remove(&dep.id);
                    return;
                }
                Err(_) => {
                    // Cancelled (stop requested during build).
                    set_status(&state, &dep.id, "stopped").await;
                    logs::system(&state, &dep.id, "deployment cancelled during build").await;
                    state.procs.remove(&dep.id);
                    return;
                }
            }
        } else {
            logs::system(&state, &dep.id, "no build step (detected or provided)").await;
        }

        supervise(state, dep, port, token).await;
    });
}
