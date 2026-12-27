//! Immutable releases. Each process-driver deployment runs from its own checkout
//! of the source, so building a new version can't disturb the one that is serving,
//! and an old version can be brought back without rebuilding it.

use crate::models::Deployment;
use crate::state::AppState;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

pub fn dir(state: &AppState, deployment_id: &str) -> PathBuf {
    state.cfg.releases_dir().join(deployment_id)
}

/// An empty directory for a new release. Private, because a repository may hold secrets.
pub async fn create(state: &AppState, deployment_id: &str) -> io::Result<PathBuf> {
    let releases = state.cfg.releases_dir();
    let dir = dir(state, deployment_id);
    let _ = tokio::fs::remove_dir_all(&dir).await; // from an interrupted attempt
    tokio::fs::create_dir_all(&dir).await?;
    tokio::fs::set_permissions(releases, std::fs::Permissions::from_mode(0o700)).await?;
    Ok(dir)
}

/// Where cargo keeps an environment's compiled dependencies between deploys.
pub fn cargo_cache(state: &AppState, env_id: &str) -> PathBuf {
    state.cfg.data_dir.join("cache").join(env_id)
}

/// Point `<app>/target` at the cache for the length of a build, so that commands
/// which mention it keep working.
pub async fn link_cargo_cache(cache: &Path, app: &Path) -> io::Result<()> {
    tokio::fs::create_dir_all(cache).await?;
    tokio::fs::symlink(cache, app.join("target")).await
}

/// Replace that link by a directory with the executables compiled since `started`:
/// the next build overwrites the ones in the cache.
pub async fn take_cargo_binaries(cache: PathBuf, app: PathBuf, started: SystemTime) -> io::Result<()> {
    let target = app.join("target");
    if target.is_symlink() {
        tokio::fs::remove_file(&target).await?;
    }
    tokio::task::spawn_blocking(move || {
        for profile in ["release", "debug"] {
            let Ok(entries) = std::fs::read_dir(cache.join(profile)) else { continue };
            for entry in entries {
                let entry = entry?;
                let meta = entry.metadata()?;
                let library = entry.path().extension().is_some();
                let executable = meta.is_file() && meta.permissions().mode() & 0o111 != 0 && !library;
                if executable && meta.modified()? >= started {
                    std::fs::create_dir_all(target.join(profile))?;
                    std::fs::copy(entry.path(), target.join(profile).join(entry.file_name()))?;
                }
            }
        }
        Ok(())
    })
    .await?
}

/// Does the artifact this deployment was built into still exist?
pub async fn exists(dep: &Deployment) -> bool {
    dep.built
        && match &dep.release_dir {
            Some(dir) => tokio::fs::try_exists(dir).await.unwrap_or(false),
            None => dep.driver == "docker" && super::docker::image_exists(dep).await,
        }
}

/// Delete one release's artifact, and whatever is left of its source.
pub async fn discard(state: &AppState, release_id: &str, driver: &str) {
    if driver == "docker" {
        super::docker::remove_image(release_id).await;
    }
    remove_dir(state, release_id).await;
}

pub async fn remove_dir(state: &AppState, release_id: &str) {
    let dir = dir(state, release_id);
    match tokio::fs::remove_dir_all(&dir).await {
        Err(e) if e.kind() != io::ErrorKind::NotFound => {
            tracing::warn!(error = %e, dir = %dir.display(), "could not delete release");
        }
        _ => {}
    }
}

/// Keep the newest `keep_releases` releases of an environment, plus any in use.
pub async fn prune(state: &AppState, env_id: &str) {
    let old: Vec<(String, String)> = sqlx::query_as(
        "SELECT release_id, driver FROM deployments WHERE env_id = ? AND built = 1 \
         GROUP BY release_id ORDER BY MIN(created_at) DESC LIMIT -1 OFFSET ?",
    )
    .bind(env_id)
    .bind(state.cfg.keep_releases as i64)
    .fetch_all(&state.db)
    .await
    .unwrap_or_default();

    for (release_id, driver) in old {
        // Claim it under the lock that relaunches take, so none can pick it while it is being deleted.
        let admission = state.admission.lock().await;
        let claimed = sqlx::query(&format!(
            "UPDATE deployments SET built = 0 WHERE release_id = ?1 AND NOT EXISTS \
             (SELECT 1 FROM deployments WHERE release_id = ?1 AND status IN {})",
            crate::models::LIVE
        ))
        .bind(&release_id)
        .execute(&state.db)
        .await;
        drop(admission);
        if claimed.is_ok_and(|r| r.rows_affected() > 0) {
            discard(state, &release_id, &driver).await;
        }
    }
}
