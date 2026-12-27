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
    #[serde(default)]
    dependencies: serde_json::Map<String, serde_json::Value>,
    #[serde(default, rename = "devDependencies")]
    dev_dependencies: serde_json::Map<String, serde_json::Value>,
}

/// Detect the project type of `dir` and return build/start commands.
/// Explicit overrides win over everything; with a start command, the project
/// doesn't need to be a type we know.
pub fn detect(dir: &Path, build_override: Option<&str>, start_override: Option<&str>) -> Result<Detection> {
    let detected = match (detect_stack(dir), start_override) {
        (Ok(d), _) => d,
        (Err(_), Some(start)) => Detection {
            kind: "custom".into(),
            build_command: None,
            start_command: start.to_string(),
        },
        (Err(e), None) => return Err(e),
    };

    Ok(Detection {
        build_command: build_override.map(str::to_string).or(detected.build_command),
        start_command: start_override.map(str::to_string).unwrap_or(detected.start_command),
        kind: detected.kind,
    })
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
        })
    } else {
        bail!(
            "could not tell what kind of project this is: there is no package.json, Cargo.toml, requirements.txt, \
             pyproject.toml or index.html; {}",
            match projects_in(dir).as_slice() {
                [] => "set a start command".to_string(),
                found => format!("choose one of its folders ({}) or set a start command", found.join(", ")),
            }
        )
    }
}

/// Folders directly in `dir` that could be deployed, to suggest them.
fn projects_in(dir: &Path) -> Vec<String> {
    let mut found: Vec<String> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|entry| {
            let has = |file| entry.path().join(file).is_file();
            ["package.json", "Cargo.toml", "requirements.txt", "pyproject.toml", "index.html"].into_iter().any(has)
        })
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect();
    found.sort();
    found.truncate(8);
    found
}

fn detect_node(dir: &Path) -> Result<Detection> {
    let raw = std::fs::read_to_string(dir.join("package.json")).context("reading package.json")?;
    let pkg: PackageJson =
        serde_json::from_str(&raw).context("package.json is not valid")?;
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

    Ok(Detection { kind: "node".into(), build_command, start_command })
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

/// Find the python entrypoint: a usual name, else the only script there is
/// (also used by the docker driver).
pub fn python_entry(dir: &Path) -> Result<String> {
    if let Some(usual) = ["app.py", "main.py", "server.py", "run.py"].into_iter().find(|f| dir.join(f).is_file()) {
        return Ok(usual.into());
    }
    let mut scripts = std::fs::read_dir(dir)?
        .flatten()
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| name.ends_with(".py") && name != "setup.py");
    match (scripts.next(), scripts.next()) {
        (Some(only), None) => Ok(only),
        _ => bail!("python project: there is no app.py, main.py, server.py or run.py; set a start command"),
    }
}

fn detect_rust(dir: &Path) -> Result<Detection> {
    let name = cargo_binary_name(dir).context("Cargo.toml: could not determine [package] name")?;
    Ok(Detection {
        kind: "rust".into(),
        build_command: Some("cargo build --release".into()),
        start_command: format!("./target/release/{name}"),
    })
}

fn detect_python(dir: &Path) -> Result<Detection> {
    let has_requirements = dir.join("requirements.txt").is_file();
    // uv does the same as pip, many times faster, but isn't installed everywhere.
    let install = "if command -v uv >/dev/null; \
                   then uv venv --python \"$(command -v python3)\" .venv && uv pip install --python .venv/bin/python -r requirements.txt; \
                   else python3 -m venv .venv && .venv/bin/pip install -r requirements.txt; fi";

    let entry = python_entry(dir)?;

    let start_command = if has_requirements {
        format!(".venv/bin/python {entry}")
    } else {
        format!("python3 {entry}")
    };

    Ok(Detection {
        kind: "python".into(),
        build_command: has_requirements.then(|| install.to_string()),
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

    #[test]
    fn start_command_is_enough_for_unknown_projects() {
        let dir = std::env::temp_dir().join("stratos-detect-unknown");
        fs::create_dir_all(&dir).unwrap();
        assert!(detect(&dir, None, None).is_err());
        assert_eq!(detect(&dir, None, Some("./serve")).unwrap().kind, "custom");
    }

    #[test]
    fn suggests_folders_when_the_top_is_not_a_project() {
        let dir = std::env::temp_dir().join("stratos-detect-monorepo");
        fs::create_dir_all(dir.join("web")).unwrap();
        fs::create_dir_all(dir.join("docs")).unwrap();
        fs::write(dir.join("web/index.html"), "").unwrap();
        let error = detect(&dir, None, None).unwrap_err().to_string();
        assert!(error.contains("one of its folders (web)"), "{error}");
    }

    #[test]
    fn finds_the_python_script() {
        let dir = std::env::temp_dir().join("stratos-detect-python");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        assert!(python_entry(&dir).is_err());
        fs::write(dir.join("shop.py"), "").unwrap();
        assert_eq!(python_entry(&dir).unwrap(), "shop.py");
        fs::write(dir.join("tools.py"), "").unwrap();
        assert!(python_entry(&dir).is_err());
        fs::write(dir.join("main.py"), "").unwrap();
        assert_eq!(python_entry(&dir).unwrap(), "main.py");
    }

    #[test]
    fn installs_dependencies_without_a_build_script() {
        let dir = std::env::temp_dir().join("stratos-detect-node-deps");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("package.json"), r#"{"name":"x","dependencies":{"express":"5"}}"#).unwrap();
        let d = detect(&dir, None, None).unwrap();
        assert_eq!(d.build_command.unwrap(), "npm install");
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
