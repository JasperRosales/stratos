//! Process driver: runs apps and build commands as local process groups.

use crate::deploy::{release, sandbox};
use crate::logs;
use crate::models::Deployment;
use crate::state::AppState;
use std::io;
use std::path::Path;
use std::process::{ExitStatus, Stdio};
use std::time::Duration;
use tokio::process::{Child, Command};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

/// Between SIGTERM and SIGKILL.
pub const STOP_GRACE: Duration = Duration::from_secs(5);

#[derive(Clone, Copy, PartialEq)]
pub enum Phase {
    Build,
    Run,
}

/// Where tools would put their caches, if not below the home directory.
const CACHE_VARS: &[&str] = &[
    "XDG_CACHE_HOME", "XDG_CONFIG_HOME", "XDG_DATA_HOME", "XDG_STATE_HOME", "NPM_CONFIG_CACHE", "npm_config_cache",
    "YARN_CACHE_FOLDER", "PNPM_HOME", "COREPACK_HOME", "PIP_CACHE_DIR", "UV_CACHE_DIR", "CARGO_HOME", "GOPATH", "GOCACHE",
    "GRADLE_USER_HOME",
];

/// Tools installed in the server's home directory that need to be told so once `HOME` is another.
const TOOL_HOMES: &[(&str, &str)] = &[("RUSTUP_HOME", ".rustup"), ("PYENV_ROOT", ".pyenv"), ("NVM_DIR", ".nvm")];

/// A shell command belonging to a deployment: its build, or the app itself. It has
/// the environment's variables and home directory, and is confined to its own files.
pub async fn shell(state: &AppState, dep: &Deployment, script: &str, dir: &Path, phase: Phase) -> io::Result<Command> {
    let vars: Vec<(String, String)> = sqlx::query_as("SELECT key, value FROM env_vars WHERE env_id = ?")
        .bind(&dep.env_id)
        .fetch_all(&state.db)
        .await
        .map_err(io::Error::other)?;
    let (home, storage) = (state.cfg.home_dir(&dep.env_id), state.cfg.storage_dir(&dep.env_id));
    for dir in [&home, &storage] {
        release::create_private(dir).await?;
    }

    let mut cmd = Command::new("bash");
    cmd.arg("-c").arg(script).current_dir(dir).stdin(Stdio::null());
    // The server's own settings: the API key above all must not reach the apps.
    let private = std::env::vars_os().map(|(name, _)| name).filter(|name| {
        let name = name.to_string_lossy();
        name.starts_with("STRATOS_") || name == "MINICLOUD_API_KEY" || CACHE_VARS.contains(&name.as_ref())
    });
    for name in private {
        cmd.env_remove(name);
    }
    let server_home = std::env::home_dir().unwrap_or_default();
    for (var, below_home) in TOOL_HOMES {
        let path = server_home.join(below_home);
        if std::env::var_os(var).is_none() && path.is_dir() {
            cmd.env(var, path);
        }
    }
    // `npm install -g` and `pip install --user` go here; the system isn't writable.
    let local = home.join(".local");
    let path = std::env::var("PATH").unwrap_or_default();
    cmd.env("HOME", &home)
        .env("DATA_DIR", &storage)
        .env("NPM_CONFIG_PREFIX", &local)
        .env("PATH", format!("{}:{path}", local.join("bin").display()));
    let mut own = vec![release::dir(state, dep.release_id.as_deref().unwrap_or(&dep.id)), home.clone(), storage];
    let mut hidden = state.cfg.sandbox.clone();
    let npmrc = server_home.join(".npmrc");
    match phase {
        Phase::Build => {
            own.push(release::cargo_cache(state, &dep.env_id));
            // With NODE_ENV=production among the variables, npm would leave out the build tools.
            cmd.env("NPM_CONFIG_INCLUDE", "dev");
            // It may name a private registry, and hold the token for it.
            if std::env::var_os("NPM_CONFIG_USERCONFIG").is_none() && npmrc.is_file() {
                cmd.env("NPM_CONFIG_USERCONFIG", &npmrc);
            }
            if let Some(hidden) = &mut hidden {
                hidden.retain(|path| !path.ends_with(".npmrc"));
            }
        }
        Phase::Run => {
            cmd.env_remove("NPM_CONFIG_USERCONFIG");
        }
    }
    cmd.envs(vars);

    let adjust = oom_score(phase);
    // SAFETY: nothing but plain system calls between fork and exec.
    unsafe {
        cmd.pre_exec(move || {
            if phase == Phase::Build {
                libc::nice(10); // builds must not slow down the apps
            }
            // Not allowed in some containers, and only a precaution.
            let file = libc::open(c"/proc/self/oom_score_adj".as_ptr(), libc::O_WRONLY | libc::O_CLOEXEC);
            if file >= 0 {
                libc::write(file, adjust.as_ptr().cast(), adjust.len());
                libc::close(file);
            }
            Ok(())
        });
    }
    if let Some(hidden) = hidden {
        if hidden.iter().any(|h| h.starts_with("/tmp")) {
            // The shared /tmp is out of bounds then.
            let tmp = home.join("tmp");
            tokio::fs::create_dir_all(&tmp).await?;
            cmd.env("TMPDIR", tmp);
        }
        sandbox::confine(&mut cmd, &hidden, &own)?;
    }
    Ok(cmd)
}

