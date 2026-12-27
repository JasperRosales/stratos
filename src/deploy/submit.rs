//! Accepting work: new deployments, relaunches and rollbacks. Everything here
//! runs under `state.admission`, so concurrent requests are decided one by one.

use crate::backup::Snapshot;
use crate::deploy::git::Source;
use crate::deploy::{release, runner};
use crate::error::{find_deployment, ApiError, ApiResult};
use crate::logs;
use crate::models::{valid_name, App, DeployRequest, Deployment, Environment};
use crate::state::AppState;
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
    let source = Source::parse(&req.repo, req.branch.as_deref(), req.subdir.as_deref()).map_err(ApiError::bad_request)?;
    let given = |value: Option<String>| value.map(|v| v.trim().to_string()).filter(|v| !v.is_empty());
    let app_name = given(req.app);

    // Resolve the deployment driver: request wins, then server default.
    let driver = req.driver.unwrap_or_else(|| state.cfg.default_driver.clone());
    if driver != "process" && driver != "docker" {
        return Err(ApiError::bad_request(format!(
            "unknown driver '{driver}' (expected \"process\" or \"docker\")"
        )));
    }

    let _admission = admit(state).await?;
    let app_name = match app_name {
        Some(name) => name,
        None => {
            let name = source.app_name();
            check_name_is_free(state, &name, &source).await?;
            name
        }
    };
    let app = find_or_create_app(state, &app_name).await?;
    let env = find_or_create_env(state, &app, req.env.trim()).await?;

    let now = chrono::Utc::now().to_rfc3339();
    let dep = Deployment {
        id: uuid::Uuid::new_v4().to_string(),
        app_id: app.id,
        env_id: env.id,
        status: "queued".into(),
        driver,
        repo: source.repo,
        branch: source.branch,
        subdir: source.subdir,
        commit_sha: None,
        commit_message: None,
        build_command: None,
        start_command: None,
        build_override: given(req.build_command),
        start_override: given(req.start_command),
        port: None,
        pid: None,
        container_id: None,
        restarts: 0,
        created_at: now.clone(),
        started_at: None,
        release_id: None,
        release_dir: None,
        released_at: now,
        built: false,
    };
    let note = format!("queued {} deployment of '{}' into env '{}'", dep.driver, app.name, env.name);
    enqueue(state, &dep, &app.name, &env.name, &note).await?;
    Ok(dep)
}

/// Run an earlier deployment again, as a new one. Its release is reused if it
/// is still there; otherwise the same commit is fetched and built again.
pub async fn relaunch(state: &AppState, id: &str) -> ApiResult<Deployment> {
    let _admission = admit(state).await?;
    let from = find_deployment(state, id).await?;
    if from.is_live() {
        return Err(ApiError::bad_request("deployment is already live"));
    }
    if from.is_from_folder() && !release::exists(&from).await {
        return Err(ApiError::bad_request("this was deployed from a folder; deploy it again from a git link"));
    }
    copy_of(state, from, "restarted from deployment").await
}

/// Go back to the release before the one an environment is on now. If that has
/// been deleted to save space, it is built again from the same commit.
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
    let previous: Option<Deployment> = sqlx::query_as(
        "SELECT * FROM deployments WHERE env_id = ? AND released_at < ? AND started_at IS NOT NULL \
         AND (built = 1 OR commit_sha IS NOT NULL) ORDER BY released_at DESC, built DESC LIMIT 1",
    )
    .bind(&env.id)
    .bind(&current.released_at)
    .fetch_optional(&state.db)
    .await?;
    let previous = previous.ok_or_else(|| ApiError::bad_request("there is no earlier release to roll back to"))?;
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
    record(state, dep, note).await?;
    runner::supersede_pending(state, &dep.env_id, &dep.id).await;
    runner::launch(state, dep.clone(), app, env);
    runner::set_status(state, &dep.id, "queued").await; // announces it to the dashboard
    Ok(())
}

