//! Deployment engine. Each deployment is one task that builds a release, starts
//! it, waits until it accepts connections, switches the environment's traffic
//! to it, and then supervises it until it is stopped, replaced or gives up.

use crate::deploy::docker::{self, Container};
use crate::deploy::process::{self, Group, Phase, Ran};
use crate::deploy::{detect, git, ports, release};
use crate::events::Event;
use crate::gateway::Route;
use crate::logs;
use crate::models::{Deployment, LIVE};
use crate::state::{AppState, ProcEntry};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};
use tokio::sync::SemaphorePermit;

/// Limit for each git command that fetches a deployment's source.
const FETCH_TIMEOUT: Duration = Duration::from_secs(300);
/// Build timeout per deployment.
const BUILD_TIMEOUT: Duration = Duration::from_secs(600);
/// How long to wait for an app to start accepting TCP connections.
const START_TIMEOUT: Duration = Duration::from_secs(30);
/// Automatic restarts in a row before marking a deployment `crashed`.
const MAX_RESTARTS: u32 = 3;
/// Up for this long means it recovered: the next crash starts a new series of restarts.
const STABLE_AFTER: Duration = Duration::from_secs(60);
/// How long a replaced deployment may keep finishing the requests it already has.
const DRAIN_TIMEOUT: Duration = Duration::from_secs(10);
/// Upper bound on a whole teardown, before `stop` stops waiting for it.
const STOP_TIMEOUT: Duration = Duration::from_secs(20);

/// What package managers keep of every download. It is several times the size of a
/// release, and the next build is no faster for it.
const DROP_DOWNLOADS: &str = "cd && rm -rf .npm/_cacache .cache/yarn .cache/pnpm .local/share/pnpm/store";

/// How a deployment ended.
enum End {
    /// Asked to stop, or exited by itself with code 0
    Stopped(&'static str),
    Failed(String),
    Crashed(String),
}

/// Start (or resume) a deployment whose row is already in the database. It is
/// registered before this returns, so it can be stopped from then on.
pub fn launch(state: &AppState, dep: Deployment, app: &str, env: &str) {
    let container = (dep.driver == "docker").then(|| docker::container_name(&dep.id));
    let entry = ProcEntry::new(&dep.env_id, container);
    state.procs.insert(dep.id.clone(), entry.clone());
    let mut run = Run { state: state.clone(), dep, app: app.to_string(), env: env.to_string(), entry };

    tokio::spawn(async move {
        let end = run.pipeline().await;
        let Run { state, dep, entry, .. } = run;

        state.gateway.withdraw(&dep.id);
        entry.pid.store(0, Ordering::Relaxed);
        let (status, message) = match end {
            End::Stopped(why) => ("stopped", why.to_string()),
            End::Failed(why) => ("failed", why),
            End::Crashed(why) => ("crashed", why),
        };
        logs::system(&state, &dep.id, &message).await;
        if status != "stopped" && !entry.is_serving() && state.gateway.serving(&dep.env_id).is_some() {
            logs::system(&state, &dep.id, "the previous deployment is unaffected and keeps serving").await;
        }
        set_status(&state, &dep.id, status).await;
        state.procs.remove(&dep.id);
        entry.done.cancel();
    });
}

/// Stop a live deployment and wait for its teardown (SIGTERM → SIGKILL).
/// Returns false if it wasn't live.
pub async fn stop(state: &AppState, deployment_id: &str) -> bool {
    // Clone out of the map: holding its guard while waiting would block the teardown.
    let Some(entry) = state.procs.get(deployment_id).map(|e| e.clone()) else {
        return false;
    };
    entry.token.cancel();
    if tokio::time::timeout(STOP_TIMEOUT, entry.done.cancelled()).await.is_err() {
        tracing::error!(deployment = deployment_id, "teardown is stuck; killing the app");
        match &entry.container {
            Some(name) => docker::remove_container(name).await,
            None => process::signal_group(entry.pid.load(Ordering::Relaxed), libc::SIGKILL),
        }
    }
    true
}

/// Stop everything, in parallel.
pub async fn stop_all(state: &AppState) {
    let ids: Vec<String> = state.procs.iter().map(|e| e.key().clone()).collect();
    futures::future::join_all(ids.iter().map(|id| stop(state, id))).await;
}

/// A newer deployment has been accepted: abandon the ones that haven't started
/// serving yet. The one that is serving stays until the new one is ready.
/// Call with `state.admission` held.
pub async fn supersede_pending(state: &AppState, env_id: &str, new_id: &str) {
    for (id, entry) in others(state, env_id, new_id) {
        if !entry.is_serving() && !entry.token.is_cancelled() {
            logs::system(state, &id, "superseded by a newer deployment").await;
            entry.token.cancel();
        }
    }
}

fn others(state: &AppState, env_id: &str, id: &str) -> Vec<(String, Arc<ProcEntry>)> {
    state
        .procs
        .iter()
        .filter(|e| e.env_id == env_id && e.key() != id)
        .map(|e| (e.key().clone(), e.value().clone()))
        .collect()
}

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
    let _ = state.events.send(Event::Deployment { id: id.to_string(), status: status.to_string() });
}

