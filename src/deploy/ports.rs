use crate::state::AppState;
use std::net::TcpListener;
use std::sync::atomic::Ordering;

/// Allocate a free port for a deployed app: scan upward from the base port,
/// skipping ports already claimed by live deployments in the database and
/// ports that fail a local bind probe.
pub async fn allocate(state: &AppState) -> anyhow::Result<u16> {
    let base = state.cfg.public_port();
    for i in 0..1000u16 {
        let candidate = base + i;
        let taken_in_db = sqlx::query_scalar::<_, i64>(
            "SELECT COUNT(*) FROM deployments WHERE port = ? AND status IN \
             ('queued','building','starting','running','unhealthy')",
        )
        .bind(candidate as i64)
        .fetch_one(&state.db)
        .await
        .unwrap_or(0)
            > 0;

        if taken_in_db {
            continue;
        }
        // Bind probe: port must actually be free right now.
        if TcpListener::bind(("127.0.0.1", candidate)).is_ok() {
            state
                .next_port
                .store(candidate + 1, std::sync::atomic::Ordering::Relaxed);
            return Ok(candidate);
        }
    }
    anyhow::bail!("no free ports available in range {}..{}", base, base + 1000)
}

/// Stop a live deployment: cancel its token and wait for the supervisor to
/// tear the process down (SIGTERM → SIGKILL) and mark it `stopped`.
/// NOTE: the DashMap guard is dropped before polling — holding it across the
/// wait would block the supervisor's `procs.remove()` on the same shard.
pub async fn stop(state: &AppState, deployment_id: &str) -> bool {
    let Some(entry) = state.procs.get(deployment_id) else {
        return false;
    };
    let token = entry.token.clone();
    let pid = entry.pid.load(Ordering::Relaxed);
    let container = entry.container.clone();
    drop(entry);

    token.cancel();
    // Wait up to 8s for the supervisor to finish.
    for _ in 0..40 {
        if !state.procs.contains_key(deployment_id) {
            return true;
        }
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    }
    // Force-remove if the supervisor is stuck.
    state.procs.remove(deployment_id);
    if let Some(name) = container {
        // Docker driver: the daemon owns the process tree; force-remove it.
        let _ = tokio::process::Command::new("docker")
            .args(["rm", "-f", &name])
            .output()
            .await;
    } else if pid > 0 {
        // Kill the whole group in case the supervisor left it behind.
        unsafe {
            libc::kill(-(pid as i32), libc::SIGKILL);
            libc::kill(pid as i32, libc::SIGKILL);
        }
    }
    true
}
