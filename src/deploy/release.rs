//! Immutable releases. Each process-driver deployment runs from its own copy of
//! the source, so building a new version can't disturb the one that is serving,
//! and an old version can be brought back without rebuilding it.

use crate::models::Deployment;
use crate::state::AppState;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use tokio_util::sync::CancellationToken;

pub fn dir(state: &AppState, deployment_id: &str) -> PathBuf {
    state.cfg.releases_dir().join(deployment_id)
}

#[derive(Debug, Default, PartialEq)]
pub struct Copied {
    pub files: u64,
    pub bytes: u64,
}

/// Copy `src` to `dst`, leaving out the top-level entries named in `skip` and,
/// wherever it is, the platform's own data directory. Symlinks stay symlinks.
pub async fn snapshot(
    src: PathBuf,
    dst: PathBuf,
    skip: Vec<&'static str>,
    data_dir: PathBuf,
    cancel: CancellationToken,
) -> io::Result<Copied> {
    tokio::task::spawn_blocking(move || {
        let mut copied = Copied::default();
        let skip: Vec<PathBuf> = skip.iter().map(|name| src.join(name)).chain([data_dir]).collect();
        if let Some(releases) = dst.parent() {
            std::fs::create_dir_all(releases)?;
            // The source may hold secrets (.env) behind a private parent directory; so must the copy.
            std::fs::set_permissions(releases, std::fs::Permissions::from_mode(0o700))?;
        }
        copy_dir(&src, &dst, &skip, &cancel, &mut copied)?;
        Ok(copied)
    })
    .await?
}

fn copy_dir(src: &Path, dst: &Path, skip: &[PathBuf], cancel: &CancellationToken, copied: &mut Copied) -> io::Result<()> {
    std::fs::create_dir(dst)?;
    for entry in std::fs::read_dir(src)? {
        if cancel.is_cancelled() {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled"));
        }
        let entry = entry?;
        let (from, to) = (entry.path(), dst.join(entry.file_name()));
        if skip.contains(&from) {
            continue;
        }
        let kind = entry.file_type()?;
        let result = if kind.is_dir() {
            copy_dir(&from, &to, skip, cancel, copied)
        } else if kind.is_symlink() {
            std::fs::read_link(&from).and_then(|target| std::os::unix::fs::symlink(target, &to))
        } else if kind.is_file() {
            std::fs::copy(&from, &to).map(|bytes| {
                copied.files += 1;
                copied.bytes += bytes;
            })
        } else {
            Ok(()) // sockets, pipes, devices
        };
        result.map_err(|e| match e.get_ref() {
            Some(_) => e, // already names the file, or a cancellation
            None => io::Error::new(e.kind(), format!("{}: {e}", from.display())),
        })?;
    }
    // Last, and always writable for us: a read-only copy couldn't be built in or deleted.
    let mode = std::fs::metadata(src)?.permissions().mode();
    std::fs::set_permissions(dst, std::fs::Permissions::from_mode(mode | 0o700))
}

/// Copy the executables cargo left in `src/target/{release,debug}` into the release.
pub async fn copy_cargo_binaries(src: PathBuf, dst: PathBuf) -> io::Result<u64> {
    tokio::task::spawn_blocking(move || {
        let mut count = 0;
        for profile in ["target/release", "target/debug"] {
            let Ok(entries) = std::fs::read_dir(src.join(profile)) else { continue };
            for entry in entries {
                let entry = entry?;
                let meta = entry.metadata()?;
                let library = entry.path().extension().is_some();
                if meta.is_file() && meta.permissions().mode() & 0o111 != 0 && !library {
                    std::fs::create_dir_all(dst.join(profile))?;
                    std::fs::copy(entry.path(), dst.join(profile).join(entry.file_name()))?;
                    count += 1;
                }
            }
        }
        Ok(count)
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

/// Delete one release's artifact.
pub async fn discard(state: &AppState, release_id: &str, driver: &str) {
    if driver == "docker" {
        super::docker::remove_image(release_id).await;
        return;
    }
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[tokio::test]
    async fn snapshots_the_tree() {
        let root = std::env::temp_dir().join(format!("stratos-release-{}", uuid::Uuid::new_v4()));
        let src = root.join("src");
        fs::create_dir_all(src.join("lib/node_modules/kept")).unwrap();
        fs::create_dir_all(src.join("node_modules/dropped")).unwrap();
        fs::create_dir_all(src.join("data/releases")).unwrap();
        fs::write(src.join("app.js"), "12345").unwrap();
        fs::write(src.join("lib/node_modules/kept/x"), "1").unwrap();
        std::os::unix::fs::symlink("app.js", src.join("link.js")).unwrap();

        let dst = root.join("src/data/releases/one"); // inside its own source
        let token = CancellationToken::new();
        let copied = snapshot(src.clone(), dst.clone(), vec!["node_modules"], src.join("data"), token.clone())
            .await
            .unwrap();
        assert_eq!(copied, Copied { files: 2, bytes: 6 });
        assert!(dst.join("lib/node_modules/kept/x").is_file());
        assert!(!dst.join("node_modules").exists() && !dst.join("data").exists());
        assert_eq!(fs::metadata(dst.parent().unwrap()).unwrap().permissions().mode() & 0o777, 0o700);
        assert_eq!(fs::read_link(dst.join("link.js")).unwrap(), Path::new("app.js"));

        token.cancel();
        let dst = root.join("two");
        assert!(snapshot(src, dst, vec![], root.join("none"), token).await.is_err());
        fs::remove_dir_all(root).unwrap();
    }
}