/// Kill an app that is up but no good. Its supervisor sees it exit, and starts it again.
pub async fn restart(state: &AppState, id: &str, entry: &ProcEntry, why: &str) {
    logs::system(state, id, &format!("{why}; restarting it")).await;
    match &entry.container {
        Some(name) => docker::kill_container(name).await,
        None => process::signal_group(entry.pid.load(Ordering::Relaxed), libc::SIGKILL),
    }
}

/// Does the app accept connections on `port`?
///
/// Docker's port proxy accepts connections before the app in the container
/// listens and then hangs up, so for containers the connection has to stay open.
pub async fn accepts_connections(port: u16, container: bool) -> bool {
    let connect = tokio::net::TcpStream::connect(("127.0.0.1", port));
    let Ok(Ok(stream)) = tokio::time::timeout(Duration::from_secs(2), connect).await else {
        return false;
    };
    if !container {
        return true;
    }
    let mut byte = [0u8; 1];
    match tokio::time::timeout(Duration::from_millis(150), stream.peek(&mut byte)).await {
        Err(_still_open) => true,
        Ok(read) => read.is_ok_and(|n| n > 0), // it spoke first; 0 is a hang-up
    }
}

async fn wait_until_ready(port: u16, container: bool) {
    let mut pause = Duration::from_millis(10);
    while !accepts_connections(port, container).await {
        tokio::time::sleep(pause).await;
        pause = (pause * 2).min(Duration::from_millis(200));
    }
}

/// The app, under whichever driver runs it.
#[allow(clippy::large_enum_variant)] // there is only one per deployment
enum Instance {
    Process(Group),
    Container(Container),
}

impl Instance {
    async fn wait(&mut self) -> i32 {
        match self {
            Instance::Process(p) => p.wait().await,
            Instance::Container(c) => c.wait().await,
        }
    }
    async fn reap(self) {
        match self {
            Instance::Process(p) => p.reap().await,
            Instance::Container(c) => c.reap().await,
        }
    }
    async fn stop(self) {
        match self {
            Instance::Process(p) => p.stop().await,
            Instance::Container(c) => c.stop().await,
        }
    }
}

/// Everything one deployment's task works with.
struct Run {
    state: AppState,
    dep: Deployment,
    app: String,
    env: String,
    entry: Arc<ProcEntry>,
}

impl Run {
    async fn log(&self, message: &str) {
        logs::system(&self.state, &self.dep.id, message).await;
    }

    async fn status(&self, status: &str) {
        set_status(&self.state, &self.dep.id, status).await;
    }

