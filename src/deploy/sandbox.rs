//! Keeps apps and their builds out of everyone else's business, using Landlock:
//! a Linux feature that lets an ordinary user give up rights for a process and
//! all its children. It needs neither root nor containers.
//!
//! A confined process can read the system, but not the platform's data (the
//! database, other apps) or the server's credentials. It can write only to its
//! own directories, and can't inspect or signal processes that aren't its own.

use std::io;
use std::path::{Path, PathBuf};
use tokio::process::Command;

/// Where the user running the server is likely to keep credentials, below the home directory.
const CREDENTIALS: &[&str] = &[
    ".ssh", ".aws", ".azure", ".docker", ".gnupg", ".kube", ".config/gcloud", ".config/gh", ".git-credentials",
    ".config/git/credentials", ".netrc", ".pgpass", ".pypirc", ".npmrc", ".cargo/credentials.toml",
];

/// Where hosting services mount secrets, Render and Docker among them.
const SECRETS: &[&str] = &["/etc/secrets", "/run/secrets"];

/// Paths no app may see.
pub fn hidden(data_dir: &Path, db: &Path, home: Option<&Path>) -> Vec<PathBuf> {
    // The real paths: rules apply to what a link points to.
    let in_home = home.into_iter().flat_map(|home| CREDENTIALS.iter().map(|name| home.join(name)));
    let in_home = in_home.map(|path| path.canonicalize().unwrap_or(path)); // it may be created later
    let present = SECRETS.iter().chain(&[".env"]).filter_map(|path| Path::new(path).canonicalize().ok());
    let credentials = in_home.chain(present);

    let data = if home.is_some_and(|home| home.starts_with(data_dir)) {
        // A database right in the home directory: that also has the tools apps are built with.
        let db = data_dir.join(db.file_name().unwrap_or_default());
        let beside = |suffix: &str| PathBuf::from(format!("{}{suffix}", db.display()));
        let ours = ["releases", "cache", "home", "storage"].map(|name| data_dir.join(name));
        [db.clone(), beside("-wal"), beside("-shm"), beside("-journal")].into_iter().chain(ours).collect()
    } else {
        vec![data_dir.to_path_buf()]
    };
    credentials.chain(data).collect()
}

/// Cover all of `dir` except `hidden`, with as few paths as possible.
fn visible(dir: &Path, hidden: &[PathBuf], found: &mut Vec<PathBuf>) {
    if hidden.iter().any(|h| dir.starts_with(h)) {
        return;
    }
    if !hidden.iter().any(|h| h.starts_with(dir)) {
        found.push(dir.to_path_buf());
        return;
    }
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        // A link's target is covered, or hidden, under its own path.
        if entry.file_type().is_ok_and(|kind| !kind.is_symlink()) {
            visible(&entry.path(), hidden, found);
        }
    }
}

/// Character devices and the like, but no disks: root could read everything from those.
fn devices() -> Vec<PathBuf> {
    use std::os::unix::fs::FileTypeExt;
    let entries = std::fs::read_dir("/dev").into_iter().flatten().flatten();
    entries.filter(|e| e.file_type().is_ok_and(|kind| !kind.is_symlink() && !kind.is_block_device())).map(|e| e.path()).collect()
}

/// How a determined app could still get around this: by asking a service that
/// does whatever the server's user says. Landlock doesn't cover connecting to one.
pub fn loophole() -> Option<&'static str> {
    // SAFETY: plain system calls on constant strings.
    let (docker, root) = unsafe { (libc::access(c"/var/run/docker.sock".as_ptr(), libc::W_OK) == 0, libc::geteuid() == 0) };
    if docker {
        Some("the server's user may use Docker, and so may its apps")
    } else if root && Path::new("/run/systemd/system").is_dir() {
        Some("the server runs as root; use an ordinary user")
    } else {
        None
    }
}

#[cfg(target_os = "linux")]
pub fn supported() -> bool {
    const VERSION: u32 = 1;
    // SAFETY: with this flag the call only returns the supported version.
    unsafe { libc::syscall(libc::SYS_landlock_create_ruleset, std::ptr::null::<u8>(), 0usize, VERSION) > 0 }
}

