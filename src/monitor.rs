use crate::deploy::{docker, release, runner};
use crate::events::Event;
use crate::logs;
use crate::models::{Deployment, MetricRow};
use crate::state::AppState;
use std::collections::HashMap;
use std::sync::atomic::Ordering;
use std::time::Duration;
use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System};

const HEALTH_EVERY: Duration = Duration::from_secs(10);
/// An app without visitors is asked for an answer this often.
const PROBE_EVERY: Duration = Duration::from_secs(60);
const PROBE_TIMEOUT: Duration = Duration::from_secs(5);
const SAMPLE_EVERY: Duration = Duration::from_secs(5);
const PRUNE_EVERY: Duration = Duration::from_secs(120);
/// Newest log lines kept per deployment, whatever their age.
const MAX_LOG_LINES: i64 = 100_000;

/// Sleep, or return false once the server is shutting down.
async fn tick(state: &AppState, period: Duration) -> bool {
    tokio::select! {
        _ = tokio::time::sleep(period) => true,
        _ = state.shutdown.cancelled() => false,
    }
}

/// Flips running↔unhealthy based on whether the app reacts to requests, and
/// restarts one that hasn't for too long: frozen apps still accept connections.
/// All deployments are checked at the same time, so a hanging one doesn't delay the rest.
pub async fn health_loop(state: AppState) {
    while tick(&state, HEALTH_EVERY).await {
        let live = sqlx::query_as::<_, Deployment>("SELECT * FROM deployments WHERE status IN ('running','unhealthy')")
            .fetch_all(&state.db)
            .await
            .unwrap_or_default();
        futures::future::join_all(live.iter().map(|dep| check(&state, dep))).await;
    }
}

async fn check(state: &AppState, dep: &Deployment) {
    let Some(port) = dep.port.map(|port| port as u16) else { return };
    let Some(entry) = state.procs.get(&dep.id).map(|e| e.clone()) else { return };
    let Some(route) = entry.route.get() else { return };
    let limit = state.cfg.response_timeout;

    // Answers to visitors are proof enough; most checks don't show up in the app's log.
    let fine = route.silent_for().is_none() && route.answered_within(PROBE_EVERY);
    let listening = runner::accepts_connections(port, dep.driver == "docker").await;
    let healthy = listening && (fine || state.gateway.answers(port, PROBE_TIMEOUT.min(limit)).await);
    if healthy && !fine {
        route.answered();
    } else if !healthy {
        route.doubt(Duration::ZERO);
        if route.silent_for().is_some_and(|silent| silent >= limit) && !entry.token.is_cancelled() {
            route.answered(); // a clean slate for the next start
            runner::restart(state, &dep.id, &entry, &format!("the app has not reacted for {limit:?}")).await;
            return;
        }
    }
    let (from, to, message) = match (dep.status.as_str(), healthy) {
        ("unhealthy", true) => ("unhealthy", "running", "health check recovered; status running"),
        ("running", false) => ("running", "unhealthy", "health check failed; status unhealthy"),
        _ => return,
    };
    // Conditional, because the supervisor may have moved the deployment on since we read it.
    let changed = sqlx::query("UPDATE deployments SET status = ? WHERE id = ? AND status = ?")
        .bind(to)
        .bind(&dep.id)
        .bind(from)
        .execute(&state.db)
        .await;
    if changed.is_ok_and(|r| r.rows_affected() > 0) {
        let _ = state.events.send(Event::Deployment { id: dep.id.clone(), status: to.into() });
        logs::system(state, &dep.id, message).await;
    }
}

/// Every 5s, record CPU, memory and gateway traffic for each running deployment.
pub async fn metrics_loop(state: AppState) {
    let mut sys = System::new();
    while tick(&state, SAMPLE_EVERY).await {
        let live: Vec<_> = state.procs.iter().map(|e| (e.key().clone(), e.value().clone())).collect();
        let pids: Vec<u32> = live.iter().map(|(_, e)| e.pid.load(Ordering::Relaxed)).filter(|p| *p > 0).collect();
        let containers = live.iter().any(|(_, e)| e.container.is_some());

        // Reading /proc blocks, so do it on a blocking thread, alongside the docker call.
        let trees = async {
            if pids.is_empty() {
                return HashMap::new();
            }
            let mut taken = std::mem::replace(&mut sys, System::new());
            match tokio::task::spawn_blocking(move || {
                let usage = tree_usage(&mut taken, &pids);
                (taken, usage)
            })
            .await
            {
                Ok((back, usage)) => {
                    sys = back;
                    usage
                }
                Err(_) => HashMap::new(),
            }
        };
        let stats = async {
            if containers { docker::stats().await } else { Vec::new() }
        };
        let (trees, stats) = tokio::join!(trees, stats);

        let ts = chrono::Utc::now().to_rfc3339();
        let mut rows = Vec::new();
        for (id, entry) in live {
            let usage = match &entry.container {
                Some(name) => stats.iter().find(|(n, ..)| n == name).map(|(_, cpu, mem)| (*cpu, *mem)),
                None => trees.get(&entry.pid.load(Ordering::Relaxed)).copied(),
            };
            let Some((cpu_percent, mem_mb)) = usage else { continue };
            let limit = state.cfg.app_memory;
            if entry.container.is_none() && mem_mb as u64 > limit / (1024 * 1024) && !entry.token.is_cancelled() {
                let (used, limit) = (release::megabytes((mem_mb * 1024.0 * 1024.0) as u64), release::megabytes(limit));
                runner::restart(&state, &id, &entry, &format!("the app uses {used} of memory; the limit is {limit}")).await;
            }
            let traffic = entry.route.get().map(|r| r.take_stats()).unwrap_or_default();
            rows.push(MetricRow {
                id: 0,
                deployment_id: id,
                cpu_percent,
                mem_mb,
                requests: traffic.requests,
                errors: traffic.errors,
                p95_ms: traffic.p95_ms,
                ts: ts.clone(),
            });
        }
        if let Err(e) = record(&state, &rows).await {
            tracing::error!(error = %e, "failed to record metrics");
        }
        for row in rows {
            let _ = state.events.send(Event::Metrics(row));
        }
    }
}