    async fn pipeline(&mut self) -> End {
        if release::exists(&self.dep).await {
            self.log("release is already built; skipping the build").await;
        } else {
            self.status("building").await;
            if let Err(end) = self.build().await {
                release::discard(&self.state, &self.dep.id, &self.dep.driver).await;
                return end;
            }
        }

        // Held until this deployment is over.
        let lease = match ports::lease(&self.state) {
            Ok(lease) => lease,
            Err(e) => return End::Failed(format!("port allocation failed: {e}")),
        };
        // Persist the port: the health checks and the API read it from the database.
        self.dep.port = Some(lease.port as i64);
        let _ = sqlx::query("UPDATE deployments SET port = ? WHERE id = ?")
            .bind(self.dep.port)
            .bind(&self.dep.id)
            .execute(&self.state.db)
            .await;

        self.supervise(lease.port).await
    }

    /// Produce this deployment's release and record it.
    async fn build(&mut self) -> Result<(), End> {
        if self.dep.is_from_folder() {
            let why = "this was deployed from a folder, which Stratos no longer does; deploy it again from a git link";
            return Err(End::Failed(why.into()));
        }
        let root = release::create(&self.state, &self.dep.id)
            .await
            .map_err(|e| End::Failed(format!("could not create the release: {e}")))?;
        self.fetch(&root).await?;
        let (dir, kind) = self.detect(&root).await?;
        if self.dep.driver == "docker" {
            let turn = self.turn_to_build().await?;
            let ran = docker::build(&self.state, &self.dep, &dir, BUILD_TIMEOUT, &self.entry.token).await;
            drop(turn);
            self.check_build(ran).await?;
            release::remove_dir(&self.state, &self.dep.id).await; // the image has it all
        } else {
            self.run_build(&dir, &kind).await?;
            // Kept until now for builds that ask git for the version. An app may serve its whole directory.
            let _ = tokio::fs::remove_dir_all(root.join(".git")).await;
            self.dep.release_dir = Some(dir.to_string_lossy().into_owned());
            let size = release::megabytes(release::size(root).await);
            let left = release::free_space(&self.state.cfg.data_dir).map(release::megabytes).unwrap_or_default();
            self.log(&format!("the release takes {size} of disk space; {left} left")).await;
        }

        self.dep.built = true;
        self.dep.release_id = Some(self.dep.id.clone());
        sqlx::query("UPDATE deployments SET built = 1, release_id = id, release_dir = ? WHERE id = ?")
            .bind(&self.dep.release_dir)
            .bind(&self.dep.id)
            .execute(&self.state.db)
            .await
            .map_err(|e| End::Failed(format!("could not record the release: {e}")))?;
        Ok(())
    }

    /// Check the source out into `root`. A relaunch gets the commit it ran before,
    /// a new deployment the newest one of its branch.
    async fn fetch(&mut self, root: &Path) -> Result<(), End> {
        let repo = self.dep.repo.clone();
        let wanted = self.dep.commit_sha.clone().or_else(|| self.dep.branch.clone());
        let what = match &wanted {
            Some(name) => format!("{repo} at {name}"),
            None => repo.clone(),
        };
        self.log(&format!("fetching {what}")).await;
        let started = Instant::now();
        // Not `git clone`, which can't get a single commit by its id.
        let refused = format!("could not fetch {what}: check the link and the branch, and that the repository is public");
        self.git(root, &["init", "-q"], "could not create a repository").await?;
        self.git(root, &["remote", "add", "origin", &repo], "could not use this link").await?;
        self.git(root, &["fetch", "-q", "--depth=1", "origin", wanted.as_deref().unwrap_or("HEAD")], &refused).await?;
        self.git(root, &["checkout", "-q", "--detach", "FETCH_HEAD"], "could not check out the source").await?;
        if root.join(".gitmodules").is_file() {
            let update = ["submodule", "--quiet", "update", "--init", "--recursive", "--depth=1"];
            self.git(root, &update, "could not fetch the repository's submodules").await?;
        }

        if let Some((sha, subject)) = git::head(root).await {
            self.log(&format!("fetched {} \"{subject}\" in {:.1?}", &sha[..8], started.elapsed())).await;
            (self.dep.commit_sha, self.dep.commit_message) = (Some(sha), Some(subject));
        }
        Ok(())
    }

