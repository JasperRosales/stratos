use crate::logs;
use crate::models::Deployment;
use crate::state::AppState;
use std::time::Duration;
use sysinfo::{Pid, ProcessesToUpdate, System};

/// TCP health checker: flips running↔unhealthy based on whether the app's
/// port accepts connections.
pub async fn health_loop(state: AppState) {
    loop {
        tokio::time::sleep(Duration::from_secs(10)).await;

        let live = sqlx::query_as::<_, Deployment>(
            "SELECT * FROM deployments WHERE status IN ('running','unhealthy')",
        )
        .fetch_all(&state.db)
        .await
        .unwrap_or_default();

        for dep in live {
            let Some(port) = dep.port else { continue };
            let port = port as u16;

            let healthy = tokio::time::timeout(
                Duration::from_secs(2),
                tokio::net::TcpStream::connect(("127.0.0.1", port)),
            )
            .await
            .map(|r| r.is_ok())
            .unwrap_or(false);

            // Only transition on change; the supervisor owns other statuses.
            if healthy && dep.status != "running" {
                sqlx::query("UPDATE deployments SET status = 'running' WHERE id = ?")
                    .bind(&dep.id)
                    .execute(&state.db)
                    .await
                    .ok();
                logs::system(&state, &dep.id, "health check recovered; status running").await;
            } else if !healthy && dep.status == "running" {
                sqlx::query("UPDATE deployments SET status = 'unhealthy' WHERE id = ?")
                    .bind(&dep.id)
                    .execute(&state.db)
                    .await
                    .ok();
                logs::system(&state, &dep.id, "health check failed; status unhealthy").await;
            }
        }
    }
}

/// CPU/RSS sampler: every 5s, record a metric point for every process we
/// supervise; prune points older than 24h.
pub async fn metrics_loop(state: AppState) {
    let mut sys = System::new();
    let mut ticks: u64 = 0;

    loop {
        tokio::time::sleep(Duration::from_secs(5)).await;
        ticks += 1;

        let live = sqlx::query_as::<_, Deployment>(
            "SELECT * FROM deployments WHERE status IN ('starting','running','unhealthy')",
        )
        .fetch_all(&state.db)
        .await
        .unwrap_or_default();

        for dep in live {
            if dep.driver == "docker" {
                // Containers report via `docker stats` instead of /proc.
                if let Some((cpu, mem_mb)) = crate::deploy::docker::container_stats(&dep).await {
                    sqlx::query("INSERT INTO metrics (deployment_id, cpu_percent, mem_mb, ts) VALUES (?, ?, ?, ?)")
                        .bind(&dep.id)
                        .bind(cpu)
                        .bind(mem_mb)
                        .bind(chrono::Utc::now().to_rfc3339())
                        .execute(&state.db)
                        .await
                        .ok();
                }
                continue;
            }

            let Some(entry) = state.procs.get(&dep.id) else { continue };
            let pid = entry.pid.load(std::sync::atomic::Ordering::Relaxed);
            if pid == 0 {
                continue;
            }
            let pid = Pid::from_u32(pid);
            sys.refresh_processes(ProcessesToUpdate::Some(&[pid]), true);

            let Some(proc_info) = sys.process(pid) else {
                continue; // died between ticks; supervisor will notice
            };
            let cpu = proc_info.cpu_usage() as f64;
            let mem_mb = proc_info.memory() as f64 / (1024.0 * 1024.0);
            drop(entry);

            sqlx::query("INSERT INTO metrics (deployment_id, cpu_percent, mem_mb, ts) VALUES (?, ?, ?, ?)")
                .bind(&dep.id)
                .bind(cpu)
                .bind(mem_mb)
                .bind(chrono::Utc::now().to_rfc3339())
                .execute(&state.db)
                .await
                .ok();
        }

        // Prune metrics older than 24h every ~2 minutes of ticks.
        if ticks % 24 == 0 {
            let cutoff = (chrono::Utc::now() - chrono::Duration::hours(24)).to_rfc3339();
            sqlx::query("DELETE FROM metrics WHERE ts < ?").bind(cutoff).execute(&state.db).await.ok();
            sqlx::query("DELETE FROM logs WHERE ts < ? AND stream != 'system'")
                .bind((chrono::Utc::now() - chrono::Duration::days(7)).to_rfc3339())
                .execute(&state.db)
                .await
                .ok();
        }
    }
}

/// On server startup: (1) anything that claims to be live is a lie — the
/// previous server process is gone, so mark those deployments stopped;
/// (2) if a recorded PID is still an orphaned app process from the previous
/// run (identified by its STRATOS_DEPLOYMENT_ID), kill it so ports free up.
pub async fn reconcile_at_boot(state: &AppState) {
    let rows = sqlx::query_as::<_, Deployment>(
        "SELECT * FROM deployments WHERE status IN ('queued','building','starting','running','unhealthy')",
    )
    .fetch_all(&state.db)
    .await
    .unwrap_or_default();

    for dep in rows {
        if dep.driver == "docker" {
            // Containers survive our server (the docker daemon is a separate
            // process); force-remove any the previous run left behind. The
            // image is kept so a restart reuses the build cache.
            tracing::info!(deployment = %dep.id, "removing container from previous server run");
            crate::deploy::docker::remove_container_only(&dep).await;
        } else if let Some(pid) = dep.pid {
            if pid > 0 {
                let marker = format!("STRATOS_DEPLOYMENT_ID={}", dep.id);
                let environ = std::fs::read_to_string(format!("/proc/{pid}/environ")).unwrap_or_default();
                if environ.split('\0').any(|kv| kv == marker) {
                    tracing::info!(deployment = %dep.id, pid, "killing orphaned process from previous server run");
                    unsafe {
                        libc::kill(-(pid as i32), libc::SIGKILL);
                        libc::kill(pid as i32, libc::SIGKILL);
                    }
                }
            }
        }
        sqlx::query("UPDATE deployments SET status = 'stopped' WHERE id = ?")
            .bind(&dep.id)
            .execute(&state.db)
            .await
            .ok();
        logs::system(state, &dep.id, "server restarted; deployment marked stopped (restart it with POST /start)").await;
    }
}
