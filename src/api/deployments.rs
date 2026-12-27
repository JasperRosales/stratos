use crate::deploy::{release, runner, sandbox, submit};
use crate::error::{find_deployment, find_env, ApiError, ApiResult};
use crate::gateway;
use crate::logs;
use crate::models::{
    DeployAccepted, DeployRequest, Deployment, DeploymentDetail, Environment, LogRow, MetricRow, Overview, Service, LIVE,
};
use crate::state::AppState;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::Json;
use futures::stream::{self, Stream};
use serde_json::json;
use std::collections::{HashMap, VecDeque};
use std::convert::Infallible;

#[derive(serde::Deserialize, Default)]
pub struct ListParams {
    pub app: Option<String>,
    pub env: Option<String>,
    pub status: Option<String>,
}

pub async fn deploy(State(state): State<AppState>, Json(req): Json<DeployRequest>) -> ApiResult<(StatusCode, Json<DeployAccepted>)> {
    let deployment = submit::deploy(&state, req).await?;
    let message = "deployment queued; watch with GET /api/deployments or 'stratos status'".into();
    Ok((StatusCode::ACCEPTED, Json(DeployAccepted { deployment, message })))
}

pub async fn list_deployments(
    State(state): State<AppState>,
    Query(p): Query<ListParams>,
) -> ApiResult<Json<Vec<Deployment>>> {
    // Compose a filtered query without dynamic SQL string building surprises.
    let mut sql = String::from(
        "SELECT d.* FROM deployments d \
         JOIN apps a ON a.id = d.app_id \
         JOIN environments e ON e.id = d.env_id WHERE 1=1",
    );
    let mut binds: Vec<String> = Vec::new();
    if let Some(app) = &p.app {
        sql.push_str(" AND a.name = ?");
        binds.push(app.clone());
    }
    if let Some(env) = &p.env {
        sql.push_str(" AND e.name = ?");
        binds.push(env.clone());
    }
    if let Some(status) = &p.status {
        sql.push_str(" AND d.status = ?");
        binds.push(status.clone());
    }
    sql.push_str(" ORDER BY d.created_at DESC LIMIT 200");

    let mut q = sqlx::query_as::<_, Deployment>(&sql);
    for b in &binds {
        q = q.bind(b);
    }
    let rows = q.fetch_all(&state.db).await?;
    Ok(Json(rows))
}

pub async fn get_deployment(State(state): State<AppState>, Path(id): Path<String>) -> ApiResult<Json<DeploymentDetail>> {
    let dep = find_deployment(&state, &id).await?;
    let (app_name, env_name): (String, String) = sqlx::query_as(
        "SELECT a.name, e.name FROM deployments d JOIN apps a ON a.id = d.app_id \
         JOIN environments e ON e.id = d.env_id WHERE d.id = ?",
    )
    .bind(&dep.id)
    .fetch_one(&state.db)
    .await?;

    let latest_metrics: Option<MetricRow> =
        sqlx::query_as::<_, MetricRow>("SELECT * FROM metrics WHERE deployment_id = ? ORDER BY ts DESC LIMIT 1")
            .bind(&dep.id)
            .fetch_optional(&state.db)
            .await?;

    let url = dep
        .port
        .filter(|_| dep.status == "running" || dep.status == "unhealthy")
        .map(|p| format!("http://127.0.0.1:{p}"));

    Ok(Json(DeploymentDetail {
        address: gateway::address(&app_name, &env_name, &state.cfg.domain),
        deployment: dep,
        app_name,
        env_name,
        latest_metrics,
        url,
    }))
}

pub async fn stop_deployment(State(state): State<AppState>, Path(id): Path<String>) -> ApiResult<Json<serde_json::Value>> {
    let dep = find_deployment(&state, &id).await?;
    if !dep.is_live() {
        return Err(ApiError::bad_request(format!("deployment {id} is not running (status: {})", dep.status)));
    }
    logs::system(&state, &id, "stop requested via API").await;
    let stopped = runner::stop(&state, &id).await;
    Ok(Json(json!({ "id": id, "stop_signalled": true, "supervisor_removed": stopped })))
}

