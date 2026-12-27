//! Accepting work: new deployments, relaunches and rollbacks. Everything here
//! runs under `state.admission`, so concurrent requests are decided one by one.

use crate::deploy::{detect, release, runner};
use crate::error::{find_deployment, ApiError, ApiResult};
use crate::logs;
use crate::models::{valid_name, App, DeployRequest, Deployment, Environment};
use crate::state::AppState;
use std::path::Path;
use tokio::sync::MutexGuard;

async fn admit(state: &AppState) -> ApiResult<MutexGuard<'_, ()>> {
    let guard = state.admission.lock().await;
    if state.shutdown.is_cancelled() {
        return Err(ApiError::unavailable("the server is shutting down"));
    }
    Ok(guard)
}

/// Validate a deploy request, record it and start it in the background.
pub async fn deploy(state: &AppState, req: DeployRequest) -> ApiResult<Deployment> {
    let app_name = req.app.trim();
    if app_name.is_empty() {
        return Err(ApiError::bad_request("app name is required"));
    }

    // Resolve + validate the source directory.
    let source = std::fs::canonicalize(&req.source_dir)
        .map_err(|e| ApiError::bad_request(format!("cannot access source_dir {}: {e}", req.source_dir)))?;
    if source.parent().is_none() {
        return Err(ApiError::bad_request("refusing to deploy from filesystem root"));
    }

    // Resolve the deployment driver: request wins, then server default.
    let driver = req.driver.unwrap_or_else(|| state.cfg.default_driver.clone());
    if driver != "process" && driver != "docker" {
        return Err(ApiError::bad_request(format!(
            "unknown driver '{driver}' (expected \"process\" or \"docker\")"
        )));
    }

    // Detect build/start commands (explicit overrides win). A Dockerfile describes
    // itself, so with one the docker driver doesn't need to recognise the project.
    let start = match (&req.start_command, driver.as_str()) {
        (None, "docker") if source.join("Dockerfile").is_file() => Some("(from Dockerfile)"),
        (start, _) => start.as_deref(),
    };
    let detection = detect::detect(&source, req.build_command.as_deref(), start)
        .map_err(|e| ApiError::bad_request(e.to_string()))?;

    let _admission = admit(state).await?;
    let app = find_or_create_app(state, app_name).await?;
    let env = find_or_create_env(state, &app, req.env.trim()).await?;

    let dep = Deployment {
        id: uuid::Uuid::new_v4().to_string(),
        app_id: app.id,
        env_id: env.id,
        status: "queued".into(),
        driver,
        source_dir: source.to_string_lossy().into_owned(),
        build_command: detection.build_command,
        start_command: Some(detection.start_command),
        port: None,
        pid: None,
        container_id: None,
        restarts: 0,
        created_at: chrono::Utc::now().to_rfc3339(),
        started_at: None,
        release_id: None,
        release_dir: None,
        built: false,
        in_place: req.in_place,
    };
    let note = format!("queued {} deployment of '{}' ({}) into env '{}'", dep.driver, app.name, detection.kind, env.name);
    enqueue(state, &dep, &app.name, &env.name, &note).await?;
    Ok(dep)
}

/// Run an earlier deployment again, as a new one. Its release is reused if it
/// is still there; otherwise it is rebuilt from the source directory.
pub async fn relaunch(state: &AppState, id: &str) -> ApiResult<Deployment> {
    let _admission = admit(state).await?;
    let from = find_deployment(state, id).await?;
    if from.is_live() {
        return Err(ApiError::bad_request("deployment is already live"));
    }
    if from.start_command.is_none() {
        return Err(ApiError::bad_request("deployment has no start command recorded"));
    }
    copy_of(state, from, "restarted from deployment").await
}

/// Go back to the release before the one an environment is on now.
pub async fn rollback(state: &AppState, env: &Environment) -> ApiResult<Deployment> {
    let _admission = admit(state).await?;

    // "Now" is what is serving; with nothing up, whatever ran last.
    let current: Deployment = match state.gateway.serving(&env.id) {
        Some(id) => find_deployment(state, &id).await?,
        None => sqlx::query_as(
            "SELECT * FROM deployments WHERE env_id = ? AND started_at IS NOT NULL ORDER BY created_at DESC LIMIT 1",
        )
        .bind(&env.id)
        .fetch_optional(&state.db)
        .await?
        .ok_or_else(|| ApiError::bad_request("nothing has run in this environment yet"))?,
    };
    // A release is as old as its first deployment; relaunches don't make it newer.
    let previous: Option<Deployment> = sqlx::query_as(
        "SELECT * FROM deployments d WHERE env_id = ?1 AND built = 1 AND started_at IS NOT NULL \
         AND (SELECT MIN(created_at) FROM deployments WHERE release_id = d.release_id) \
           < (SELECT MIN(created_at) FROM deployments WHERE id = ?2 OR release_id = ?3) \
         ORDER BY (SELECT MIN(created_at) FROM deployments WHERE release_id = d.release_id) DESC LIMIT 1",
    )
    .bind(&env.id)
    .bind(&current.id)
    .bind(&current.release_id)
    .fetch_optional(&state.db)
    .await?;
    let previous = previous.ok_or_else(|| ApiError::bad_request("there is no earlier release to roll back to"))?;
    if !release::exists(&previous).await {
        return Err(ApiError::bad_request("the previous release is no longer on disk"));
    }
    copy_of(state, previous, "rolled back to the release of deployment").await
}

