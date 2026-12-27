//! Immutable releases. Each process-driver deployment runs from its own checkout
//! of the source, so building a new version can't disturb the one that is serving,
//! and an old version can be brought back without rebuilding it.

use crate::models::Deployment;
use crate::state::AppState;
use std::collections::HashSet;
use std::io;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

pub fn dir(state: &AppState, deployment_id: &str) -> PathBuf {
    state.cfg.releases_dir().join(deployment_id)
}

/// An empty directory for a new release. Private, because a repository may hold secrets.
pub async fn create(state: &AppState, deployment_id: &str) -> io::Result<PathBuf> {
    let dir = dir(state, deployment_id);
    let _ = tokio::fs::remove_dir_all(&dir).await; // from an interrupted attempt
    create_private(&state.cfg.releases_dir()).await?;
    tokio::fs::create_dir(&dir).await?;
    Ok(dir)
}

/// Create a directory that other users of the machine can't look into.
pub async fn create_private(dir: &Path) -> io::Result<()> {
    tokio::fs::create_dir_all(dir).await?;
    tokio::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700)).await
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
    tokio::task::spawn_blocking(move || {
        // Whatever the build left here goes: a link in it could lead our copies anywhere.
        let target = app.join("target");
        match std::fs::symlink_metadata(&target) {
            Ok(meta) if meta.is_dir() => std::fs::remove_dir_all(&target)?,
            Ok(_) => std::fs::remove_file(&target)?,
            Err(_) => {}
        }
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

/// Forget everything kept for an environment besides its releases.
pub async fn discard_env(state: &AppState, env_id: &str) {
    for dir in [cargo_cache(state, env_id), state.cfg.home_dir(env_id), state.cfg.storage_dir(env_id)] {
        let _ = tokio::fs::remove_dir_all(dir).await;
    }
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
         GROUP BY release_id ORDER BY released_at DESC LIMIT -1 OFFSET ?",
    )
    .bind(env_id)
    .bind(state.cfg.keep_releases as i64)
    .fetch_all(&state.db)
    .await
    .unwrap_or_default();
    for (release_id, driver) in old {
        delete_unused(state, &release_id, &driver).await;
    }
}

/// Delete a release, unless a deployment is using it. Its rows remain, and can be built again.
async fn delete_unused(state: &AppState, release_id: &str, driver: &str) -> bool {
    // Claim it under the lock that relaunches take, so none can pick it while it is being deleted.
    let admission = state.admission.lock().await;
    let claimed = sqlx::query(&format!(
        "UPDATE deployments SET built = 0 WHERE release_id = ?1 AND NOT EXISTS \
         (SELECT 1 FROM deployments WHERE release_id = ?1 AND status IN {})",
        crate::models::LIVE
    ))
    .bind(release_id)
    .execute(&state.db)
    .await;
    drop(admission);
    let deleted = claimed.is_ok_and(|r| r.rows_affected() > 0);
    if deleted {
        discard(state, release_id, driver).await;
    }
    deleted
}

/// If the disk is getting full, delete the oldest releases that aren't in use, then
/// the compiler caches. Returns a line for the log if there was anything to do.
pub async fn make_room(state: &AppState) -> Option<String> {
    let data_dir = &state.cfg.data_dir;
    let low = || free_space(data_dir).is_some_and(|free| free < state.cfg.min_free_disk);
    if !low() {
        return None;
    }
    let unused: Vec<(String, String)> = sqlx::query_as(&format!(
        "SELECT release_id, driver FROM deployments WHERE built = 1 AND release_id NOT IN \
         (SELECT release_id FROM deployments WHERE release_id IS NOT NULL AND status IN {}) \
         GROUP BY release_id ORDER BY released_at",
        crate::models::LIVE
    ))
    .fetch_all(&state.db)
    .await
    .unwrap_or_default();
    let (mut releases, mut caches) = (0, 0);
    for (release_id, driver) in unused {
        if !low() {
            break;
        }
        releases += delete_unused(state, &release_id, &driver).await as usize;
    }
    if low() {
        let building: HashSet<String> = state.procs.iter().filter(|e| !e.is_serving()).map(|e| e.env_id.clone()).collect();
        for entry in std::fs::read_dir(data_dir.join("cache")).into_iter().flatten().flatten() {
            if !building.contains(entry.file_name().to_string_lossy().as_ref()) {
                caches += tokio::fs::remove_dir_all(entry.path()).await.is_ok() as usize;
            }
        }
    }
    let left = free_space(data_dir).map(megabytes).unwrap_or_default();
    Some(format!("low on disk space: deleted {releases} old releases and {caches} build caches; {left} free"))
}

pub fn megabytes(bytes: u64) -> String {
    format!("{:.0} MB", bytes as f64 / (1024.0 * 1024.0))
}

/// Bytes available to us on the disk holding `path`.
pub fn free_space(path: &Path) -> Option<u64> {
    use std::os::unix::ffi::OsStrExt;
    let path = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
    // SAFETY: statvfs is plain data, filled in by the call when it returns 0.
    unsafe {
        let mut stat: libc::statvfs = std::mem::zeroed();
        (libc::statvfs(path.as_ptr(), &mut stat) == 0).then(|| stat.f_bavail as u64 * stat.f_frsize as u64)
    }
}

/// Disk space taken by a directory. Files with several names are counted once per name.
pub async fn size(dir: PathBuf) -> u64 {
    fn walk(dir: &Path) -> u64 {
        let entries = std::fs::read_dir(dir).into_iter().flatten().flatten();
        entries
            .map(|entry| match entry.metadata() {
                Ok(meta) if meta.is_dir() => walk(&entry.path()),
                Ok(meta) => meta.blocks() * 512,
                Err(_) => 0,
            })
            .sum()
    }
    tokio::task::spawn_blocking(move || walk(&dir)).await.unwrap_or(0)
}