/// Restart a stopped/crashed/failed deployment from its recorded config.
pub async fn start_deployment(State(state): State<AppState>, Path(id): Path<String>) -> ApiResult<Json<serde_json::Value>> {
    let dep = submit::relaunch(&state, &id).await?;
    Ok(Json(json!({ "id": dep.id, "restarted_from": id, "status": dep.status })))
}

/// Switch an environment back to its previous release, without rebuilding.
pub async fn rollback(State(state): State<AppState>, Path(env_id): Path<String>) -> ApiResult<(StatusCode, Json<Deployment>)> {
    let env = find_env(&state, &env_id).await?;
    Ok((StatusCode::ACCEPTED, Json(submit::rollback(&state, &env).await?)))
}

pub async fn delete_deployment(State(state): State<AppState>, Path(id): Path<String>) -> ApiResult<StatusCode> {
    let dep = find_deployment(&state, &id).await?;
    runner::stop(&state, &id).await;

    // Under the lock, so no rollback picks the release while it is being deleted.
    let _admission = state.admission.lock().await;
    sqlx::query("DELETE FROM deployments WHERE id = ?").bind(&dep.id).execute(&state.db).await?;
    if let Some(release_id) = &dep.release_id {
        let users: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM deployments WHERE release_id = ?")
            .bind(release_id)
            .fetch_one(&state.db)
            .await?;
        if users == 0 {
            release::discard(&state, release_id, &dep.driver).await;
        }
    }
    Ok(StatusCode::NO_CONTENT)
}

#[derive(serde::Deserialize, Default)]
pub struct LogParams {
    pub limit: Option<i64>,
    pub after_id: Option<i64>,
    pub stream: Option<String>,
}

pub async fn get_logs(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Query(p): Query<LogParams>,
) -> ApiResult<Json<Vec<LogRow>>> {
    // Make sure the deployment exists (404 otherwise).
    find_deployment(&state, &id).await?;
    let limit = p.limit.unwrap_or(100).clamp(1, 5000);
    let after = p.after_id.unwrap_or(0);

    let rows = match p.stream.as_deref() {
        Some(s) => {
            sqlx::query_as::<_, LogRow>(
                "SELECT * FROM logs WHERE deployment_id = ? AND id > ? AND stream = ? ORDER BY id DESC LIMIT ?",
            )
            .bind(&id)
            .bind(after)
            .bind(s)
            .bind(limit)
            .fetch_all(&state.db)
            .await?
        }
        None => {
            sqlx::query_as::<_, LogRow>(
                "SELECT * FROM logs WHERE deployment_id = ? AND id > ? ORDER BY id DESC LIMIT ?",
            )
            .bind(&id)
            .bind(after)
            .bind(limit)
            .fetch_all(&state.db)
            .await?
        }
    };
    // Return oldest-first for readability.
    Ok(Json(rows.into_iter().rev().collect()))
}

#[derive(serde::Deserialize, Default)]
pub struct TailParams {
    /// Lines of history to send first
    pub tail: Option<i64>,
}