    async fn git(&self, dir: &Path, args: &[&str], failure: &str) -> Result<(), End> {
        let cmd = git::command(dir, args);
        match process::run(&self.state, &self.dep.id, cmd, FETCH_TIMEOUT, &self.entry.token).await {
            Ok(Ran::Exited(0)) => Ok(()),
            Ok(Ran::Exited(_)) => Err(End::Failed(failure.to_string())),
            Ok(Ran::TimedOut) => Err(End::Failed(format!("{failure} (gave up after {}m)", FETCH_TIMEOUT.as_secs() / 60))),
            Ok(Ran::Cancelled) => Err(End::Stopped("deployment cancelled while fetching the source")),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                Err(End::Failed("git is not installed on the server; Stratos needs it to fetch apps".into()))
            }
            Err(e) => Err(End::Failed(format!("could not run git: {e}"))),
        }
    }

    /// Find the app in the checkout, settle its commands and record them.
    /// Returns its directory and the kind of project.
    async fn detect(&mut self, root: &Path) -> Result<(PathBuf, String), End> {
        let dir = match &self.dep.subdir {
            Some(subdir) => root.join(subdir),
            None => root.to_path_buf(),
        };
        if !dir.is_dir() {
            let subdir = self.dep.subdir.as_deref().unwrap_or_default();
            return Err(End::Failed(format!("the repository has no folder '{subdir}'")));
        }
        // A link in the repository could lead anywhere on this server, and Docker would copy what is there.
        let inside = |dir: &Path| Some(dir.canonicalize().ok()?.starts_with(root.canonicalize().ok()?));
        if inside(&dir) != Some(true) {
            return Err(End::Failed("the folder leads out of the repository".into()));
        }
        // A Dockerfile describes itself, so with one the docker driver doesn't need to recognise the project.
        let itself = self.dep.driver == "docker" && dir.join("Dockerfile").is_file();
        let start = self.dep.start_override.as_deref().or(itself.then_some("(from Dockerfile)"));
        let found = detect::detect(&dir, self.dep.build_override.as_deref(), start)
            .map_err(|e| End::Failed(format!("{e:#}")))?;
        self.log(&format!("project type: {}", found.kind)).await;

        (self.dep.build_command, self.dep.start_command) = (found.build_command, Some(found.start_command));
        sqlx::query(
            "UPDATE deployments SET commit_sha = ?, commit_message = ?, build_command = ?, start_command = ? WHERE id = ?",
        )
        .bind(&self.dep.commit_sha)
        .bind(&self.dep.commit_message)
        .bind(&self.dep.build_command)
        .bind(&self.dep.start_command)
        .bind(&self.dep.id)
        .execute(&self.state.db)
        .await
        .map_err(|e| End::Failed(format!("could not record the source: {e}")))?;
        self.status("building").await; // unchanged, but tells the dashboard about the commit
        Ok((dir, found.kind))
    }

    /// Builds take all the CPU and memory they can get. Too many at once would starve
    /// the running apps, or bring down a small server.
    async fn turn_to_build(&self) -> Result<SemaphorePermit<'_>, End> {
        let turn = match self.state.builds.try_acquire() {
            Ok(turn) => turn,
            Err(_) => {
                self.log("waiting for another build to finish").await;
                tokio::select! {
                    _ = self.entry.token.cancelled() => {
                        return Err(End::Stopped("deployment cancelled while waiting to build"));
                    }
                    turn = self.state.builds.acquire() => turn.expect("the semaphore is never closed"),
                }
            }
        };
        if let Some(done) = release::make_room(&self.state).await {
            self.log(&done).await;
        }
        Ok(turn)
    }

    async fn run_build(&self, dir: &Path, kind: &str) -> Result<(), End> {
        let Some(script) = self.dep.build_command.as_deref() else {
            self.log("no build step (detected or provided)").await;
            return Ok(());
        };
        let _turn = self.turn_to_build().await?;
        self.log(&format!("building: {script}")).await;
        let started = SystemTime::now();
        // Every deploy is a fresh checkout; without a cache, each would compile all dependencies again.
        let cache = (kind == "rust").then(|| release::cargo_cache(&self.state, &self.dep.env_id));
        if let Some(cache) = &cache {
            if let Err(e) = release::link_cargo_cache(cache, dir).await {
                return Err(End::Failed(format!("could not set up the build cache: {e}")));
            }
        }
        // One pipe for both streams, so errors appear where they happened in the output.
        let script = format!("exec 2>&1\n{script}");
        let mut cmd = process::shell(&self.state, &self.dep, &script, dir, Phase::Build)
            .await
            .map_err(|e| End::Failed(format!("could not prepare the build: {e}")))?;
        if let Some(cache) = &cache {
            cmd.env("CARGO_TARGET_DIR", cache);
        }
        let ran = process::run(&self.state, &self.dep.id, cmd, BUILD_TIMEOUT, &self.entry.token).await;
        // From inside the sandbox, because the build may have put a link anywhere in this path.
        if let Ok(cmd) = process::shell(&self.state, &self.dep, DROP_DOWNLOADS, dir, Phase::Build).await {
            let _ = process::run(&self.state, &self.dep.id, cmd, Duration::from_secs(60), &self.entry.token).await;
        }
        self.check_build(ran).await?;
        if let Some(cache) = cache {
            release::take_cargo_binaries(cache, dir.into(), started)
                .await
                .map_err(|e| End::Failed(format!("could not copy the binaries: {e}")))?;
        }
        Ok(())
    }

    async fn check_build<E: std::fmt::Display>(&self, ran: Result<Ran, E>) -> Result<(), End> {
        match ran {
            Ok(Ran::Exited(0)) => {
                self.log("build succeeded").await;
                Ok(())
            }
            Ok(Ran::Exited(137)) => Err(End::Failed("the build was killed, most likely because the server ran out of memory".into())),
            Ok(Ran::Exited(code)) => Err(End::Failed(format!("build failed with exit code {code}"))),
            Ok(Ran::TimedOut) => Err(End::Failed(format!("build timed out after {}m", BUILD_TIMEOUT.as_secs() / 60))),
            Ok(Ran::Cancelled) => Err(End::Stopped("deployment cancelled during build")),
            Err(e) => Err(End::Failed(format!("could not build: {e}"))),
        }
    }

    /// Keep the app running until it is stopped, exits cleanly or keeps crashing.
    async fn supervise(&mut self, port: u16) -> End {
        let token = self.entry.token.clone();
        let mut attempts = 0;

        loop {
            if token.is_cancelled() {
                return End::Stopped("deployment stopped");
            }
            self.status("starting").await;
            let mut instance = match self.start(port).await {
                Ok(instance) => instance,
                Err(e) => return End::Failed(format!("failed to start: {e}")),
            };

            // Phase 1: wait for the app to accept connections, or die early.
            let ready = wait_until_ready(port, self.entry.container.is_some());
            let exited = tokio::select! {
                biased;
                _ = token.cancelled() => return self.shut_down(instance).await,
                code = instance.wait() => Some(code),
                up = tokio::time::timeout(START_TIMEOUT, ready) => match up {
                    Ok(()) => None,
                    Err(_) => {
                        instance.stop().await;
                        return End::Failed(format!("service did not open port {port} within {}s", START_TIMEOUT.as_secs()));
                    }
                },
            };

            // Phase 2: serve until exit or cancellation.
            let mut up_for = Duration::ZERO;
            let code = match exited {
                Some(code) => code,
                None => {
                    self.log(&format!("service is up on port {port}")).await;
                    self.take_over(port).await;
                    let up_since = Instant::now();
                    let code = tokio::select! {
                        biased;
                        _ = token.cancelled() => return self.shut_down(instance).await,
                        code = instance.wait() => code,
                    };
                    up_for = up_since.elapsed();
                    code
                }
            };
            self.entry.pid.store(0, Ordering::Relaxed);
            if let Some(name) = &self.entry.container {
                if code == 137 && docker::ran_out_of_memory(name).await {
                    let limit = release::megabytes(self.state.cfg.app_memory);
                    self.log(&format!("the app went over its memory limit of {limit}")).await;
                }
            }
            instance.reap().await;

            // Stop race: the app may have exited just as it was told to.
            if token.is_cancelled() {
                return End::Stopped("deployment stopped");
            }
            if code == 0 {
                return End::Stopped("app exited cleanly");
            }

            attempts = if up_for >= STABLE_AFTER { 1 } else { attempts + 1 };
            if attempts > MAX_RESTARTS {
                return End::Crashed(format!("app keeps crashing (exit {code}); giving up after {MAX_RESTARTS} restarts"));
            }
            let _ = sqlx::query("UPDATE deployments SET restarts = restarts + 1 WHERE id = ?")
                .bind(&self.dep.id)
                .execute(&self.state.db)
                .await;
            let backoff = self.state.cfg.restart_backoff * 2u32.pow(attempts - 1);
            self.log(&format!("app exited with code {code}; restarting in {backoff:?} (attempt {attempts}/{MAX_RESTARTS})")).await;
            self.status("starting").await;
            tokio::select! {
                _ = tokio::time::sleep(backoff) => {}
                _ = token.cancelled() => return End::Stopped("deployment stopped"),
            }
        }
    }

    async fn start(&self, port: u16) -> anyhow::Result<Instance> {
        if self.dep.driver == "docker" {
            let vars: Vec<(String, String)> = sqlx::query_as("SELECT key, value FROM env_vars WHERE env_id = ?")
                .bind(&self.dep.env_id)
                .fetch_all(&self.state.db)
                .await?;
            self.log(&format!("starting container (port {port})")).await;
            let container = Container::launch(&self.state, &self.dep, port, vars).await?;
            let _ = sqlx::query("UPDATE deployments SET container_id = ?, pid = NULL WHERE id = ?")
                .bind(&container.id)
                .bind(&self.dep.id)
                .execute(&self.state.db)
                .await;
            return Ok(Instance::Container(container));
        }

        self.log(&format!("starting: {} (port {port})", self.dep.start_command.as_deref().unwrap_or_default())).await;
        let group = process::launch(&self.state, &self.dep, &self.env, port).await?;
        self.entry.pid.store(group.pid, Ordering::Relaxed);
        // Recorded so that the next server can clean up if this one is killed.
        let _ = sqlx::query("UPDATE deployments SET pid = ? WHERE id = ?")
            .bind(group.pid as i64)
            .bind(&self.dep.id)
            .execute(&self.state.db)
            .await;
        Ok(Instance::Process(group))
    }

    async fn shut_down(&self, instance: Instance) -> End {
        self.state.gateway.withdraw(&self.dep.id);
        self.log("stopping (SIGTERM, then SIGKILL after a grace period)").await;
        instance.stop().await;
        End::Stopped("deployment stopped")
    }

    /// The app is ready: mark it running, switch the environment's traffic to
    /// it, and retire whatever served before.
    async fn take_over(&self, port: u16) {
        let _admission = tokio::select! {
            biased;
            _ = self.entry.token.cancelled() => return, // superseded or stopped; the caller shuts it down
            guard = self.state.admission.lock() => guard,
        };
        self.status("running").await;
        if let Some(route) = self.entry.route.get() {
            route.answered();
            return; // back after a crash; the route still points here
        }
        let route = Route::new(&self.dep.id, &self.dep.env_id, port);
        self.state.gateway.publish(&self.app, &self.env, route.clone());
        let _ = self.entry.route.set(route);

        for (id, entry) in others(&self.state, &self.dep.env_id, &self.dep.id) {
            // Anything not serving is newer than us, or already on its way out.
            let Some(route) = entry.route.get().cloned() else { continue };
            self.log(&format!("traffic switched here from {}", &id[..8])).await;
            let state = self.state.clone();
            tokio::spawn(async move {
                logs::system(&state, &id, "replaced; finishing the requests in progress").await;
                let open = route.drained(DRAIN_TIMEOUT).await;
                if open > 0 {
                    logs::system(&state, &id, &format!("closing {open} connections still open after {DRAIN_TIMEOUT:?}")).await;
                }
                stop(&state, &id).await;
            });
        }

        let (state, env_id) = (self.state.clone(), self.dep.env_id.clone());
        tokio::spawn(async move { release::prune(&state, &env_id).await });
    }
}