async fn record(state: &AppState, dep: &Deployment, note: &str) -> ApiResult<()> {
    sqlx::query(
        "INSERT INTO deployments (id, app_id, env_id, status, driver, repo, branch, subdir, commit_sha, commit_message, \
         build_command, start_command, build_override, start_override, created_at, release_id, release_dir, released_at, built) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(&dep.id)
    .bind(&dep.app_id)
    .bind(&dep.env_id)
    .bind(&dep.status)
    .bind(&dep.driver)
    .bind(&dep.repo)
    .bind(&dep.branch)
    .bind(&dep.subdir)
    .bind(&dep.commit_sha)
    .bind(&dep.commit_message)
    .bind(&dep.build_command)
    .bind(&dep.start_command)
    .bind(&dep.build_override)
    .bind(&dep.start_override)
    .bind(&dep.created_at)
    .bind(&dep.release_id)
    .bind(&dep.release_dir)
    .bind(&dep.released_at)
    .bind(dep.built)
    .execute(&state.db)
    .await?;
    logs::system(state, &dep.id, note).await;
    Ok(())
}

/// Recreate the apps in a backup that aren't here, and deploy what was running.
/// Returns how many there were.
pub async fn restore(state: &AppState, snapshot: &Snapshot) -> ApiResult<usize> {
    let _admission = admit(state).await?;
    let present: Vec<String> = sqlx::query_scalar("SELECT name FROM apps").fetch_all(&state.db).await?;
    let missing: Vec<_> = snapshot.apps.iter().filter(|app| !present.contains(&app.name)).collect();
    for settings in &missing {
        let app = find_or_create_app(state, &settings.name).await?;
        sqlx::query("UPDATE apps SET description = ? WHERE id = ?")
            .bind(&settings.description)
            .bind(&app.id)
            .execute(&state.db)
            .await?;
        for settings in &settings.environments {
            let env = find_or_create_env(state, &app, &settings.name).await?;
            for (key, value) in &settings.vars {
                sqlx::query("INSERT INTO env_vars (id, env_id, key, value) VALUES (?, ?, ?, ?)")
                    .bind(uuid::Uuid::new_v4().to_string())
                    .bind(&env.id)
                    .bind(key)
                    .bind(value)
                    .execute(&state.db)
                    .await?;
            }
            let Some(from) = settings.deployed.clone() else { continue };
            let dep = Deployment {
                id: uuid::Uuid::new_v4().to_string(),
                app_id: app.id.clone(),
                env_id: env.id.clone(),
                status: if from.stopped { "stopped" } else { "queued" }.into(),
                driver: from.driver,
                repo: from.repo,
                branch: from.branch,
                subdir: from.subdir,
                commit_sha: from.commit_sha,
                commit_message: from.commit_message,
                build_command: None,
                start_command: None,
                build_override: from.build_override,
                start_override: from.start_override,
                port: None,
                pid: None,
                container_id: None,
                restarts: 0,
                created_at: chrono::Utc::now().to_rfc3339(),
                started_at: None,
                release_id: None,
                release_dir: None,
                released_at: from.released_at,
                built: false,
            };
            if from.stopped {
                record(state, &dep, "restored from the backup; it was stopped").await?;
            } else {
                enqueue(state, &dep, &app.name, &env.name, "restored from the backup").await?;
            }
        }
    }
    Ok(missing.len())
}

/// A name taken from the link must not replace an app that comes from elsewhere:
/// many repositories are called "api".
async fn check_name_is_free(state: &AppState, name: &str, source: &Source) -> ApiResult<()> {
    let taken: Option<(String, Option<String>)> = sqlx::query_as(
        "SELECT d.repo, d.subdir FROM deployments d JOIN apps a ON a.id = d.app_id WHERE a.name = ? \
         ORDER BY d.created_at DESC LIMIT 1",
    )
    .bind(name)
    .fetch_optional(&state.db)
    .await?;
    match taken {
        Some((repo, subdir)) if repo.trim_end_matches(".git") != source.repo.trim_end_matches(".git") || subdir != source.subdir => {
            let from = subdir.map_or(repo.clone(), |dir| format!("{dir} in {repo}"));
            Err(ApiError::bad_request(format!("there already is an app '{name}', from {from}; give this one another name")))
        }
        _ => Ok(()),
    }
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

/// Home of the example apps.
const EXAMPLES_REPO: &str = env!("CARGO_PKG_REPOSITORY");

/// `--demo`: on an empty platform, deploy the examples that need nothing but Node and Python.
pub async fn seed_examples(state: &AppState) {
    let apps: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM apps").fetch_one(&state.db).await.unwrap_or(1);
    if apps > 0 {
        return;
    }
    for app in ["demo-node", "demo-static"] {
        let req = DeployRequest {
            repo: EXAMPLES_REPO.into(),
            branch: None,
            subdir: Some(format!("examples/{app}")),
            app: Some(app.into()),
            env: "prod".into(),
            build_command: None,
            start_command: None,
            driver: Some("process".into()),
        };
        if let Err(e) = deploy(state, req).await {
            tracing::warn!(app, "could not deploy the example: {}", e.message);
        }
    }
}