/// Server-sent events: live log tail for one deployment. Event ids are log ids,
/// so a reconnecting client (`Last-Event-ID`) resumes exactly where it left off.
pub async fn stream_logs(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Query(p): Query<TailParams>,
    headers: HeaderMap,
) -> ApiResult<Sse<impl Stream<Item = Result<Event, Infallible>>>> {
    find_deployment(&state, &id).await?;
    let tail = state.logs.tail(&id); // before reading history, so nothing falls in between

    let resume_after = headers.get("last-event-id").and_then(|v| v.to_str().ok()).and_then(|v| v.parse::<i64>().ok());
    let last_id = match resume_after {
        Some(id) => id,
        // The id just before the last `tail` lines.
        None => sqlx::query_scalar("SELECT id FROM logs WHERE deployment_id = ? ORDER BY id DESC LIMIT 1 OFFSET ?")
            .bind(&id)
            .bind(p.tail.unwrap_or(50).clamp(0, 5000))
            .fetch_optional(&state.db)
            .await?
            .unwrap_or(0),
    };

    let start = (state, id, tail, last_id, VecDeque::<LogRow>::new());
    let stream = stream::unfold(start, |(state, id, mut tail, mut last_id, mut ready)| async move {
        while ready.is_empty() {
            let rows: Vec<LogRow> =
                sqlx::query_as("SELECT * FROM logs WHERE deployment_id = ? AND id > ? ORDER BY id LIMIT 500")
                    .bind(&id)
                    .bind(last_id)
                    .fetch_all(&state.db)
                    .await
                    .ok()?;
            ready = rows.into();
            if ready.is_empty() {
                tokio::select! {
                    _ = tail.changed() => {}
                    _ = state.shutdown.cancelled() => return None,
                }
            }
        }
        let row = ready.pop_front()?;
        last_id = row.id;
        let event = Event::default().id(row.id.to_string()).json_data(&row).expect("log rows serialize to JSON");
        Some((Ok(event), (state, id, tail, last_id, ready)))
    });
    Ok(Sse::new(stream).keep_alive(KeepAlive::default()))
}

#[derive(serde::Deserialize, Default)]
pub struct MetricParams {
    pub points: Option<i64>,
}

pub async fn get_metrics(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Query(p): Query<MetricParams>,
) -> ApiResult<Json<Vec<MetricRow>>> {
    find_deployment(&state, &id).await?;
    let points = p.points.unwrap_or(60).clamp(1, 1000);
    let rows = sqlx::query_as::<_, MetricRow>(
        "SELECT * FROM metrics WHERE deployment_id = ? ORDER BY ts DESC LIMIT ?",
    )
    .bind(&id)
    .bind(points)
    .fetch_all(&state.db)
    .await?;
    Ok(Json(rows.into_iter().rev().collect()))
}

#[derive(serde::Deserialize, Default)]
pub struct WindowParams {
    /// How far back to look
    pub seconds: Option<i64>,
}

/// An environment's metrics across all its deployments, averaged down to at
/// most 180 points, so a chart of a whole day stays small.
pub async fn env_metrics(
    State(state): State<AppState>,
    Path(env_id): Path<String>,
    Query(p): Query<WindowParams>,
) -> ApiResult<Json<Vec<MetricRow>>> {
    let env = find_env(&state, &env_id).await?;
    let window = p.seconds.unwrap_or(900).clamp(60, 86_400);
    let bucket = (window / 180).max(5);
    let since = (chrono::Utc::now() - chrono::Duration::seconds(window)).to_rfc3339();
    // While one deployment replaces another there are two samples for a moment: usage
    // is averaged and traffic summed, and the newest one names the deployment.
    let rows = sqlx::query_as::<_, MetricRow>(
        "SELECT MAX(m.id) AS id, m.deployment_id, AVG(cpu_percent) AS cpu_percent, AVG(mem_mb) AS mem_mb, \
         SUM(requests) AS requests, SUM(errors) AS errors, MAX(p95_ms) AS p95_ms, m.ts AS ts \
         FROM metrics m JOIN deployments d ON d.id = m.deployment_id \
         WHERE d.env_id = ?1 AND m.ts >= ?2 GROUP BY CAST(strftime('%s', m.ts) AS INTEGER) / ?3 ORDER BY id",
    )
    .bind(&env.id)
    .bind(since)
    .bind(bucket)
    .fetch_all(&state.db)
    .await?;
    Ok(Json(rows))
}

