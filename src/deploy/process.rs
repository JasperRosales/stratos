//! Process driver: runs apps and build commands as local process groups.

use crate::logs;
use crate::models::Deployment;
use crate::state::AppState;
use std::path::Path;
use std::process::{ExitStatus, Stdio};
use std::time::Duration;
use tokio::process::{Child, Command};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

/// Between SIGTERM and SIGKILL.
pub const STOP_GRACE: Duration = Duration::from_secs(5);

/// The server's own settings: the API key above all must not reach the apps.
const PRIVATE_VARS: &[&str] = &["STRATOS_API_KEY", "MINICLOUD_API_KEY", "STRATOS_DB", "STRATOS_PORT", "STRATOS_BIND"];

pub fn shell(script: &str, dir: &Path) -> Command {
    let mut cmd = Command::new("bash");
    cmd.arg("-c").arg(script).current_dir(dir);
    for name in PRIVATE_VARS {
        cmd.env_remove(name);
    }
    cmd
}

/// Let everything else go first when the CPU is busy: builds must not slow down the apps.
pub fn low_priority(cmd: &mut Command) {
    // SAFETY: nice() is a plain system call, fine between fork and exec.
    unsafe {
        cmd.pre_exec(|| {
            libc::nice(10);
            Ok(())
        });
    }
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
    pub fn spawn(state: &AppState, deployment_id: &str, mut cmd: Command, streams: [&'static str; 2]) -> std::io::Result<Self> {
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
) -> std::io::Result<Ran> {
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
pub fn launch(
    state: &AppState,
    dep: &Deployment,
    env_name: &str,
    port: u16,
    vars: Vec<(String, String)>,
) -> std::io::Result<Group> {
    // Substitute {PORT} placeholders and export PORT for every app.
    let script = dep.start_command.as_deref().unwrap_or_default().replace("{PORT}", &port.to_string());
    let dir = dep.release_dir.as_deref().ok_or(std::io::ErrorKind::NotFound)?;
    let mut cmd = shell(&script, Path::new(dir));
    cmd.stdin(Stdio::null());
    cmd.envs(vars);
    // Last, so that a user's variable can't point the app at the wrong port.
    cmd.env("PORT", port.to_string())
        .env("STRATOS_DEPLOYMENT_ID", &dep.id)
        .env("STRATOS_ENV", env_name);
    Group::spawn(state, &dep.id, cmd, ["stdout", "stderr"])
}
