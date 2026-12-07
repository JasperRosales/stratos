use anyhow::{bail, Context, Result};
use serde::Deserialize;
use std::path::Path;

/// What the detector decided about a source tree.
#[derive(Debug, Clone)]
pub struct Detection {
    /// Human-readable project kind, for logs
    pub kind: String,
    pub build_command: Option<String>,
    pub start_command: String,
}

#[derive(Debug, Deserialize)]
struct PackageJson {
    name: Option<String>,
    main: Option<String>,
    scripts: Option<std::collections::BTreeMap<String, String>>,
}

/// Detect the project type of `dir` and return build/start commands.
/// Explicit overrides win over everything.
pub fn detect(dir: &Path, build_override: Option<&str>, start_override: Option<&str>) -> Result<Detection> {
    if !dir.is_dir() {
        bail!("source directory {} does not exist", dir.display());
    }

    let detection = if dir.join("package.json").is_file() {
        detect_node(dir)?
    } else if dir.join("Cargo.toml").is_file() {
        detect_rust(dir)?
    } else if dir.join("requirements.txt").is_file() || dir.join("pyproject.toml").is_file() {
        detect_python(dir)?
    } else if dir.join("index.html").is_file() {
        Detection {
            kind: "static".into(),
            build_command: None,
            start_command: "python3 -m http.server {PORT} --bind 127.0.0.1".into(),
        }
    } else {
        bail!(
            "could not detect project type in {}; provide start_command explicitly",
            dir.display()
        )
    };

    Ok(Detection {
        kind: detection.kind,
        build_command: build_override.map(str::to_string).or(detection.build_command),
        start_command: start_override.map(str::to_string).unwrap_or(detection.start_command),
    })
}

fn detect_node(dir: &Path) -> Result<Detection> {
    let raw = std::fs::read_to_string(dir.join("package.json")).context("reading package.json")?;
    let pkg: PackageJson =
        serde_json::from_str(&raw).with_context(|| format!("parsing {}", dir.join("package.json").display()))?;
    let scripts = pkg.scripts.unwrap_or_default();

    let has_lock = dir.join("package-lock.json").is_file();
    let install = if has_lock { "npm ci" } else { "npm install" };

    let build_command = scripts
        .contains_key("build")
        .then(|| format!("{install} && npm run build"));

    let start_command = if scripts.contains_key("start") {
        "npm start".to_string()
    } else if let Some(main) = pkg.main {
        format!("node {main}")
    } else {
        let name = pkg.name.unwrap_or_else(|| "app".into());
        format!("node index.js || node {name}.js")
    };

    Ok(Detection { kind: "node".into(), build_command, start_command })
}

/// Parse `[package] name = "..."` from Cargo.toml (also used by the docker driver).
pub fn cargo_package_name(dir: &Path) -> Option<String> {
    let cargo_toml = std::fs::read_to_string(dir.join("Cargo.toml")).ok()?;
    let mut package_name: Option<String> = None;
    let mut in_package = false;
    for line in cargo_toml.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') {
            in_package = trimmed.eq_ignore_ascii_case("[package]");
            continue;
        }
        if in_package {
            if let Some(rest) = trimmed.strip_prefix("name") {
                let rest = rest.trim_start();
                if let Some(v) = rest.strip_prefix('=') {
                    let v = v.trim().trim_matches('"');
                    package_name = Some(v.to_string());
                }
            }
        }
    }
    package_name
}

/// Find the python entrypoint (also used by the docker driver).
pub fn python_entry(dir: &Path) -> Option<String> {
    ["app.py", "main.py", "server.py", "run.py"]
        .iter()
        .map(|f| f.to_string())
        .chain(
            dir.file_name()
                .map(|n| n.to_string_lossy())
                .map(|name| name.split('.').next().unwrap_or("").to_string())
                .filter(|stem| !stem.is_empty())
                .map(|stem| vec![format!("{stem}.py")])
                .unwrap_or_default(),
        )
        .find(|f| dir.join(f).is_file())
}

fn detect_rust(dir: &Path) -> Result<Detection> {
    let package_name = cargo_package_name(dir);

    let release_dir = dir.join("target/release");
    let mut binary: Option<String> = None;
    if let Some(name) = &package_name {
        let p = release_dir.join(name);
        if p.is_file() {
            binary = Some(p.to_string_lossy().into_owned());
        }
    }
    if binary.is_none() {
        // Fallback: first executable file directly under target/release.
        if let Ok(entries) = std::fs::read_dir(&release_dir) {
            for e in entries.flatten() {
                let p = e.path();
                if p.is_file() && is_executable(&p) {
                    binary = Some(p.to_string_lossy().into_owned());
                    break;
                }
            }
        }
    }

    let start_command = binary.unwrap_or_else(|| {
        let name = package_name.unwrap_or_else(|| dir.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default());
        format!("./target/release/{name}")
    });

    Ok(Detection {
        kind: "rust".into(),
        build_command: Some("cargo build --release".into()),
        start_command,
    })
}

#[cfg(unix)]
fn is_executable(p: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(p).map(|m| m.permissions().mode() & 0o111 != 0).unwrap_or(false)
}

#[cfg(not(unix))]
fn is_executable(_p: &Path) -> bool {
    true
}

fn detect_python(dir: &Path) -> Result<Detection> {
    let has_requirements = dir.join("requirements.txt").is_file();
    let install = has_requirements.then(|| ".venv/bin/pip install -r requirements.txt");

    let entry = python_entry(dir)
        .context("python project: no app.py/main.py/server.py/run.py entrypoint found")?;

    let start_command = if install.is_some() {
        format!(".venv/bin/python {entry}")
    } else {
        format!("python3 {entry}")
    };

    Ok(Detection {
        kind: "python".into(),
        build_command: install.map(|i| format!("python3 -m venv .venv && {i}")),
        start_command,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn detects_node_project() {
        let dir = std::env::temp_dir().join("stratos-detect-node");
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("package.json"),
            r#"{"name":"demo","scripts":{"build":"tsc","start":"node dist/app.js"}}"#,
        )
        .unwrap();
        let d = detect(&dir, None, None).unwrap();
        assert_eq!(d.kind, "node");
        assert!(d.build_command.unwrap().contains("npm run build"));
        assert_eq!(d.start_command, "npm start");
    }

    #[test]
    fn detects_static_project() {
        let dir = std::env::temp_dir().join("stratos-detect-static");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("index.html"), "<h1>hi</h1>").unwrap();
        let d = detect(&dir, None, None).unwrap();
        assert_eq!(d.kind, "static");
        assert!(d.start_command.contains("http.server"));
    }

    #[test]
    fn overrides_win() {
        let dir = std::env::temp_dir().join("stratos-detect-override");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("package.json"), r#"{"name":"x"}"#).unwrap();
        let d = detect(&dir, Some("make build"), Some("./run.sh")).unwrap();
        assert_eq!(d.build_command.unwrap(), "make build");
        assert_eq!(d.start_command, "./run.sh");
    }
}