/// Everything the dashboard's first screen needs, in one response.
pub async fn overview(State(state): State<AppState>, headers: HeaderMap) -> ApiResult<Json<Overview>> {
    #[derive(sqlx::FromRow)]
    struct EnvRow {
        #[sqlx(flatten)]
        env: Environment,
        app_name: String,
    }
    let envs = sqlx::query_as::<_, EnvRow>(
        "SELECT e.*, a.name AS app_name FROM environments e JOIN apps a ON a.id = e.app_id ORDER BY a.name, e.name",
    )
    .fetch_all(&state.db);
    let latest = sqlx::query_as::<_, Deployment>(
        "SELECT * FROM (SELECT *, ROW_NUMBER() OVER (PARTITION BY env_id ORDER BY created_at DESC) AS nth \
         FROM deployments) WHERE nth = 1",
    )
    .fetch_all(&state.db);
    let serving = sqlx::query_as::<_, Deployment>(
        "SELECT * FROM deployments WHERE status IN ('running','unhealthy','starting')",
    )
    .fetch_all(&state.db);
    let since = (chrono::Utc::now() - chrono::Duration::minutes(5)).to_rfc3339();
    let metrics = sqlx::query_as::<_, MetricRow>(
        "SELECT * FROM metrics WHERE ts >= ? AND id >= (SELECT COALESCE(MAX(id), 0) FROM metrics WHERE ts < ?) ORDER BY id",
    )
    .bind(&since)
    .bind(&since)
    .fetch_all(&state.db);
    let (envs, latest, serving, metrics) = tokio::try_join!(envs, latest, serving, metrics)?;

    let mut latest: HashMap<String, Deployment> = latest.into_iter().map(|d| (d.env_id.clone(), d)).collect();
    let mut serving: HashMap<String, Deployment> = serving
        .into_iter()
        .filter(|d| state.gateway.serving(&d.env_id).as_ref() == Some(&d.id))
        .map(|d| (d.env_id.clone(), d))
        .collect();
    let mut samples: HashMap<String, Vec<MetricRow>> = HashMap::new();
    for m in metrics {
        samples.entry(m.deployment_id.clone()).or_default().push(m);
    }

    let services = envs
        .into_iter()
        .map(|EnvRow { env, app_name }| {
            let serving = serving.remove(&env.id);
            Service {
                address: gateway::address(&app_name, &env.name, &state.cfg.domain),
                metrics: serving.as_ref().and_then(|d| samples.remove(&d.id)).unwrap_or_default(),
                latest: latest.remove(&env.id),
                serving,
                env_id: env.id,
                env_name: env.name,
                app_id: env.app_id,
                app_name,
            }
        })
        .collect();
    Ok(Json(Overview {
        platform: health(State(state.clone())).await.0,
        can_write: super::has_key(&state, &headers),
        services,
    }))
}

pub async fn health(State(state): State<AppState>) -> Json<crate::models::Health> {
    let active = sqlx::query_scalar::<_, i64>(
        &format!("SELECT COUNT(*) FROM deployments WHERE status IN {LIVE}"),
    )
    .fetch_one(&state.db)
    .await
    .unwrap_or(0);
    let apps = sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM apps")
        .fetch_one(&state.db)
        .await
        .unwrap_or(0);

    Json(crate::models::Health {
        status: "ok".into(),
        version: env!("CARGO_PKG_VERSION").into(),
        uptime_seconds: (chrono::Utc::now() - state.started_at).num_seconds(),
        active_deployments: active,
        total_apps: apps,
        auth_required: state.cfg.api_key.is_some(),
        demo: state.cfg.demo,
        domain: state.cfg.domain.clone(),
        isolation: match &state.cfg.sandbox {
            Some(_) if sandbox::loophole().is_none() => "full",
            Some(_) => "partial",
            None => "none",
        }
        .into(),
        backup: state.backup.as_ref().map(|b| b.status()),
    })
}