async fn copy_of(state: &AppState, from: Deployment, why: &str) -> ApiResult<Deployment> {
    let (app, env): (String, String) =
        sqlx::query_as("SELECT a.name, e.name FROM environments e JOIN apps a ON a.id = e.app_id WHERE e.id = ?")
            .bind(&from.env_id)
            .fetch_one(&state.db)
            .await?;
    let has_release = release::exists(&from).await;
    // Fresh row = fresh lifecycle; keeps history of the old one intact.
    let dep = Deployment {
        id: uuid::Uuid::new_v4().to_string(),
        status: "queued".into(),
        port: None,
        pid: None,
        container_id: None,
        restarts: 0,
        created_at: chrono::Utc::now().to_rfc3339(),
        started_at: None,
        built: has_release,
        release_id: from.release_id.clone().filter(|_| has_release),
        release_dir: from.release_dir.clone().filter(|_| has_release),
        ..from.clone()
    };
    enqueue(state, &dep, &app, &env, &format!("{why} {}", from.id)).await?;
    Ok(dep)
}

/// Record a deployment and hand it to the engine.
async fn enqueue(state: &AppState, dep: &Deployment, app: &str, env: &str, note: &str) -> ApiResult<()> {
    sqlx::query(
        "INSERT INTO deployments (id, app_id, env_id, status, driver, source_dir, build_command, start_command, \
         created_at, release_id, release_dir, built, in_place) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(&dep.id)
    .bind(&dep.app_id)
    .bind(&dep.env_id)
    .bind(&dep.status)
    .bind(&dep.driver)
    .bind(&dep.source_dir)
    .bind(&dep.build_command)
    .bind(&dep.start_command)
    .bind(&dep.created_at)
    .bind(&dep.release_id)
    .bind(&dep.release_dir)
    .bind(dep.built)
    .bind(dep.in_place)
    .execute(&state.db)
    .await?;
    logs::system(state, &dep.id, note).await;
    runner::supersede_pending(state, &dep.env_id, &dep.id).await;
    runner::launch(state, dep.clone(), app, env);
    runner::set_status(state, &dep.id, "queued").await; // announces it to the dashboard
    Ok(())
}

async fn find_or_create_app(state: &AppState, name: &str) -> ApiResult<App> {
    if let Some(app) = sqlx::query_as("SELECT * FROM apps WHERE name = ?").bind(name).fetch_optional(&state.db).await? {
        return Ok(app);
    }
    if !valid_name(name, 64) {
        return Err(ApiError::bad_request("app name must be 1-64 chars: alphanumeric, '-' or '_'"));
    }
    let app = App {
        id: uuid::Uuid::new_v4().to_string(),
        name: name.to_string(),
        description: String::new(),
        created_at: chrono::Utc::now().to_rfc3339(),
    };
    sqlx::query("INSERT INTO apps (id, name, description, created_at) VALUES (?, ?, '', ?)")
        .bind(&app.id)
        .bind(&app.name)
        .bind(&app.created_at)
        .execute(&state.db)
        .await?;
    Ok(app)
}

async fn find_or_create_env(state: &AppState, app: &App, name: &str) -> ApiResult<Environment> {
    let found = sqlx::query_as("SELECT * FROM environments WHERE app_id = ? AND name = ?")
        .bind(&app.id)
        .bind(name)
        .fetch_optional(&state.db)
        .await?;
    if let Some(env) = found {
        return Ok(env);
    }
    if !valid_name(name, 32) {
        return Err(ApiError::bad_request("env name must be 1-32 chars: alphanumeric, '-' or '_'"));
    }
    let env = Environment {
        id: uuid::Uuid::new_v4().to_string(),
        app_id: app.id.clone(),
        name: name.to_string(),
        created_at: chrono::Utc::now().to_rfc3339(),
    };
    sqlx::query("INSERT INTO environments (id, app_id, name, created_at) VALUES (?, ?, ?, ?)")
        .bind(&env.id)
        .bind(&env.app_id)
        .bind(&env.name)
        .bind(&env.created_at)
        .execute(&state.db)
        .await?;
    Ok(env)
}

/// `--demo`: on an empty platform, deploy the bundled examples that can run here.
pub async fn seed_examples(state: &AppState) {
    let apps: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM apps").fetch_one(&state.db).await.unwrap_or(1);
    if apps > 0 {
        return;
    }
    for app in ["demo-node", "demo-static"] {
        let source_dir = Path::new("examples").join(app).to_string_lossy().into_owned();
        let req = DeployRequest {
            app: app.into(),
            env: "prod".into(),
            source_dir,
            build_command: None,
            start_command: None,
            driver: Some("process".into()),
            in_place: false,
        };
        if let Err(e) = deploy(state, req).await {
            tracing::warn!(app, "could not deploy the example: {}", e.message);
        }
    }
}