/// Remember which deployments are serving, so the next server brings them back.
pub async fn mark_for_resume(state: &AppState) {
    let _ = sqlx::query("UPDATE deployments SET resume = 1 WHERE status IN ('running','unhealthy')")
        .execute(&state.db)
        .await;
}

/// On server startup, whatever the database calls live belongs to a server that
/// is gone. Clean up what it left running, and return the newest deployment
/// that was serving in each environment.
pub async fn reconcile_at_boot(state: &AppState) -> Vec<Deployment> {
    let rows: Vec<(String, bool)> = sqlx::query_as(&format!(
        "SELECT id, resume OR status IN ('running','unhealthy') FROM deployments \
         WHERE resume = 1 OR status IN {LIVE} ORDER BY created_at DESC"
    ))
    .fetch_all(&state.db)
    .await
    .unwrap_or_default();

    let mut resume: Vec<Deployment> = Vec::new();
    for (id, was_serving) in rows {
        let Ok(dep) = sqlx::query_as::<_, Deployment>("SELECT * FROM deployments WHERE id = ?")
            .bind(&id)
            .fetch_one(&state.db)
            .await
        else {
            continue;
        };
        if dep.is_live() {
            kill_leftovers(&dep).await;
            if !dep.built {
                release::remove_dir(state, &dep.id).await; // half a checkout or build
            }
        }
        let _ = sqlx::query("UPDATE deployments SET status = 'stopped', resume = 0 WHERE id = ?")
            .bind(&dep.id)
            .execute(&state.db)
            .await;

        if was_serving && state.cfg.resume && !resume.iter().any(|r| r.env_id == dep.env_id) {
            logs::system(state, &dep.id, "server restarted; bringing this deployment back").await;
            resume.push(dep);
        } else {
            logs::system(state, &dep.id, "server restarted; deployment marked stopped").await;
        }
    }
    resume
}

async fn kill_leftovers(dep: &Deployment) {
    if dep.driver == "docker" {
        // Containers survive our server: the docker daemon is a separate process.
        docker::remove_container(&docker::container_name(&dep.id)).await;
    } else if let Some(pid) = dep.pid.filter(|pid| *pid > 1) {
        // The pid may belong to something else by now; our marker proves it doesn't.
        let marker = format!("STRATOS_DEPLOYMENT_ID={}", dep.id);
        let environ = std::fs::read(format!("/proc/{pid}/environ")).unwrap_or_default();
        if environ.split(|b| *b == 0).any(|kv| kv == marker.as_bytes()) {
            tracing::info!(deployment = %dep.id, pid, "killing orphaned process from previous server run");
            process::signal_group(pid as u32, libc::SIGKILL);
        }
    }
}