/// Confine the process `cmd` starts. `own` are the directories it may write to,
/// which it can use even inside a hidden one.
#[cfg(target_os = "linux")]
pub fn confine(cmd: &mut Command, hidden: &[PathBuf], own: &[PathBuf]) -> io::Result<()> {
    use landlock::{
        path_beneath_rules, Access, AccessFs, Ruleset, RulesetAttr, RulesetCreated, RulesetCreatedAttr, RulesetError, Scope, ABI,
    };
    const NEWEST: ABI = ABI::V6; // older kernels enforce the part they know

    let (mut readable, mut shared) = (Vec::new(), Vec::new());
    // Covering /dev as a whole would cover the disks.
    let hidden_or_dev: Vec<PathBuf> = hidden.iter().cloned().chain(["/dev".into()]).collect();
    visible(Path::new("/"), &hidden_or_dev, &mut readable);
    for dir in ["/tmp", "/var/tmp"] {
        visible(Path::new(dir), hidden, &mut shared);
    }
    shared.extend(devices());
    let rules = || -> Result<RulesetCreated, RulesetError> {
        let everything = AccessFs::from_all(NEWEST);
        Ruleset::default()
            .handle_access(everything)?
            .scope(Scope::Signal)?
            .create()?
            .add_rules(path_beneath_rules(&readable, AccessFs::from_read(NEWEST)))?
            .add_rules(path_beneath_rules(shared.iter().chain(own), everything))
    };
    let mut rules = Some(rules().map_err(io::Error::other)?);
    // SAFETY: all that is left to do between fork and exec is a few system calls.
    unsafe {
        cmd.pre_exec(move || {
            drop_capabilities()?;
            match rules.take() {
                Some(rules) => rules.restrict_self().map(|_| ()).map_err(|_| io::ErrorKind::PermissionDenied.into()),
                None => Err(io::ErrorKind::PermissionDenied.into()),
            }
        });
    }
    Ok(())
}

/// Give up root's special powers, for good. Some would lead out of the sandbox:
/// CAP_SYS_ADMIN and CAP_PERFMON read the memory of any process, CAP_MKNOD makes disks.
/// Without them root is still root to files, as builds that run as root expect.
#[cfg(target_os = "linux")]
fn drop_capabilities() -> io::Result<()> {
    // CHOWN, DAC_OVERRIDE, FOWNER, FSETID, KILL, SETGID, SETUID, NET_BIND_SERVICE, SYS_CHROOT
    const KEEP: u64 = 1 | 1 << 1 | 1 << 3 | 1 << 4 | 1 << 5 | 1 << 6 | 1 << 7 | 1 << 10 | 1 << 18;
    const VERSION_3: u32 = 0x2008_0522;
    // SAFETY: the structures are laid out as <linux/capability.h> says.
    unsafe {
        for cap in (0..64u64).filter(|cap| KEEP & (1 << cap) == 0) {
            // Only possible, and only needed, as root.
            libc::prctl(libc::PR_CAPBSET_DROP, cap, 0, 0, 0);
        }
        let header = [VERSION_3, 0];
        let mut sets = [[0u32; 3]; 2]; // low and high half of: effective, permitted, inheritable
        if libc::syscall(libc::SYS_capget, header.as_ptr(), sets.as_mut_ptr()) != 0 {
            return Err(io::Error::last_os_error());
        }
        for (half, keep) in sets.iter_mut().zip([KEEP as u32, (KEEP >> 32) as u32]) {
            half.iter_mut().for_each(|set| *set &= keep);
        }
        if libc::syscall(libc::SYS_capset, header.as_ptr(), sets.as_ptr()) != 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

#[cfg(not(target_os = "linux"))]
pub fn supported() -> bool {
    false
}

#[cfg(not(target_os = "linux"))]
pub fn confine(_: &mut Command, _: &[PathBuf], _: &[PathBuf]) -> io::Result<()> {
    Err(io::ErrorKind::Unsupported.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_database_in_the_home_directory_does_not_hide_all_of_it() {
        let home = Path::new("/home/me");
        let hides = |data: &str, path: &str| {
            let hidden = hidden(Path::new(data), &Path::new(data).join("stratos.db"), Some(home));
            hidden.iter().any(|h| Path::new(path).starts_with(h))
        };
        assert!(hides("/home/me/data", "/home/me/data/anything"));
        for ours in ["stratos.db", "stratos.db-wal", "releases/x", "storage/x", "home/x", "cache/x"] {
            assert!(hides("/home/me", &format!("/home/me/{ours}")), "{ours}");
        }
        assert!(!hides("/home/me", "/home/me/.nvm/versions/node"));
    }

    #[test]
    fn hides_only_what_it_should() {
        let root = std::env::temp_dir().join(format!("stratos-visible-{}", std::process::id()));
        std::fs::create_dir_all(root.join("a/data/db")).unwrap();
        std::fs::create_dir_all(root.join("a/code")).unwrap();
        std::fs::create_dir_all(root.join("b/c")).unwrap();
        std::os::unix::fs::symlink(root.join("a/data"), root.join("shortcut")).unwrap();
        let mut found = Vec::new();
        visible(&root, &[root.join("a/data")], &mut found);
        found.sort();
        assert_eq!(found, [root.join("a/code"), root.join("b")]);
        std::fs::remove_dir_all(root).unwrap();
    }
}