async fn record(state: &AppState, rows: &[MetricRow]) -> sqlx::Result<()> {
    let mut tx = state.db.begin().await?;
    for r in rows {
        // The deployment may have been deleted while we were sampling it.
        sqlx::query(
            "INSERT INTO metrics (deployment_id, cpu_percent, mem_mb, requests, errors, p95_ms, ts) \
             SELECT ?1, ?2, ?3, ?4, ?5, ?6, ?7 WHERE EXISTS (SELECT 1 FROM deployments WHERE id = ?1)",
        )
        .bind(&r.deployment_id)
        .bind(r.cpu_percent)
        .bind(r.mem_mb)
        .bind(r.requests)
        .bind(r.errors)
        .bind(r.p95_ms)
        .bind(&r.ts)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await
}

/// CPU % and resident MB of each root process including all its descendants:
/// the pid we spawned is often just a wrapper (`npm start`) around the real app.
fn tree_usage(sys: &mut System, roots: &[u32]) -> HashMap<u32, (f64, f64)> {
    let what = ProcessRefreshKind::nothing().with_cpu().with_memory();
    sys.refresh_processes_specifics(ProcessesToUpdate::All, true, what);

    let mut usage: HashMap<u32, (f64, f64)> = HashMap::new();
    for process in sys.processes().values() {
        if process.thread_kind().is_some() {
            continue; // threads are listed too, each repeating its process's memory
        }
        let mut ancestor = Some(process.pid());
        while let Some(pid) = ancestor {
            if roots.contains(&pid.as_u32()) {
                let (cpu, mem) = usage.entry(pid.as_u32()).or_default();
                *cpu += process.cpu_usage() as f64;
                *mem += process.memory() as f64 / (1024.0 * 1024.0);
                break;
            }
            ancestor = sys.process(pid).and_then(|p| p.parent()).filter(|p| *p != pid && *p != Pid::from_u32(0));
        }
    }
    usage
}

/// Make room if the disk is getting full, and drop metrics older than 24 h and logs older than 7 days or beyond the per-deployment cap.
pub async fn prune_loop(state: AppState) {
    while tick(&state, PRUNE_EVERY).await {
        if let Err(e) = prune(&state).await {
            tracing::error!(error = %e, "failed to prune old data");
        }
        if let Some(done) = release::make_room(&state).await {
            tracing::warn!("{done}");
        }
    }
}

async fn prune(state: &AppState) -> sqlx::Result<()> {
    let now = chrono::Utc::now();
    // Ids grow with time, so finding the first id to keep reads only the rows about to
    // go, where filtering on `ts` would scan the whole table.
    sqlx::query(
        "DELETE FROM metrics WHERE id < COALESCE(\
         (SELECT id FROM metrics WHERE ts >= ? ORDER BY id LIMIT 1), (SELECT MAX(id) + 1 FROM metrics))",
    )
    .bind((now - chrono::Duration::hours(24)).to_rfc3339())
    .execute(&state.db)
    .await?;
    sqlx::query(
        "DELETE FROM logs WHERE stream != 'system' AND id < COALESCE(\
         (SELECT id FROM logs WHERE ts >= ? ORDER BY id LIMIT 1), (SELECT MAX(id) + 1 FROM logs))",
    )
    .bind((now - chrono::Duration::days(7)).to_rfc3339())
    .execute(&state.db)
    .await?;

    let live: Vec<String> = state.procs.iter().map(|e| e.key().clone()).collect();
    for id in live {
        sqlx::query(
            "DELETE FROM logs WHERE deployment_id = ?1 AND stream != 'system' AND id <= \
             (SELECT id FROM logs WHERE deployment_id = ?1 ORDER BY id DESC LIMIT 1 OFFSET ?2)",
        )
        .bind(&id)
        .bind(MAX_LOG_LINES)
        .execute(&state.db)
        .await?;
    }
    Ok(())
}
