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
    /// Top-level entries `build_command` recreates, so a snapshot can leave them out
    pub regenerated: &'static [&'static str],
}

#[derive(Debug, Deserialize)]
struct PackageJson {
    name: Option<String>,
    main: Option<String>,
    scripts: Option<std::collections::BTreeMap<String, String>>,
    #[serde(default)]
    dependencies: serde_json::Map<String, serde_json::Value>,
    #[serde(default, rename = "devDependencies")]
    dev_dependencies: serde_json::Map<String, serde_json::Value>,
}

/// Detect the project type of `dir` and return build/start commands.
/// Explicit overrides win over everything; with a start command, the project
/// doesn't need to be a type we know.
pub fn detect(dir: &Path, build_override: Option<&str>, start_override: Option<&str>) -> Result<Detection> {
    if !dir.is_dir() {
        bail!("source directory {} does not exist", dir.display());
    }

    let detected = match (detect_stack(dir), start_override) {
        (Ok(d), _) => d,
        (Err(_), Some(start)) => Detection {
            kind: "custom".into(),
            build_command: None,
            start_command: start.to_string(),
            regenerated: &[],
        },
        (Err(e), None) => return Err(e),
    };

    Ok(Detection {
        build_command: build_override.map(str::to_string).or(detected.build_command),
        start_command: start_override.map(str::to_string).unwrap_or(detected.start_command),
        // We can't know what a custom build relies on being there.
        regenerated: if build_override.is_some() { &[] } else { detected.regenerated },
        kind: detected.kind,
    })
}

/// Would this directory be built with cargo?
pub fn is_cargo(dir: &Path) -> bool {
    detect_stack(dir).is_ok_and(|d| d.kind == "rust")
}

fn detect_stack(dir: &Path) -> Result<Detection> {
    if dir.join("package.json").is_file() {
        detect_node(dir)
    } else if dir.join("Cargo.toml").is_file() {
        detect_rust(dir)
    } else if dir.join("requirements.txt").is_file() || dir.join("pyproject.toml").is_file() {
        detect_python(dir)
    } else if dir.join("index.html").is_file() {
        Ok(Detection {
            kind: "static".into(),
            build_command: None,
            start_command: "python3 -m http.server {PORT} --bind 127.0.0.1".into(),
            regenerated: &[],
        })
    } else {
        bail!(
            "could not detect project type in {}; provide start_command explicitly",
            dir.display()
        )
    }
}

fn detect_node(dir: &Path) -> Result<Detection> {
    let raw = std::fs::read_to_string(dir.join("package.json")).context("reading package.json")?;
    let pkg: PackageJson =
        serde_json::from_str(&raw).with_context(|| format!("parsing {}", dir.join("package.json").display()))?;
    let scripts = pkg.scripts.unwrap_or_default();

    let has_lock = dir.join("package-lock.json").is_file();
    let install = if has_lock { "npm ci" } else { "npm install" };

    // Dependencies need installing whether or not there is something to build.
    let has_deps = !pkg.dependencies.is_empty() || !pkg.dev_dependencies.is_empty();
    let build_command = match (scripts.contains_key("build"), has_deps) {
        (true, _) => Some(format!("{install} && npm run build")),
        (false, true) => Some(install.to_string()),
        (false, false) => None,
    };

    let start_command = if scripts.contains_key("start") {
        "npm start".to_string()
    } else if let Some(main) = pkg.main {
        format!("node {main}")
    } else {
        let name = pkg.name.unwrap_or_else(|| "app".into());
        format!("node index.js || node {name}.js")
    };

    let regenerated: &[&str] = if build_command.is_some() { &["node_modules"] } else { &[] };
    Ok(Detection { kind: "node".into(), build_command, start_command, regenerated })
}

/// Name of the binary `cargo build` produces: `default-run`, else the first
/// `[[bin]]`, else the package name (also used by the docker driver).
pub fn cargo_binary_name(dir: &Path) -> Option<String> {
    let manifest = std::fs::read_to_string(dir.join("Cargo.toml")).ok()?;
    let (mut package, mut default_run, mut bin) = (None, None, None);
    let mut section = "";
    for line in manifest.lines().map(str::trim) {
        if line.starts_with('[') {
            section = line.split('#').next().unwrap_or("").trim();
            continue;
        }
        let Some((key, value)) = line.split_once('=') else { continue };
        let value = value.trim().trim_start_matches(['"', '\'']).split(['"', '\'']).next().map(str::to_string);
        match (section, key.trim()) {
            ("[package]", "name") => package = value,
            ("[package]", "default-run") => default_run = value,
            ("[[bin]]", "name") if bin.is_none() => bin = value,
            _ => {}
        }
    }
    default_run.or(bin).or(package)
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
    let name = cargo_binary_name(dir).context("Cargo.toml: could not determine [package] name")?;
    Ok(Detection {
        kind: "rust".into(),
        build_command: Some("cargo build --release".into()),
        start_command: format!("./target/release/{name}"),
        regenerated: &["target"],
    })
}

fn detect_python(dir: &Path) -> Result<Detection> {
    let has_requirements = dir.join("requirements.txt").is_file();
    let install = has_requirements.then_some(".venv/bin/pip install -r requirements.txt");

    let entry = python_entry(dir)
        .context("python project: no app.py/main.py/server.py/run.py entrypoint found")?;

    let start_command = if install.is_some() {
        format!(".venv/bin/python {entry}")
    } else {
        format!("python3 {entry}")
    };

    Ok(Detection {
        kind: "python".into(),
        regenerated: if install.is_some() { &[".venv"] } else { &[] },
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
        assert!(d.regenerated.is_empty());
    }

    #[test]
    fn start_command_is_enough_for_unknown_projects() {
        let dir = std::env::temp_dir().join("stratos-detect-unknown");
        fs::create_dir_all(&dir).unwrap();
        assert!(detect(&dir, None, None).is_err());
        assert_eq!(detect(&dir, None, Some("./serve")).unwrap().kind, "custom");
    }

    #[test]
    fn installs_dependencies_without_a_build_script() {
        let dir = std::env::temp_dir().join("stratos-detect-node-deps");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("package.json"), r#"{"name":"x","dependencies":{"express":"5"}}"#).unwrap();
        let d = detect(&dir, None, None).unwrap();
        assert_eq!(d.build_command.unwrap(), "npm install");
        assert_eq!(d.regenerated, ["node_modules"]);
    }

    #[test]
    fn finds_the_cargo_binary() {
        let dir = std::env::temp_dir().join("stratos-detect-rust");
        fs::create_dir_all(&dir).unwrap();
        let name = |manifest: &str| {
            fs::write(dir.join("Cargo.toml"), manifest).unwrap();
            cargo_binary_name(&dir)
        };
        assert_eq!(name("[package]\nname = \"api\" # comment\n[dependencies]\nname = \"no\"").unwrap(), "api");
        assert_eq!(name("[package]\nname = \"api\"\n[[bin]]\nname = 'server'\n").unwrap(), "server");
        assert_eq!(name("[workspace]\nmembers = []"), None);
    }
}
