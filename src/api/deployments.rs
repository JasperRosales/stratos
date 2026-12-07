use crate::deploy::{detect, ports, runner};
use crate::error::{find_deployment, ApiError, ApiResult};
use crate::logs::{self, LogEvent};
use crate::models::{DeployAccepted, DeployRequest, Deployment, DeploymentDetail, LogRow, MetricRow};
use crate::state::AppState;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::Json;
use futures::stream::Stream;
use futures::StreamExt;
use serde_json::json;
use std::convert::Infallible;
use tokio_stream::wrappers::BroadcastStream;

#[derive(serde::Deserialize, Default)]
pub struct ListParams {
    pub app: Option<String>,
    pub env: Option<String>,
    pub status: Option<String>,
}

pub async fn deploy(State(state): State<AppState>, Json(req): Json<DeployRequest>) -> ApiResult<(StatusCode, Json<DeployAccepted>)> {
    let app_name = req.app.trim();
    if app_name.is_empty() {
        return Err(ApiError::bad_request("app name is required"));
    }

    // Resolve (or auto-create) the app.
    let app = match sqlx::query_as::<_, crate::models::App>("SELECT * FROM apps WHERE name = ?")
        .bind(app_name)
        .fetch_optional(&state.db)
        .await?
    {
        Some(a) => a,
        None => {
            let id = uuid::Uuid::new_v4().to_string();
            let created = chrono::Utc::now().to_rfc3339();
            sqlx::query("INSERT INTO apps (id, name, description, created_at) VALUES (?, ?, '', ?)")
                .bind(&id)
                .bind(app_name)
                .bind(&created)
                .execute(&state.db)
                .await?;
            crate::models::App { id, name: app_name.to_string(), description: String::new(), created_at: created }
        }
    };

    // Resolve (or auto-create) the environment.
    let env_name = req.env.trim();
    let env = match sqlx::query_as::<_, crate::models::Environment>(
        "SELECT * FROM environments WHERE app_id = ? AND name = ?",
    )
    .bind(&app.id)
    .bind(env_name)
    .fetch_optional(&state.db)
    .await?
    {
        Some(e) => e,
        None => {
            let id = uuid::Uuid::new_v4().to_string();
            let created = chrono::Utc::now().to_rfc3339();
            sqlx::query("INSERT INTO environments (id, app_id, name, created_at) VALUES (?, ?, ?, ?)")
                .bind(&id)
                .bind(&app.id)
                .bind(env_name)
                .bind(&created)
                .execute(&state.db)
                .await?;
            crate::models::Environment { id, app_id: app.id.clone(), name: env_name.to_string(), created_at: created }
        }
    };

    // Resolve + validate the source directory.
    let source = std::fs::canonicalize(&req.source_dir)
        .map_err(|e| ApiError::bad_request(format!("cannot access source_dir {}: {e}", req.source_dir)))?;
    if source.parent().is_none() || source == std::path::Path::new("/") {
        return Err(ApiError::bad_request("refusing to deploy from filesystem root"));
    }

    // Detect build/start commands (explicit overrides win).
    let detection = detect::detect(&source, req.build_command.as_deref(), req.start_command.as_deref())
        .map_err(|e| ApiError::bad_request(e.to_string()))?;

    // Resolve the deployment driver: request wins, then server default.
    let driver = req.driver.unwrap_or_else(|| state.cfg.default_driver.clone());
    if driver != "process" && driver != "docker" {
        return Err(ApiError::bad_request(format!(
            "unknown driver '{driver}' (expected \"process\" or \"docker\")"
        )));
    }

    // Deployment automation: replacing a live deployment in the same env stops the old one.
    let live = sqlx::query_as::<_, Deployment>(
        "SELECT * FROM deployments WHERE env_id = ? AND status IN \
         ('queued','building','starting','running','unhealthy') ORDER BY created_at",
    )
    .bind(&env.id)
    .fetch_all(&state.db)
    .await?;
    for old in &live {
        logs::system(&state, &old.id, &format!("superseded by new deployment into env '{env_name}'; stopping")).await;
        ports::stop(&state, &old.id).await;
    }

    let dep = Deployment {
        id: uuid::Uuid::new_v4().to_string(),
        app_id: app.id,
        env_id: env.id,
        status: "queued".into(),
        driver: driver.clone(),
        source_dir: source.to_string_lossy().into_owned(),
        build_command: detection.build_command,
        start_command: Some(detection.start_command),
        port: None,
        pid: None,
        container_id: None,
        restarts: 0,
        created_at: chrono::Utc::now().to_rfc3339(),
        started_at: None,
    };
    sqlx::query(
        "INSERT INTO deployments (id, app_id, env_id, status, driver, source_dir, build_command, start_command, created_at) \
         VALUES (?, ?, ?, 'queued', ?, ?, ?, ?, ?)",
    )
    .bind(&dep.id)
    .bind(&dep.app_id)
    .bind(&dep.env_id)
    .bind(&dep.driver)
    .bind(&dep.source_dir)
    .bind(&dep.build_command)
    .bind(&dep.start_command)
    .bind(&dep.created_at)
    .execute(&state.db)
    .await?;

    logs::system(
        &state,
        &dep.id,
        &format!("queued {} deployment of '{}' ({}) into env '{}'", driver, app.name, detection.kind, env.name),
    )
    .await;

    let build_cmd = dep.build_command.clone();
    runner::kick_off(state, dep.clone(), build_cmd);

    Ok((
        StatusCode::ACCEPTED,
        Json(DeployAccepted {
            deployment: dep,
            message: format!("deployment queued; watch with GET /api/deployments or 'stratos status'"),
        }),
    ))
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
        sqlx::query_as::<_, MetricRow>("SELECT * FROM metrics WHERE deployment_id = ? ORDER BY id DESC LIMIT 1")
            .bind(&dep.id)
            .fetch_optional(&state.db)
            .await?;

    let url = dep
        .port
        .filter(|_| dep.status == "running" || dep.status == "unhealthy")
        .map(|p| format!("http://127.0.0.1:{p}"));

    Ok(Json(DeploymentDetail {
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
    let stopped = ports::stop(&state, &id).await;
    Ok(Json(json!({ "id": id, "stop_signalled": true, "supervisor_removed": stopped })))
}

/// Restart a stopped/crashed/failed deployment from its recorded config.
pub async fn start_deployment(State(state): State<AppState>, Path(id): Path<String>) -> ApiResult<Json<serde_json::Value>> {
    let dep = find_deployment(&state, &id).await?;
    if dep.is_live() {
        return Err(ApiError::bad_request("deployment is already live"));
    }
    if dep.start_command.is_none() {
        return Err(ApiError::bad_request("deployment has no start command recorded"));
    }

    // Fresh row = fresh lifecycle; keeps history of the old one intact.
    let new_id = uuid::Uuid::new_v4().to_string();
    let now = chrono::Utc::now().to_rfc3339();
    sqlx::query(
        "INSERT INTO deployments (id, app_id, env_id, status, driver, source_dir, build_command, start_command, created_at) \
         VALUES (?, ?, ?, 'queued', ?, ?, ?, ?, ?)",
    )
    .bind(&new_id)
    .bind(&dep.app_id)
    .bind(&dep.env_id)
    .bind(&dep.driver)
    .bind(&dep.source_dir)
    .bind(&dep.build_command)
    .bind(&dep.start_command)
    .bind(&now)
    .execute(&state.db)
    .await?;

    let fresh = find_deployment(&state, &new_id).await?;
    logs::system(&state, &new_id, &format!("restarted from deployment {id}")).await;
    let build_cmd = fresh.build_command.clone();
    runner::kick_off(state, fresh, build_cmd);

    Ok(Json(json!({ "id": new_id, "restarted_from": id, "status": "queued" })))
}

pub async fn delete_deployment(State(state): State<AppState>, Path(id): Path<String>) -> ApiResult<StatusCode> {
    let dep = find_deployment(&state, &id).await?;
    if dep.is_live() {
        ports::stop(&state, &id).await;
    }
    // Docker driver: also remove the container and image (best-effort).
    if dep.driver == "docker" {
        crate::deploy::docker::force_remove(&dep).await;
    }
    sqlx::query("DELETE FROM deployments WHERE id = ?").bind(&dep.id).execute(&state.db).await?;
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

/// Server-sent events: live log tail for one deployment.
pub async fn stream_logs(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> ApiResult<Sse<impl Stream<Item = Result<Event, Infallible>>>> {
    find_deployment(&state, &id).await?;

    // Replay recent history, then follow live.
    let history = sqlx::query_as::<_, LogRow>(
        "SELECT * FROM logs WHERE deployment_id = ? ORDER BY id DESC LIMIT 50",
    )
    .bind(&id)
    .fetch_all(&state.db)
    .await?
    .into_iter()
    .rev();

    let rx = state.log_tx.subscribe();
    let history_events = futures::stream::iter(history.map(|row| {
        Ok(Event::default().data(serde_json::to_string(&LogEvent {
            deployment_id: row.deployment_id,
            stream: row.stream,
            message: row.message,
            ts: row.ts,
        }).unwrap()))
    }));

    let live = BroadcastStream::new(rx).filter_map(move |res| {
        let id = id.clone();
        async move {
            match res {
                Ok(ev) if ev.deployment_id == id => Some(Ok(Event::default().data(serde_json::to_string(&ev).unwrap()))),
                Ok(_) => None, // other deployment's log
                Err(tokio_stream::wrappers::errors::BroadcastStreamRecvError::Lagged(n)) => {
                    Some(Ok(Event::default().data(format!(r#"{{"stream":"system","message":"...{n} lines skipped..."}}"#))))
                }
            }
        }
    });

    let stream = history_events.chain(live);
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
        "SELECT * FROM metrics WHERE deployment_id = ? ORDER BY id DESC LIMIT ?",
    )
    .bind(&id)
    .bind(points)
    .fetch_all(&state.db)
    .await?;
    Ok(Json(rows.into_iter().rev().collect()))
}

pub async fn health(State(state): State<AppState>) -> Json<crate::models::Health> {
    let active = sqlx::query_scalar::<_, i64>(
        "SELECT COUNT(*) FROM deployments WHERE status IN ('queued','building','starting','running','unhealthy')",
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
    })
}