/// When the machine runs out of memory, the kernel should pick a build first,
/// then an app, and the server that keeps them all running last.
fn oom_score(phase: Phase) -> String {
    let server = std::fs::read_to_string("/proc/self/oom_score_adj").ok().and_then(|s| s.trim().parse().ok()).unwrap_or(0);
    let more = if phase == Phase::Build { 600 } else { 300 };
    (server + more).min(1000).to_string()
}

/// A child leading its own process group, with its output captured into the
/// deployment's log. The group is what lets us signal the whole tree (npm → node, venv…).
pub struct Group {
    child: Child,
    pub pid: u32,
    output: Vec<JoinHandle<()>>,
}

impl Group {
    /// `streams` names the log streams that stdout and stderr are recorded under.
    pub fn spawn(state: &AppState, deployment_id: &str, mut cmd: Command, streams: [&'static str; 2]) -> io::Result<Self> {
        cmd.stdout(Stdio::piped()).stderr(Stdio::piped()).process_group(0).kill_on_drop(true);
        let mut child = cmd.spawn()?;
        let pid = child.id().unwrap_or(0);
        let (stdout, stderr) = (child.stdout.take(), child.stderr.take());
        let id = deployment_id.to_string();
        let mut output = Vec::with_capacity(2);
        if let Some(out) = stdout {
            output.push(tokio::spawn(logs::capture(state.clone(), id.clone(), streams[0], out)));
        }
        if let Some(err) = stderr {
            output.push(tokio::spawn(logs::capture(state.clone(), id, streams[1], err)));
        }
        Ok(Self { child, pid, output })
    }

    /// Wait for the leader to exit. Cancel-safe.
    pub async fn wait(&mut self) -> i32 {
        self.child.wait().await.map(exit_code).unwrap_or(-1)
    }

    /// After the leader has exited: kill whatever it left behind (it would hold
    /// the port), and let the last of the output reach the log.
    pub async fn reap(self) {
        signal_group(self.pid, libc::SIGKILL);
        let _ = tokio::time::timeout(Duration::from_secs(1), futures::future::join_all(self.output)).await;
    }

    /// SIGTERM, then SIGKILL after the grace period.
    pub async fn stop(mut self) {
        signal_group(self.pid, libc::SIGTERM);
        if tokio::time::timeout(STOP_GRACE, self.child.wait()).await.is_err() {
            signal_group(self.pid, libc::SIGKILL);
            let _ = self.child.wait().await;
        }
        self.reap().await;
    }
}

pub fn signal_group(pid: u32, signal: i32) {
    if pid > 1 {
        // SAFETY: kill() has no memory-safety requirements.
        unsafe { libc::kill(-(pid as i32), signal) };
    }
}

/// Exit code, or 128 + signal number as shells report it.
fn exit_code(status: ExitStatus) -> i32 {
    use std::os::unix::process::ExitStatusExt;
    status.code().or(status.signal().map(|s| 128 + s)).unwrap_or(-1)
}

pub enum Ran {
    Exited(i32),
    Cancelled,
    TimedOut,
}

/// Run a build-type command to completion, logging its output.
pub async fn run(
    state: &AppState,
    deployment_id: &str,
    cmd: Command,
    timeout: Duration,
    cancel: &CancellationToken,
) -> io::Result<Ran> {
    let mut group = Group::spawn(state, deployment_id, cmd, ["build", "build"])?;
    let ran = tokio::select! {
        code = group.wait() => Ran::Exited(code),
        _ = cancel.cancelled() => Ran::Cancelled,
        _ = tokio::time::sleep(timeout) => Ran::TimedOut,
    };
    match ran {
        Ran::Exited(_) => group.reap().await,
        _ => group.stop().await,
    }
    Ok(ran)
}

/// Start the app itself.
pub async fn launch(state: &AppState, dep: &Deployment, env_name: &str, port: u16) -> io::Result<Group> {
    // Substitute {PORT} placeholders and export PORT for every app.
    let script = dep.start_command.as_deref().unwrap_or_default().replace("{PORT}", &port.to_string());
    let dir = dep.release_dir.as_deref().ok_or(io::ErrorKind::NotFound)?;
    let mut cmd = shell(state, dep, &script, Path::new(dir), Phase::Run).await?;
    // Last, so that a user's variable can't point the app at the wrong port.
    cmd.env("PORT", port.to_string())
        .env("STRATOS_DEPLOYMENT_ID", &dep.id)
        .env("STRATOS_ENV", env_name);
    Group::spawn(state, &dep.id, cmd, ["stdout", "stderr"])
}
